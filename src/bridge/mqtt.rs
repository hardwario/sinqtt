//! MQTT client handler.

use super::leftovers::Leftovers;
use super::topics::{Subscription, SubscriptionPlan};
use crate::config::MqttConfig;
use crate::error::SinqttError;
use rumqttc::{
    AsyncClient, Event, EventLoop, MqttOptions, Outgoing, Packet, Publish, QoS, Request, SubAck,
    Subscribe, SubscribeFilter, SubscribeReasonCode, Transport, Unsubscribe,
};
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Largest payload processed. Messages with a larger one are skipped.
pub const MAX_PAYLOAD_SIZE: usize = 1024 * 1024;

/// Largest packet accepted from the broker: the most that MQTT allows (256 MB).
///
/// rumqttc ends the connection at a larger packet. With a lower limit, one large retained
/// message would end it again after every reconnection. Payloads over
/// [`MAX_PAYLOAD_SIZE`] are therefore received and then skipped.
const MAX_INCOMING_PACKET_SIZE: usize = 256 * 1024 * 1024;
/// Largest packet sent to the broker, in practice the list of topic filters.
const MAX_OUTGOING_PACKET_SIZE: usize = 1024 * 1024;

/// Keep-alive interval sent to the broker.
const KEEP_ALIVE: Duration = Duration::from_secs(60);
/// First delay before reconnecting after a lost connection.
const RECONNECT_DELAY_MIN: Duration = Duration::from_secs(1);
/// Longest delay between reconnection attempts.
const RECONNECT_DELAY_MAX: Duration = Duration::from_secs(30);
/// A connection that lasted this long was a working one, so the delay starts again from
/// the minimum. After a shorter one it keeps growing.
const STABLE_CONNECTION: Duration = Duration::from_secs(30);
/// How long to wait on shutdown until the broker closes the connection.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Gives each received message a distinct, increasing timestamp.
///
/// `InfluxDB` keeps one point per series and timestamp, so messages received
/// within the clock's resolution (1 µs on macOS) would overwrite each other.
/// When the clock has not advanced, the previous timestamp plus 1 ns is used.
#[derive(Debug, Default)]
struct UniqueClock {
    last: Option<jiff::Timestamp>,
}

impl UniqueClock {
    /// If the clock moved back further than this (for example an NTP step),
    /// follow it instead of continuing from the previous timestamp.
    const MAX_BACKWARD_NANOS: i128 = 1_000_000_000;

    fn next(&mut self, now: jiff::Timestamp) -> jiff::Timestamp {
        let timestamp = match self.last {
            Some(last)
                if now <= last
                    && last.as_nanosecond() - now.as_nanosecond() < Self::MAX_BACKWARD_NANOS =>
            {
                last.checked_add(jiff::SignedDuration::from_nanos(1))
                    .unwrap_or(now)
            }
            _ => now,
        };
        self.last = Some(timestamp);
        timestamp
    }
}

/// A `UniqueClock` for all connections to the broker, so that messages received on
/// different ones get distinct timestamps too.
#[derive(Debug, Clone, Default)]
pub struct ReceiveClock(Arc<Mutex<UniqueClock>>);

impl ReceiveClock {
    fn now(&self) -> jiff::Timestamp {
        self.0
            .lock()
            // The clock stays consistent even if a holder panicked.
            .unwrap_or_else(PoisonError::into_inner)
            .next(jiff::Timestamp::now())
    }
}

/// The messages of a persistent session whose acknowledgement may not have reached the
/// broker.
///
/// If a connection breaks before that, the broker sends the message again on the next one,
/// with the same packet id and marked as a duplicate. The mark alone is not enough: the
/// broker also sets it for messages that were lost on their way here.
#[derive(Debug, Default)]
struct Unconfirmed {
    /// By packet id: a hash of the message, and how many pings were sent before it came.
    messages: HashMap<u16, (u64, u64)>,
    hasher: RandomState,
    pings: u64,
}

impl Unconfirmed {
    /// Remember a message, and tell whether it is another copy of one that came before.
    fn is_copy(&mut self, publish: &Publish) -> bool {
        if publish.qos == QoS::AtMostOnce {
            return false;
        }
        let hash = self
            .hasher
            .hash_one((&publish.topic, publish.payload.as_ref()));
        let earlier = self.messages.insert(publish.pkid, (hash, self.pings));
        publish.dup && earlier.is_some_and(|(earlier, _)| earlier == hash)
    }

