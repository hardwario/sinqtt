//! MQTT client handler.

use crate::config::MqttConfig;
use crate::error::SinqttError;
use rumqttc::{
    AsyncClient, Event, EventLoop, MqttOptions, Outgoing, Packet, QoS, SubscribeFilter,
    SubscribeReasonCode, Transport,
};
use std::hash::{BuildHasher, Hasher};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Largest incoming MQTT packet accepted (payload plus headers).
///
/// rumqttc's default is 10 KiB, which is too small for many JSON payloads.
pub const MAX_PACKET_SIZE: usize = 1024 * 1024;

/// Keep-alive interval sent to the broker.
const KEEP_ALIVE: Duration = Duration::from_secs(60);
/// First delay before reconnecting after a lost connection.
const RECONNECT_DELAY_MIN: Duration = Duration::from_secs(1);
/// Longest delay between reconnection attempts.
const RECONNECT_DELAY_MAX: Duration = Duration::from_secs(30);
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

/// Message received from MQTT broker.
#[derive(Debug, Clone)]
pub struct MqttMessage {
    pub topic: String,
    pub payload: Vec<u8>,
    pub qos: u8,
    /// When the message was received from the broker.
    pub received_at: jiff::Timestamp,
}

/// MQTT handler for connecting to broker and receiving messages.
pub struct MqttHandler {
    client: AsyncClient,
    eventloop: EventLoop,
    topics: Vec<String>,
    tls: bool,
}

impl MqttHandler {
    /// Create a new MQTT handler from configuration.
    ///
    /// TLS is enabled when `cafile` is set.
    ///
    /// # Errors
    ///
    /// Returns an error if the TLS certificates or key cannot be loaded.
    pub fn new(config: &MqttConfig, topics: Vec<String>) -> Result<Self, SinqttError> {
        let client_id = generate_client_id();
        debug!("MQTT client id: {client_id}");

        let mut options = MqttOptions::new(client_id, &config.host, config.port);
        options.set_keep_alive(KEEP_ALIVE);
        options.set_clean_session(true);
        options.set_max_packet_size(MAX_PACKET_SIZE, MAX_PACKET_SIZE);

        if let Some(username) = &config.username {
            options.set_credentials(username, config.password.as_deref().unwrap_or_default());
        }

        let tls = config.cafile.is_some();
        if tls {
            options.set_transport(create_tls_transport(config)?);
        }

        let (client, eventloop) = AsyncClient::new(options, 100);

        Ok(Self {
            client,
            eventloop,
            topics,
            tls,
        })
    }

    /// Get a reference to the MQTT client.
    pub fn client(&self) -> &AsyncClient {
        &self.client
    }

