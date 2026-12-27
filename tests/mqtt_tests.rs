//! Tests of the MQTT connection with a scripted broker, which can end the connection at
//! exactly the moments that matter.

use rumqttc::{
    ConnAck, ConnectReturnCode, Packet, PubAck, PubRel, Publish, QoS, SubAck, SubscribeReasonCode,
    UnsubAck,
};
use sinqtt::bridge::{MqttHandler, MqttMessage, ReceiveClock, SubscriptionPlan};
use sinqtt::config::MqttConfig;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::bytes::BytesMut;
use tokio_util::sync::CancellationToken;

const TIMEOUT: Duration = Duration::from_secs(20);

/// The broker's side of a connection.
struct Connection {
    stream: TcpStream,
    received: BytesMut,
}

impl Connection {
    /// Accept a connection and answer it. `resumed` is the "session present" flag.
    async fn accept(listener: &TcpListener, resumed: bool) -> Self {
        let (stream, _) = tokio::time::timeout(TIMEOUT, listener.accept())
            .await
            .expect("the client connects in time")
            .expect("connection");
        let mut connection = Self {
            stream,
            received: BytesMut::new(),
        };
        assert!(matches!(connection.read().await, Packet::Connect(_)));
        connection
            .send([Packet::ConnAck(ConnAck::new(
                ConnectReturnCode::Success,
                resumed,
            ))])
            .await;
        connection
    }

    /// The next packet of the client.
    async fn read(&mut self) -> Packet {
        self.try_read().await.expect("the connection is open")
    }

    /// The next packet of the client, or `None` if it has ended the connection.
    async fn try_read(&mut self) -> Option<Packet> {
        loop {
            match Packet::read(&mut self.received, usize::MAX) {
                Ok(packet) => return Some(packet),
                Err(rumqttc::mqttbytes::Error::InsufficientBytes(_)) => {}
                Err(e) => panic!("invalid packet: {e}"),
            }
            let read = tokio::time::timeout(TIMEOUT, self.stream.read_buf(&mut self.received))
                .await
                .expect("the client sends a packet in time");
            if !read.is_ok_and(|size| size > 0) {
                return None;
            }
        }
    }

    /// Send the packets at once, so that the client reads them together.
    async fn send(&mut self, packets: impl IntoIterator<Item = Packet>) {
        let mut buffer = BytesMut::new();
        for packet in packets {
            packet.write(&mut buffer, usize::MAX).expect("valid packet");
        }
        self.stream.write_all(&buffer).await.expect("send");
    }

    /// Read a SUBSCRIBE, accept it and return its filters.
    async fn accept_subscriptions(&mut self) -> Vec<String> {
        let Packet::Subscribe(subscribe) = self.read().await else {
            panic!("expected SUBSCRIBE");
        };
        let codes = subscribe
            .filters
            .iter()
            .map(|filter| SubscribeReasonCode::Success(filter.qos))
            .collect();
        self.send([Packet::SubAck(SubAck::new(subscribe.pkid, codes))])
            .await;
        subscribe.filters.into_iter().map(|f| f.path).collect()
    }

    /// Read acknowledgements until the one for this packet id.
    async fn wait_for_ack(&mut self, packet_id: u16) {
        loop {
            if let Packet::PubAck(PubAck { pkid }) = self.read().await
                && pkid == packet_id
            {
                return;
            }
        }
    }
}

fn message(qos: QoS, packet_id: u16, payload: &str) -> Packet {
    let mut publish = Publish::new("a/t", qos, payload);
    publish.pkid = packet_id;
    Packet::Publish(publish)
}

/// The same message, sent again after a broken connection.
fn repeated(qos: QoS, packet_id: u16, payload: &str) -> Packet {
    let Packet::Publish(mut publish) = message(qos, packet_id, payload) else {
        unreachable!("it is a PUBLISH");
    };
    publish.dup = true;
    Packet::Publish(publish)
}

struct Client {
    messages: mpsc::Receiver<MqttMessage>,
    cancel: CancellationToken,
    running: JoinHandle<()>,
}

impl Client {
    /// Connect to the listener with points for the filters. A client with an id has a
    /// persistent session.
    fn start(listener: &TcpListener, client_id: Option<&str>, filters: &[&str]) -> Self {
        let config = MqttConfig {
            host: "127.0.0.1".to_string(),
            port: listener.local_addr().expect("local address").port(),
            client_id: client_id.map(ToString::to_string),
            username: None,
            password: None,
            cafile: None,
            certfile: None,
            keyfile: None,
            skip_retained: false,
        };
        let plan = SubscriptionPlan::new(filters.iter().map(|filter| (*filter, 2)));
        let handler =
            MqttHandler::new(&config, &plan, 0, ReceiveClock::default()).expect("handler");
        let (tx, messages) = mpsc::channel(100);
        let cancel = CancellationToken::new();
        let running = tokio::spawn({
            let cancel = cancel.clone();
            async move { handler.run(tx, cancel).await.expect("connected") }
        });
        Self {
            messages,
            cancel,
            running,
        }
    }