    fn ping_sent(&mut self) {
        self.pings += 1;
    }

    /// The broker has read everything sent before the ping, so it will not repeat the
    /// messages acknowledged by then. It can use their packet ids for other ones.
    fn ping_answered(&mut self) {
        let pings = self.pings;
        self.messages.retain(|_, (_, before)| *before >= pings);
    }

    /// The broker has the acknowledgement of a message with QoS 2.
    fn released(&mut self, packet_id: u16) {
        self.messages.remove(&packet_id);
    }

    /// The broker has started a new session, so nothing is sent again.
    fn clear(&mut self) {
        self.messages.clear();
    }
}

/// Message received from MQTT broker.
#[derive(Debug, Clone)]
pub struct MqttMessage {
    pub topic: String,
    pub payload: Vec<u8>,
    pub qos: u8,
    /// The broker had stored the message and sent it because of a new subscription.
    pub retain: bool,
    /// When the message was received from the broker.
    pub received_at: jiff::Timestamp,
    /// Index of the connection it was received on (see [`SubscriptionPlan`]).
    pub connection: usize,
}

/// MQTT handler for connecting to broker and receiving messages.
pub struct MqttHandler {
    client: AsyncClient,
    eventloop: EventLoop,
    connection: usize,
    subscriptions: Vec<Subscription>,
    /// Topic filters of the configuration that this connection does not subscribe to, until
    /// they are removed from the session.
    other_filters: Vec<String>,
    /// The broker accepted all subscriptions, so it knows them if it resumes the session.
    subscribed: bool,
    /// Set if the broker keeps the session, and so repeats unacknowledged messages.
    unconfirmed: Option<Unconfirmed>,
    /// Set if the session can have subscriptions from an earlier configuration.
    leftovers: Option<Leftovers>,
    /// Acknowledgements do not reach the broker any more.
    disconnected: bool,
    skip_retained: bool,
    clock: ReceiveClock,
    tls: bool,
}

impl MqttHandler {
    /// Create the handler of one connection to the broker.
    ///
    /// `connection` is its index in the [`SubscriptionPlan`]. TLS is enabled when `cafile`
    /// or a client certificate is set.
    ///
    /// # Errors
    ///
    /// Returns an error if the TLS certificates or key cannot be loaded.
    pub fn new(
        config: &MqttConfig,
        plan: &SubscriptionPlan,
        connection: usize,
        clock: ReceiveClock,
    ) -> Result<Self, SinqttError> {
        let client_id = match &config.client_id {
            // Each connection needs its own id. The first one uses it as configured.
            Some(id) if connection > 0 => format!("{id}-{}", connection + 1),
            Some(id) => id.clone(),
            None => generate_client_id(),
        };
        debug!("MQTT client id: {client_id}");

        let mut options = MqttOptions::new(client_id, &config.host, config.port);
        options.set_keep_alive(KEEP_ALIVE);
        // With a fixed client id, the broker keeps the subscriptions and queues messages
        // while sinqtt is away. With a random one, nobody would come back for them.
        options.set_clean_session(config.client_id.is_none());
        options.set_max_packet_size(MAX_INCOMING_PACKET_SIZE, MAX_OUTGOING_PACKET_SIZE);

        if let Some(username) = &config.username {
            options.set_credentials(username, config.password.as_deref().unwrap_or_default());
        }

        let tls = crate::tls::client_config(config)?;
        let uses_tls = tls.is_some();
        if let Some(tls) = tls {
            options.set_transport(Transport::tls_with_config(
                rumqttc::TlsConfiguration::Rustls(Arc::new(tls)),
            ));
        }

        let (client, eventloop) = AsyncClient::new(options, 100);

        Ok(Self {
            client,
            eventloop,
            connection,
            subscriptions: plan
                .connections()
                .get(connection)
                .cloned()
                .unwrap_or_default(),
            other_filters: plan.other_filters(connection),
            subscribed: false,
            unconfirmed: config.client_id.is_some().then(Unconfirmed::default),
            leftovers: config.client_id.is_some().then(Leftovers::default),
            disconnected: false,
            skip_retained: config.skip_retained,
            clock,
            tls: uses_tls,
        })
    }