    /// Topic filters this handler subscribes to.
    #[must_use]
    pub fn topics(&self) -> &[String] {
        &self.topics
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
        if self.topics.is_empty() {
            return Ok(());
        }
        for topic in &self.topics {
            info!("Subscribing to topic: {}", topic);
        }
        let filters = self
            .topics
            .iter()
            .map(|topic| SubscribeFilter::new(topic.clone(), QoS::AtLeastOnce));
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
        info!(
            "Starting MQTT event loop, {} topics configured",
            self.topics.len()
        );

        let mut connected_once = false;
        let mut reconnect_delay = RECONNECT_DELAY_MIN;
        let mut clock = UniqueClock::default();

        loop {
            let event = tokio::select! {
                event = self.eventloop.poll() => event,
                () = cancel.cancelled() => break,
            };

            match event {
                Ok(Event::Incoming(Packet::ConnAck(connack))) => {
                    if connack.code == rumqttc::ConnectReturnCode::Success {
                        info!("Connected to MQTT broker");
                        connected_once = true;
                        reconnect_delay = RECONNECT_DELAY_MIN;
                        if let Err(e) = self.subscribe_topics() {
                            error!("Failed to subscribe to topics: {}", e);
                        }
                    } else {
                        error!("MQTT connection refused: {:?}", connack.code);
                    }
                }
                Ok(Event::Incoming(Packet::SubAck(suback))) => {
                    let failed = suback
                        .return_codes
                        .iter()
                        .filter(|code| matches!(code, SubscribeReasonCode::Failure))
                        .count();
                    if failed > 0 {
                        warn!("Broker rejected {failed} topic subscription(s)");
                    } else {
                        debug!("Subscription acknowledged: {:?}", suback);
                    }
                }
                Ok(Event::Incoming(Packet::Publish(publish))) => {
                    debug!(
                        "Received message on topic: {} ({} bytes)",
                        publish.topic,
                        publish.payload.len()
                    );

                    let msg = MqttMessage {
                        topic: publish.topic,
                        payload: publish.payload.to_vec(),
                        qos: publish.qos as u8,
                        received_at: clock.next(jiff::Timestamp::now()),
                    };

                    tokio::select! {
                        result = tx.send(msg) => {
                            if result.is_err() {
                                warn!("Message receiver dropped, stopping MQTT handler");
                                return Ok(());
                            }
                        }
                        () = cancel.cancelled() => break,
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

        self.shutdown().await;
        Ok(())
    }

    /// Send DISCONNECT to the broker and give the event loop a moment to flush it.
    async fn shutdown(&mut self) {
        info!("Disconnecting from MQTT broker");
        if self.client.try_disconnect().is_err() {
            return;
        }
        let flush = async {
            loop {
                match self.eventloop.poll().await {
                    Ok(Event::Outgoing(Outgoing::Disconnect)) | Err(_) => break,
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

/// Create the TLS transport from the configured PEM files.
fn create_tls_transport(config: &MqttConfig) -> Result<Transport, SinqttError> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use std::sync::Arc;

    let tls_error = |what: &str, path: &std::path::Path, e: &dyn std::fmt::Display| {
        SinqttError::Tls(format!("{what} {}: {e}", path.display()))
    };

    let cafile = config
        .cafile
        .as_ref()
        .ok_or_else(|| SinqttError::Tls("cafile is required for TLS".to_string()))?;

    let mut roots = rustls::RootCertStore::empty();
    let ca_certs = CertificateDer::pem_file_iter(cafile)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|e| tls_error("cannot read CA certificates from", cafile, &e))?;
    let (added, _ignored) = roots.add_parsable_certificates(ca_certs);
    if added == 0 {
        return Err(SinqttError::Tls(format!(
            "no valid CA certificate found in {}",
            cafile.display()
        )));
    }

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| SinqttError::Tls(e.to_string()))?
        .with_root_certificates(roots);

    let client_config = match (&config.certfile, &config.keyfile) {
        (Some(certfile), Some(keyfile)) => {
            let chain = CertificateDer::pem_file_iter(certfile)
                .and_then(Iterator::collect::<Result<Vec<_>, _>>)
                .map_err(|e| tls_error("cannot read client certificate from", certfile, &e))?;
            let key = PrivateKeyDer::from_pem_file(keyfile)
                .map_err(|e| tls_error("cannot read private key from", keyfile, &e))?;
            builder
                .with_client_auth_cert(chain, key)
                .map_err(|e| SinqttError::Tls(format!("invalid client certificate/key: {e}")))?
        }
        _ => builder.with_no_client_auth(),
    };

    Ok(Transport::tls_with_config(
        rumqttc::TlsConfiguration::Rustls(Arc::new(client_config)),
    ))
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
    use std::path::PathBuf;

    fn make_config(host: &str, port: u16) -> MqttConfig {
        MqttConfig {
            host: host.to_string(),
            port,
            username: None,
            password: None,
            cafile: None,
            certfile: None,
            keyfile: None,
        }
    }

    #[test]
    fn test_mqtt_handler_creation() {
        let config = make_config("localhost", 1883);
        let topics = vec!["test/#".to_string()];
        let handler = MqttHandler::new(&config, topics);
        assert!(handler.is_ok_and(|h| !h.uses_tls()));
    }

    #[test]
    fn test_mqtt_handler_with_auth() {
        let config = MqttConfig {
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            ..make_config("localhost", 1883)
        };
        let handler = MqttHandler::new(&config, vec!["test/+/temp".to_string()]);
        assert!(handler.is_ok());
    }

    #[test]
    fn test_mqtt_handler_username_without_password() {
        let config = MqttConfig {
            username: Some("user".to_string()),
            ..make_config("localhost", 1883)
        };
        assert!(MqttHandler::new(&config, vec!["a".to_string()]).is_ok());
    }

    #[test]
    fn test_mqtt_message_struct() {
        let msg = MqttMessage {
            topic: "test/sensor/temp".to_string(),
            payload: b"25.5".to_vec(),
            qos: 1,
            received_at: jiff::Timestamp::UNIX_EPOCH,
        };

        assert_eq!(msg.topic, "test/sensor/temp");
        assert_eq!(msg.payload, b"25.5");
        assert_eq!(msg.qos, 1);
    }

    #[test]
    fn test_mqtt_handler_multiple_topics() {
        let config = make_config("localhost", 1883);
        let topics = vec![
            "node/+/temperature".to_string(),
            "node/+/humidity".to_string(),
            "stat/#".to_string(),
        ];
        let handler = MqttHandler::new(&config, topics);
        assert_eq!(handler.map(|h| h.topics().len()).ok(), Some(3));
    }

    #[test]
    fn test_client_ids_are_unique() {
        let a = generate_client_id();
        let b = generate_client_id();
        assert!(a.starts_with("sinqtt-"));
        assert_ne!(a, b);
    }

    #[test]
    fn test_tls_missing_ca_file_is_error() {
        let config = MqttConfig {
            cafile: Some(PathBuf::from("/nonexistent/ca.crt")),
            ..make_config("localhost", 8883)
        };
        let result = MqttHandler::new(&config, vec!["test/#".to_string()]);
        assert!(matches!(result, Err(SinqttError::Tls(_))));
    }

    #[test]
    fn test_tls_ca_file_without_certificates_is_error() {
        use std::io::Write;

        let mut ca = tempfile::NamedTempFile::new().expect("create temp file");
        ca.write_all(b"not a certificate\n")
            .expect("write temp file");

        let config = MqttConfig {
            cafile: Some(ca.path().to_path_buf()),
            ..make_config("localhost", 8883)
        };
        let result = MqttHandler::new(&config, vec!["test/#".to_string()]);
        assert!(matches!(result, Err(SinqttError::Tls(_))));
    }
}