    async fn next(&mut self) -> String {
        let msg = tokio::time::timeout(TIMEOUT, self.messages.recv())
            .await
            .expect("a message arrives in time")
            .expect("the client runs");
        String::from_utf8(msg.payload).expect("text")
    }

    /// Stop, and return the messages that were not read yet.
    async fn stop(mut self) -> Vec<String> {
        self.cancel.cancel();
        tokio::time::timeout(TIMEOUT, self.running)
            .await
            .expect("the client stops in time")
            .expect("no panic");
        let mut rest = Vec::new();
        while let Some(msg) = self.messages.recv().await {
            rest.push(String::from_utf8(msg.payload).expect("text"));
        }
        rest
    }
}

async fn listen() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.expect("bind")
}

#[tokio::test]
async fn test_release_of_an_earlier_connection_is_answered() {
    let listener = listen().await;
    let mut client = Client::start(&listener, Some("gateway"), &["a/#"]);

    let mut broker = Connection::accept(&listener, false).await;
    broker.accept_subscriptions().await;
    broker.send([message(QoS::ExactlyOnce, 7, "1")]).await;
    assert!(matches!(broker.read().await, Packet::PubRec(p) if p.pkid == 7));
    // The connection ends before the broker's PUBREL arrives, so it is sent again.
    drop(broker);

    let mut broker = Connection::accept(&listener, true).await;
    broker.send([Packet::PubRel(PubRel::new(7))]).await;
    assert!(matches!(broker.read().await, Packet::PubComp(p) if p.pkid == 7));
    broker.send([message(QoS::AtMostOnce, 0, "2")]).await;

    assert_eq!(client.next().await, "1");
    assert_eq!(client.next().await, "2");
    assert!(client.stop().await.is_empty());
}

#[tokio::test]
async fn test_release_is_answered_after_a_restart() {
    let listener = listen().await;
    let mut client = Client::start(&listener, Some("gateway"), &["a/#"]);

    // The first connection of this process already resumes a session.
    let mut broker = Connection::accept(&listener, true).await;
    broker
        .send([1, 40_000, u16::MAX].map(|id| Packet::PubRel(PubRel::new(id))))
        .await;
    broker.send([message(QoS::AtMostOnce, 0, "1")]).await;

    assert_eq!(client.next().await, "1");
    client.stop().await;
}

#[tokio::test]
async fn test_repeated_messages_are_received_once() {
    let listener = listen().await;
    let mut client = Client::start(&listener, Some("gateway"), &["a/#"]);

    let mut broker = Connection::accept(&listener, false).await;
    broker.accept_subscriptions().await;
    broker
        .send([
            message(QoS::AtLeastOnce, 1, "1"),
            message(QoS::ExactlyOnce, 2, "2"),
        ])
        .await;
    assert_eq!(client.next().await, "1");
    assert_eq!(client.next().await, "2");
    // The acknowledgements are lost, and so is a third message.
    drop(broker);

    let mut broker = Connection::accept(&listener, true).await;
    broker
        .send([
            repeated(QoS::AtLeastOnce, 1, "1"),
            repeated(QoS::ExactlyOnce, 2, "2"),
            repeated(QoS::AtLeastOnce, 3, "3"),
        ])
        .await;
    // All are acknowledged, also those that are skipped.
    broker.wait_for_ack(3).await;

    assert_eq!(client.next().await, "3");
    assert!(client.stop().await.is_empty());
}