    /// Get a reference to the MQTT client.
    pub fn client(&self) -> &AsyncClient {
        &self.client
    }

    /// The subscriptions of this connection.
    #[must_use]
    pub fn subscriptions(&self) -> &[Subscription] {
        &self.subscriptions
    }

    /// Whether the connection uses TLS.
    #[must_use]
    pub fn uses_tls(&self) -> bool {
        self.tls
    }

    /// Prepare the new connection. `resumed` tells whether the broker kept the session.
    fn connected(&mut self, resumed: bool) {
        // Only requests to subscribe can be left from the last connection. They are made
        // again here if they are needed.
        self.eventloop.pending.clear();
        if resumed {
            self.accept_releases();
            if self.leftovers.as_mut().is_some_and(|l| !l.reconnected()) {
                warn!(
                    "The connection ended twice while subscriptions from an earlier configuration were being removed, so they are left. If messages are stored twice, use a new client_id"
                );
                self.leftovers = None;
            }
        } else {
            self.subscribed = false;
            self.leftovers = None;
            if let Some(unconfirmed) = &mut self.unconfirmed {
                unconfirmed.clear();
            }
        }
        if self.subscribed {
            // Subscribing again would only make the broker send all retained messages again.
            debug!("The broker resumed the session with its subscriptions");
        } else {
            self.subscribe();
        }
        // After subscribing, so that no message is missed between the two.
        if !self.other_filters.is_empty()
            && let Some(leftovers) = &mut self.leftovers
        {
            leftovers.requested();
            self.unsubscribe(self.other_filters.clone());
        }
    }

    /// Subscribe to the topics of this connection.
    fn subscribe(&mut self) {
        if self.subscriptions.is_empty() {
            return;
        }
        for Subscription { filter, qos } in &self.subscriptions {
            info!("Subscribing to topic: {filter} (QoS {qos})");
        }
        let filters = self.subscriptions.iter().map(|subscription| {
            let qos = match subscription.qos {
                0 => QoS::AtMostOnce,
                1 => QoS::AtLeastOnce,
                _ => QoS::ExactlyOnce,
            };
            SubscribeFilter::new(subscription.filter.clone(), qos)
        });
        let subscribe = Subscribe::new_many(filters);
        self.eventloop
            .pending
            .push_back(Request::Subscribe(subscribe));
    }

    /// Remove subscriptions that the session can have from an earlier configuration.
    ///
    /// If they overlap the current ones, messages arrive twice. The broker does not tell
    /// which it has, so the likely ones are removed at the start, and others when a message
    /// hints at them (see [`Leftovers`]). It ignores the ones it does not know.
    fn unsubscribe(&mut self, topics: Vec<String>) {
        self.eventloop
            .pending
            .push_back(Request::Unsubscribe(Unsubscribe { pkid: 0, topics }));
    }

    /// Let rumqttc accept the PUBREL packets of a resumed session.
    ///
    /// The broker repeats a PUBREL that was not answered when the last connection ended, or
    /// sinqtt stopped. rumqttc knows only the packet ids of the current connection. It
    /// would take the PUBREL for an error and end the connection, each time again.
    fn accept_releases(&mut self) {
        let state = &mut self.eventloop.state;
        let events = std::mem::take(&mut state.events);
        for packet_id in 1..=u16::MAX {
            let mut publish = Publish::new("", QoS::ExactlyOnce, Vec::new());
            publish.pkid = packet_id;
            // Only marks the packet id. The answer is not sent, and there can be no error.
            let _ = state.handle_incoming_packet(Packet::Publish(publish));
            state.events.clear();
        }
        state.events = events;
    }

