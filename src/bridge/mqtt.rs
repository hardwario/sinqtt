//! MQTT client handler.

use super::topics::Subscription;
use crate::config::MqttConfig;
use crate::error::SinqttError;
use rumqttc::{
    AsyncClient, Event, EventLoop, MqttOptions, Outgoing, Packet, Publish, QoS, SubAck,
    SubscribeFilter, SubscribeReasonCode, Transport,
};
use std::hash::{BuildHasher, Hasher};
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
/// How long to wait for the DISCONNECT packet to be sent on shutdown.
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

/// A [`UniqueClock`] for all connections to the broker, so that messages received on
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
    /// Index of the connection it was received on (see
    /// [`SubscriptionPlan`](super::SubscriptionPlan)).
    pub connection: usize,
}

/// MQTT handler for connecting to broker and receiving messages.
pub struct MqttHandler {
    client: AsyncClient,
    eventloop: EventLoop,
    connection: usize,
    subscriptions: Vec<Subscription>,
    /// The broker accepted all subscriptions, so it knows them if it resumes the session.
    subscribed: bool,
    skip_retained: bool,
    clock: ReceiveClock,
    tls: bool,
}

impl MqttHandler {
    /// Create the handler of one connection to the broker.
    ///
    /// `connection` is its index in the [`SubscriptionPlan`](super::SubscriptionPlan). TLS
    /// is enabled when `cafile` or a client certificate is set.
    ///
    /// # Errors
    ///
    /// Returns an error if the TLS certificates or key cannot be loaded.
    pub fn new(
        config: &MqttConfig,
        connection: usize,
        subscriptions: Vec<Subscription>,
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
            subscriptions,
            subscribed: false,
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

    /// Subscribe to all configured topics with a single SUBSCRIBE packet.
    ///
    /// A single request keeps this from blocking on the client's request
    /// channel, which is only drained while the event loop is polled.
    fn subscribe_topics(&self) -> Result<(), SinqttError> {
        if self.subscriptions.is_empty() {
            return Ok(());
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
        self.client.try_subscribe_many(filters)?;
        Ok(())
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
                    if connack.session_present && self.subscribed {
                        // Subscribing again would only make the broker send all retained
                        // messages again.
                        debug!("The broker resumed the session with its subscriptions");
                    } else if let Err(e) = self.subscribe_topics() {
                        error!("Failed to subscribe to topics: {}", e);
                    }
                }
                Ok(Event::Incoming(Packet::SubAck(suback))) => self.check_suback(&suback),
                Ok(Event::Incoming(Packet::Publish(publish))) => {
                    let Some(msg) = self.receive(publish) else {
                        continue;
                    };
                    // The broker already has the acknowledgement, so the message must not
                    // be dropped here. Processing never waits, so there is room soon.
                    if tx.send(msg).await.is_err() {
                        warn!("Message receiver dropped, stopping MQTT handler");
                        return Ok(());
                    }
                }
                Ok(Event::Incoming(Packet::PingResp)) => {
                    debug!("Ping response received");
                }
                Ok(Event::Incoming(Packet::Disconnect)) => {
                    warn!("Disconnected by MQTT broker");
                }
                Ok(Event::Outgoing(_)) => {
                    // Outgoing events are internal, ignore
                }
                Ok(event) => {
                    debug!("MQTT event: {:?}", event);
                }
                Err(e) => {
                    if !connected_once {
                        return Err(e.into());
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
    fn receive(&self, publish: Publish) -> Option<MqttMessage> {
        let size = publish.payload.len();
        debug!(
            "Received message on topic: {} ({size} bytes)",
            publish.topic
        );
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

    /// Send DISCONNECT to the broker and give the event loop a moment to flush it.
    async fn shutdown(&mut self, tx: &mpsc::Sender<MqttMessage>) {
        info!("Disconnecting from MQTT broker");
        if self.client.try_disconnect().is_err() {
            return;
        }
        let flush = async {
            loop {
                match self.eventloop.poll().await {
                    Ok(Event::Outgoing(Outgoing::Disconnect)) | Err(_) => break,
                    // Messages read before the DISCONNECT are already acknowledged.
                    Ok(Event::Incoming(Packet::Publish(publish))) => {
                        if let Some(msg) = self.receive(publish)
                            && tx.send(msg).await.is_err()
                        {
                            break;
                        }
                    }
                    Ok(_) => {}
                }
            }
        };
        if tokio::time::timeout(DISCONNECT_TIMEOUT, flush)
            .await
            .is_err()
        {
            debug!("Timed out waiting for MQTT disconnect");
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
        let subscriptions = ["a/#", "b/+"]
            .map(|filter| Subscription {
                filter: filter.to_string(),
                qos: 1,
            })
            .to_vec();
        MqttHandler::new(config, connection, subscriptions, ReceiveClock::default())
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
        let handler = make_handler(&make_config("localhost", 1883), 1).expect("handler");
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
        let handler = make_handler(&config, 0).expect("handler");
        let msg = handler.receive(publish("a", b"1".to_vec(), true));
        assert!(msg.is_some_and(|msg| msg.retain));

        config.skip_retained = true;
        let handler = make_handler(&config, 0).expect("handler");
        assert!(handler.receive(publish("a", b"1".to_vec(), true)).is_none());
        assert!(
            handler
                .receive(publish("a", b"1".to_vec(), false))
                .is_some()
        );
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