#[tokio::test]
async fn test_messages_before_the_end_of_a_connection_do_not_wait_for_the_next() {
    let listener = listen().await;
    let mut client = Client::start(&listener, None, &["a/#"]);

    let mut broker = Connection::accept(&listener, false).await;
    broker.accept_subscriptions().await;
    let sent = ["1", "2", "3", "4", "5"];
    broker
        .send(sent.map(|payload| message(QoS::AtMostOnce, 0, payload)))
        .await;
    drop(broker);

    // There is no other connection yet.
    for payload in sent {
        assert_eq!(client.next().await, payload);
    }
    // Stopping now does not connect again.
    let started = Instant::now();
    assert!(client.stop().await.is_empty());
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn test_messages_after_disconnect() {
    // The broker ignores an acknowledgement after DISCONNECT. It keeps the message only in
    // a persistent session.
    for (client_id, expected) in [(None, vec!["1", "2"]), (Some("gateway"), vec!["1"])] {
        let listener = listen().await;
        let client = Client::start(&listener, client_id, &["a/#"]);
        let mut broker = Connection::accept(&listener, false).await;
        broker.accept_subscriptions().await;

        let stopping = tokio::spawn(client.stop());
        while !matches!(broker.read().await, Packet::Disconnect) {}
        // These were on their way. The client must not close the connection before.
        tokio::time::sleep(Duration::from_millis(200)).await;
        broker
            .send([
                message(QoS::AtMostOnce, 0, "1"),
                message(QoS::AtLeastOnce, 1, "2"),
            ])
            .await;
        drop(broker);

        assert_eq!(stopping.await.expect("no panic"), expected);
    }
}

#[tokio::test]
async fn test_subscribes_again_if_the_new_session_is_empty() {
    let listener = listen().await;
    let mut client = Client::start(&listener, Some("gateway"), &["a/#"]);

    let mut broker = Connection::accept(&listener, false).await;
    broker.accept_subscriptions().await;
    broker.send([message(QoS::AtMostOnce, 0, "1")]).await;
    assert_eq!(client.next().await, "1");
    drop(broker);
    // The broker lost the session, and this connection ends before the subscription.
    drop(Connection::accept(&listener, false).await);

    let mut broker = Connection::accept(&listener, true).await;
    assert_eq!(broker.accept_subscriptions().await, ["a/#"]);
    client.stop().await;
}

#[tokio::test]
async fn test_resumed_session_loses_subscriptions_that_would_overlap() {
    let filters = ["a/#", "a/+/t", "+/x", "b"];
    let listener = listen().await;
    let client = Client::start(&listener, Some("gateway"), &filters);
    let mut broker = Connection::accept(&listener, true).await;
    assert_eq!(broker.accept_subscriptions().await, ["+/x", "b"]);
    let Packet::Unsubscribe(unsubscribe) = broker.read().await else {
        panic!("expected UNSUBSCRIBE");
    };
    // a/# has a connection of its own, and covers a/+/t.
    assert_eq!(unsubscribe.topics, ["a/#", "a/+/t"]);
    broker
        .send([Packet::UnsubAck(UnsubAck::new(unsubscribe.pkid))])
        .await;
    client.stop().await;

    // If the connection ends before the answer, the request is made again.
    let client = Client::start(&listener, Some("gateway"), &filters);
    let mut broker = Connection::accept(&listener, true).await;
    broker.accept_subscriptions().await;
    assert!(matches!(broker.read().await, Packet::Unsubscribe(_)));
    drop(broker);
    let mut broker = Connection::accept(&listener, true).await;
    assert!(
        matches!(broker.read().await, Packet::Unsubscribe(u) if u.topics == unsubscribe.topics)
    );
    client.stop().await;

    // A new session has no other subscriptions.
    let client = Client::start(&listener, Some("gateway"), &filters);
    let mut broker = Connection::accept(&listener, false).await;
    broker.accept_subscriptions().await;
    client.stop().await;
    assert!(matches!(broker.try_read().await, Some(Packet::Disconnect)));
}

#[tokio::test]
async fn test_message_hints_at_a_subscription_of_an_earlier_configuration() {
    let listener = listen().await;
    let mut client = Client::start(&listener, Some("gateway"), &["a/#"]);
    let mut broker = Connection::accept(&listener, true).await;
    broker.accept_subscriptions().await;
    // The copies for a/# and for an earlier a/t.
    broker
        .send([
            message(QoS::AtLeastOnce, 1, "1"),
            message(QoS::AtLeastOnce, 2, "1"),
        ])
        .await;
    let unsubscribe = loop {
        match broker.read().await {
            Packet::Unsubscribe(unsubscribe) => break unsubscribe,
            packet => assert!(matches!(packet, Packet::PubAck(_)), "{packet:?}"),
        }
    };
    assert!(unsubscribe.topics.contains(&"a/t".to_string()));
    assert!(!unsubscribe.topics.contains(&"a/#".to_string()));
    broker
        .send([
            Packet::UnsubAck(UnsubAck::new(unsubscribe.pkid)),
            message(QoS::AtLeastOnce, 3, "2"),
        ])
        .await;
    for payload in ["1", "1", "2"] {
        assert_eq!(client.next().await, payload);
    }
    client.stop().await;
}

#[tokio::test]
async fn test_equal_messages_in_a_new_session_are_no_hint() {
    let listener = listen().await;
    let client = Client::start(&listener, Some("gateway"), &["a/#"]);
    let mut broker = Connection::accept(&listener, false).await;
    broker.accept_subscriptions().await;
    broker
        .send([1, 2, 3].map(|id| message(QoS::AtLeastOnce, id, "1")))
        .await;
    broker.wait_for_ack(3).await;
    assert_eq!(client.stop().await, ["1", "1", "1"]);
    assert!(matches!(broker.try_read().await, Some(Packet::Disconnect)));
}