    /// Run the MQTT event loop and send messages to the provided channel.
    ///
    /// - The first connection attempt must succeed; otherwise an error is
    ///   returned so the caller can exit or retry (`--daemon`).
    /// - Once connected, lost connections are re-established automatically
    ///   with exponential backoff, and topics are re-subscribed.
    /// - When `cancel` is triggered, a DISCONNECT is sent and the loop ends.
    ///
    /// Returning drops `tx`, which tells the receiver that no more messages
    /// will arrive.
    ///
    /// # Errors
    ///
    /// Returns an error if the initial connection to the broker fails.
    pub async fn run(
        mut self,
        tx: mpsc::Sender<MqttMessage>,
        cancel: CancellationToken,
    ) -> Result<(), SinqttError> {
        debug!(
            "Starting MQTT event loop, {} subscriptions",
            self.subscriptions.len()
        );

        let mut connected_once = false;
        let mut connected_at: Option<Instant> = None;
        let mut reconnect_delay = RECONNECT_DELAY_MIN;

        loop {
            let event = tokio::select! {
                event = self.eventloop.poll() => event,
                () = cancel.cancelled() => break,
            };

            match event {
                Ok(Event::Incoming(Packet::ConnAck(connack))) => {
                    // rumqttc returns an error if the broker refuses the connection.
                    info!("Connected to MQTT broker");
                    connected_once = true;
                    connected_at = Some(Instant::now());
                    self.connected(connack.session_present);
                }
                Ok(event) => {
                    if self.handle(event, &tx).await.is_err() {
                        warn!("Message receiver dropped, stopping MQTT handler");
                        return Ok(());
                    }
                }
                Err(e) => {
                    if !connected_once {
                        return Err(e.into());
                    }
                    if self.handle_remaining(&tx).await.is_err() {
                        warn!("Message receiver dropped, stopping MQTT handler");
                        return Ok(());
                    }
                    if connected_at
                        .take()
                        .is_some_and(|since| since.elapsed() >= STABLE_CONNECTION)
                    {
                        reconnect_delay = RECONNECT_DELAY_MIN;
                    }
                    error!(
                        "MQTT connection error: {}; reconnecting in {}s",
                        e,
                        reconnect_delay.as_secs()
                    );
                    tokio::select! {
                        () = tokio::time::sleep(reconnect_delay) => {}
                        () = cancel.cancelled() => break,
                    }
                    reconnect_delay = (reconnect_delay * 2).min(RECONNECT_DELAY_MAX);
                }
            }
        }

        self.shutdown(&tx).await;
        Ok(())
    }

    /// Handle an event of an established connection. Fails if nobody receives messages any
    /// more.
    async fn handle(
        &mut self,
        event: Event,
        tx: &mpsc::Sender<MqttMessage>,
    ) -> Result<(), mpsc::error::SendError<MqttMessage>> {
        match event {
            Event::Incoming(Packet::Publish(publish)) => {
                if let Some(msg) = self.receive(publish) {
                    // The broker already has the acknowledgement, so the message must not
                    // be dropped here. Processing never waits, so there is room soon.
                    tx.send(msg).await?;
                }
            }
            Event::Incoming(Packet::SubAck(suback)) => self.check_suback(&suback),
            Event::Incoming(Packet::UnsubAck(_)) => {
                debug!("The broker has removed the other subscriptions");
                // They are removed with the first request.
                self.other_filters.clear();
                if let Some(leftovers) = &mut self.leftovers {
                    leftovers.confirmed();
                }
            }
            Event::Incoming(Packet::PubRel(pubrel)) => {
                if let Some(unconfirmed) = &mut self.unconfirmed {
                    unconfirmed.released(pubrel.pkid);
                }
            }
            Event::Outgoing(Outgoing::PingReq) => {
                if let Some(unconfirmed) = &mut self.unconfirmed {
                    unconfirmed.ping_sent();
                }
            }
            Event::Incoming(Packet::PingResp) => {
                debug!("Ping response received");
                if let Some(unconfirmed) = &mut self.unconfirmed {
                    unconfirmed.ping_answered();
                }
            }
            Event::Incoming(Packet::Disconnect) => warn!("Disconnected by MQTT broker"),
            Event::Incoming(packet) => debug!("MQTT packet: {packet:?}"),
            Event::Outgoing(_) => {}
        }
        Ok(())
    }

    /// Handle what rumqttc read together with the end of the connection. It would return
    /// these events only after the next connection, so the messages would get a wrong time
    /// of receipt, and would be lost if sinqtt stops before.
    async fn handle_remaining(
        &mut self,
        tx: &mpsc::Sender<MqttMessage>,
    ) -> Result<(), mpsc::error::SendError<MqttMessage>> {
        for event in std::mem::take(&mut self.eventloop.state.events) {
            self.handle(event, tx).await?;
        }
        Ok(())
    }

    /// Log which subscriptions the broker refused. Its answers have the order of the filters.
    fn check_suback(&mut self, suback: &SubAck) {
        let refused: Vec<&str> = self
            .subscriptions
            .iter()
            .zip(&suback.return_codes)
            .filter(|(_, code)| matches!(code, SubscribeReasonCode::Failure))
            .map(|(subscription, _)| subscription.filter.as_str())
            .collect();
        self.subscribed = refused.is_empty();
        if refused.is_empty() {
            debug!("Subscription acknowledged: {:?}", suback);
        } else if refused.len() == self.subscriptions.len() {
            error!(
                "The broker refused all subscriptions, so no messages will arrive: {}",
                refused.join(", ")
            );
        } else {
            warn!(
                "The broker refused {} of {} subscriptions: {}",
                refused.len(),
                self.subscriptions.len(),
                refused.join(", ")
            );
        }
    }

    /// Turn a received packet into a message, or `None` if it is to be skipped.
    fn receive(&mut self, publish: Publish) -> Option<MqttMessage> {
        let size = publish.payload.len();
        debug!(
            "Received message on topic: {} ({size} bytes)",
            publish.topic
        );
        if self.disconnected && self.unconfirmed.is_some() && publish.qos != QoS::AtMostOnce {
            debug!(
                "Leaving a message for the next start on topic: {}",
                publish.topic
            );
            return None;
        }
        if let Some(unconfirmed) = &mut self.unconfirmed
            && unconfirmed.is_copy(&publish)
        {
            debug!(
                "Skipped a message that the broker sent again on topic: {}",
                publish.topic
            );
            return None;
        }
        if !self.disconnected
            && let Some(leftovers) = &mut self.leftovers
        {
            let filters =
                leftovers.filters_to_remove(&publish, &self.subscriptions, Instant::now());
            if !filters.is_empty() {
                self.unsubscribe(filters);
            }
        }
        if size > MAX_PAYLOAD_SIZE {
            warn!(
                "Skipped a message of {size} bytes on topic {}: the limit is {MAX_PAYLOAD_SIZE} bytes",
                publish.topic
            );
            return None;
        }
        if publish.retain && self.skip_retained {
            debug!("Skipped a retained message on topic: {}", publish.topic);
            return None;
        }
        Some(MqttMessage {
            topic: publish.topic,
            payload: publish.payload.to_vec(),
            qos: publish.qos as u8,
            retain: publish.retain,
            received_at: self.clock.now(),
            connection: self.connection,
        })
    }

    /// Send DISCONNECT to the broker and wait until it closes the connection.
    ///
    /// Closing it here could reset the connection, if there is something left to read. The
    /// broker would then lose the last acknowledgements and send these messages again.
    async fn shutdown(&mut self, tx: &mpsc::Sender<MqttMessage>) {
        if self.eventloop.network.is_none() {
            // Polling would connect again.
            return;
        }
        info!("Disconnecting from MQTT broker");
        if self.client.try_disconnect().is_err() {
            return;
        }
        let flush = async {
            loop {
                match self.eventloop.poll().await {
                    Ok(Event::Outgoing(Outgoing::Disconnect)) => self.disconnected = true,
                    Err(_) => {
                        self.disconnected = true;
                        break;
                    }
                    Ok(event) => {
                        if self.handle(event, tx).await.is_err() {
                            break;
                        }
                    }
                }
            }
        };
        if tokio::time::timeout(DISCONNECT_TIMEOUT, flush)
            .await
            .is_err()
        {
            debug!("Timed out waiting for MQTT disconnect");
        }
        if self.handle_remaining(tx).await.is_err() {
            warn!("Message receiver dropped, stopping MQTT handler");
        }
    }

    /// Disconnect from the MQTT broker.
    ///
    /// # Errors
    ///
    /// Returns an error if the disconnect request fails.
    pub async fn disconnect(&self) -> Result<(), SinqttError> {
        info!("Disconnecting from MQTT broker");
        self.client.disconnect().await?;
        Ok(())
    }
}

/// Generate a unique client id such as `sinqtt-5f3a9c2e1b7d4a60`.
///
/// Process ids are not unique across containers (often PID 1), and brokers
/// disconnect an existing client when another one connects with the same id.
fn generate_client_id() -> String {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default(),
    );
    format!("sinqtt-{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(nanos: i128) -> jiff::Timestamp {
        jiff::Timestamp::from_nanosecond(nanos).expect("valid timestamp")
    }

    #[test]
    fn test_unique_clock_follows_advancing_clock() {
        let mut clock = UniqueClock::default();
        assert_eq!(clock.next(ts(1_000)), ts(1_000));
        assert_eq!(clock.next(ts(2_000)), ts(2_000));
    }

    #[test]
    fn test_unique_clock_same_reading_gets_distinct_timestamps() {
        let mut clock = UniqueClock::default();
        assert_eq!(clock.next(ts(1_000)), ts(1_000));
        assert_eq!(clock.next(ts(1_000)), ts(1_001));
        assert_eq!(clock.next(ts(1_000)), ts(1_002));
        // Once the clock passes the bumped value, it is used again.
        assert_eq!(clock.next(ts(5_000)), ts(5_000));
    }

    #[test]
    fn test_unique_clock_small_step_back_stays_increasing() {
        let mut clock = UniqueClock::default();
        clock.next(ts(10_000));
        assert_eq!(clock.next(ts(9_000)), ts(10_001));
    }

    #[test]
    fn test_unique_clock_follows_large_step_back() {
        let mut clock = UniqueClock::default();
        let later = 1_000_000_000_000;
        clock.next(ts(later));
        let stepped_back = later - 5_000_000_000;
        assert_eq!(clock.next(ts(stepped_back)), ts(stepped_back));
    }

    #[test]
    fn test_receive_clock_is_shared() {
        let clock = ReceiveClock::default();
        let other = clock.clone();
        let times: Vec<_> = (0..100).flat_map(|_| [clock.now(), other.now()]).collect();
        assert!(times.windows(2).all(|pair| pair[0] < pair[1]));
    }

    fn make_config(host: &str, port: u16) -> MqttConfig {
        MqttConfig {
            host: host.to_string(),
            port,
            client_id: None,
            username: None,
            password: None,
            cafile: None,
            certfile: None,
            keyfile: None,
            skip_retained: false,
        }
    }

    fn make_handler(config: &MqttConfig, connection: usize) -> Result<MqttHandler, SinqttError> {
        // The first connection has a/+/c and b/+, the second one a/b/+.
        let plan = SubscriptionPlan::new([("a/+/c", 1), ("a/b/+", 1), ("b/+", 1)]);
        MqttHandler::new(config, &plan, connection, ReceiveClock::default())
    }

    fn publish(topic: &str, payload: Vec<u8>, retain: bool) -> Publish {
        let mut publish = Publish::new(topic, QoS::AtLeastOnce, payload);
        publish.retain = retain;
        publish
    }

    #[test]
    fn test_mqtt_handler_creation() {
        let handler = make_handler(&make_config("localhost", 1883), 0).expect("handler");
        assert!(!handler.uses_tls());
        assert_eq!(handler.subscriptions().len(), 2);
    }

    #[test]
    fn test_mqtt_handler_with_auth() {
        let mut config = MqttConfig {
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            ..make_config("localhost", 1883)
        };
        assert!(make_handler(&config, 0).is_ok());
        config.password = None;
        assert!(make_handler(&config, 0).is_ok());
    }

    #[test]
    fn test_client_id_and_session() {
        let options = |config: &MqttConfig, connection| {
            let handler = make_handler(config, connection).expect("handler");
            let options = &handler.eventloop.mqtt_options;
            (options.client_id(), options.clean_session())
        };

        let mut config = make_config("localhost", 1883);
        let (first, clean) = options(&config, 0);
        assert!(first.starts_with("sinqtt-"));
        assert!(clean, "nobody returns to the session of a random id");
        assert_ne!(options(&config, 0).0, first);

        config.client_id = Some("gateway".to_string());
        assert_eq!(options(&config, 0), ("gateway".to_string(), false));
        assert_eq!(options(&config, 1), ("gateway-2".to_string(), false));
    }

    #[test]
    fn test_receive_skips_too_large_payloads() {
        let mut handler = make_handler(&make_config("localhost", 1883), 1).expect("handler");
        let msg = handler
            .receive(publish("a/b", vec![b'x'; MAX_PAYLOAD_SIZE], false))
            .expect("a payload of the largest size is processed");
        assert_eq!((msg.topic.as_str(), msg.qos, msg.connection), ("a/b", 1, 1));
        let too_large = publish("a/b", vec![b'x'; MAX_PAYLOAD_SIZE + 1], true);
        assert!(handler.receive(too_large).is_none());
    }

    #[test]
    fn test_receive_skips_retained_messages_if_configured() {
        let mut config = make_config("localhost", 1883);
        let mut handler = make_handler(&config, 0).expect("handler");
        let msg = handler.receive(publish("a", b"1".to_vec(), true));
        assert!(msg.is_some_and(|msg| msg.retain));

        config.skip_retained = true;
        let mut handler = make_handler(&config, 0).expect("handler");
        assert!(handler.receive(publish("a", b"1".to_vec(), true)).is_none());
        assert!(
            handler
                .receive(publish("a", b"1".to_vec(), false))
                .is_some()
        );
    }

    /// Whether each of the messages, given as (packet id, payload, DUP), is a copy.
    fn copies<const N: usize>(
        unconfirmed: &mut Unconfirmed,
        messages: [(u16, &str, bool); N],
    ) -> [bool; N] {
        messages.map(|(packet_id, payload, dup)| {
            let mut publish = publish("a", payload.into(), false);
            publish.pkid = packet_id;
            publish.dup = dup;
            unconfirmed.is_copy(&publish)
        })
    }

    #[test]
    fn test_repeated_messages_are_recognized() {
        let mut unconfirmed = Unconfirmed::default();
        assert_eq!(
            copies(
                &mut unconfirmed,
                [
                    (1, "x", false),
                    (1, "x", true),
                    // Again after another broken connection.
                    (1, "x", true),
                    // Marked as a duplicate, but the first copy was lost on its way.
                    (2, "x", true),
                    // Another message with an id that is free again.
                    (1, "y", true),
                    (1, "y", false),
                ]
            ),
            [false, true, true, false, false, false]
        );
    }

    #[test]
    fn test_acknowledged_messages_are_forgotten() {
        let mut unconfirmed = Unconfirmed::default();
        copies(&mut unconfirmed, [(1, "x", false)]);
        unconfirmed.ping_sent();
        // The broker may have sent it before it read the ping.
        copies(&mut unconfirmed, [(2, "x", false)]);
        assert_eq!(copies(&mut unconfirmed, [(1, "x", true)]), [true]);

        let mut unconfirmed = Unconfirmed::default();
        copies(&mut unconfirmed, [(1, "x", false)]);
        unconfirmed.ping_sent();
        copies(&mut unconfirmed, [(2, "x", false), (3, "x", false)]);
        unconfirmed.ping_answered();
        unconfirmed.released(3);
        // The broker has the acknowledgements of 1 and 3, so these are new messages with
        // the same value.
        assert_eq!(
            copies(
                &mut unconfirmed,
                [(1, "x", true), (2, "x", true), (3, "x", true)]
            ),
            [false, true, false]
        );

        unconfirmed.clear();
        assert_eq!(copies(&mut unconfirmed, [(2, "x", true)]), [false]);
    }

    #[test]
    fn test_refused_subscriptions_are_asked_for_again() {
        let mut handler = make_handler(&make_config("localhost", 1883), 0).expect("handler");
        let accepted = SubscribeReasonCode::Success(QoS::AtLeastOnce);
        handler.check_suback(&SubAck::new(
            1,
            vec![accepted, SubscribeReasonCode::Failure],
        ));
        assert!(!handler.subscribed);
        handler.check_suback(&SubAck::new(1, vec![accepted, accepted]));
        assert!(handler.subscribed);
    }

    #[test]
    fn test_tls_missing_ca_file_is_error() {
        let config = MqttConfig {
            cafile: Some("/nonexistent/ca.crt".into()),
            ..make_config("localhost", 8883)
        };
        assert!(matches!(make_handler(&config, 0), Err(SinqttError::Tls(_))));
    }
}
