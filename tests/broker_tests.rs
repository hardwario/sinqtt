//! Tests of the sinqtt binary with an MQTT broker and a mock `InfluxDB` server.
//!
//! Those with a real broker need Mosquitto (`mosquitto` and `mosquitto_pub`), so they run
//! only on request: `cargo test --test broker_tests -- --ignored`

mod common;

use common::MockServer;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const TIMEOUT: Duration = Duration::from_secs(20);

/// Wait until the condition is true.
async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TIMEOUT, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    listener.local_addr().expect("local address").port()
}

/// A Mosquitto process on a free port.
struct Broker {
    process: Child,
    port: u16,
}

impl Broker {
    async fn start() -> Self {
        let port = free_port().await;
        let process = Self::spawn(port).await;
        Self { process, port }
    }

    async fn spawn(port: u16) -> Child {
        // Without a configuration file, it accepts any client from this computer. On Ubuntu,
        // AppArmor lets it read files only from /etc/mosquitto.
        let process = Command::new("mosquitto")
            .args(["-p", &port.to_string()])
            .stderr(Stdio::null())
            .spawn()
            .expect("mosquitto is installed");
        wait_until("Mosquitto starts", || {
            std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
        })
        .await;
        process
    }

    /// Stop the broker and start it again. It forgets all sessions.
    async fn restart(&mut self) {
        self.stop();
        self.process = Self::spawn(self.port).await;
    }

    fn stop(&mut self) {
        self.process.kill().expect("Mosquitto runs");
        self.process.wait().expect("Mosquitto ends");
    }

    fn publish(&self, topic: &str, payload: &[u8], retain: bool) {
        let mut command = Command::new("mosquitto_pub");
        command
            .args(["-h", "127.0.0.1", "-q", "1", "-t", topic])
            .arg(if payload.is_empty() { "-n" } else { "-s" })
            .args(["-p", &self.port.to_string()])
            .stdin(Stdio::piped());
        if retain {
            command.arg("-r");
        }
        let mut process = command.spawn().expect("mosquitto_pub is installed");
        process
            .stdin
            .take()
            .expect("standard input")
            .write_all(payload)
            .expect("payload");
        assert!(process.wait().expect("mosquitto_pub ends").success());
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        // Fails only if the process has already ended.
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// A running sinqtt.
struct Bridge {
    process: Child,
    log: PathBuf,
    _dir: TempDir,
}

impl Bridge {
    /// Start sinqtt with a point for each topic filter, whose measurement is `m0`, `m1`...
    fn start(broker_port: u16, influxdb: &MockServer, mqtt: &str, topics: &[&str]) -> Self {
        let points: String = topics
            .iter()
            .enumerate()
            .map(|(i, topic)| {
                format!("  - {{measurement: m{i}, topic: {topic}, fields: {{v: $.payload}}}}\n")
            })
            .collect();
        Self::start_with_points(broker_port, influxdb, mqtt, &points)
    }

    fn start_with_points(
        broker_port: u16,
        influxdb: &MockServer,
        mqtt: &str,
        points: &str,
    ) -> Self {
        let dir = TempDir::new().expect("directory");
        let config = dir.path().join("config.yml");
        std::fs::write(
            &config,
            format!(
                "mqtt:\n  host: 127.0.0.1\n  port: {broker_port}\n{mqtt}\n\
                 influxdb: {{host: 127.0.0.1, port: {}, token: t, org: o, bucket: b}}\n\
                 points:\n{points}",
                influxdb.port
            ),
        )
        .expect("configuration");
        let log = dir.path().join("log");
        let process = Command::new(env!("CARGO_BIN_EXE_sinqtt"))
            .arg("--debug")
            .arg("-c")
            .arg(config)
            .env_remove("RUST_LOG")
            .stderr(File::create(&log).expect("log"))
            .spawn()
            .expect("sinqtt starts");
        Self {
            process,
            log,
            _dir: dir,
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).expect("log")
    }

    /// Wait until the log contains the text a number of times.
    async fn wait_for_log(&self, text: &str, count: usize) {
        let start = Instant::now();
        while self.log().matches(text).count() < count {
            assert!(
                start.elapsed() < TIMEOUT,
                "{count} x '{text}' not in the log:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Stop once everything published so far has arrived. The log is returned.
    ///
    /// An empty message, which gives no point, is sent as the last one to `topic`, and
    /// arrives on a number of connections. The broker may hold messages back for some
    /// milliseconds: Mosquitto does not set `TCP_NODELAY` by default.
    async fn stop_after_delivery(self, broker: &Broker, topic: &str, connections: usize) -> String {
        broker.publish(topic, b"", false);
        self.wait_for_log(
            &format!("Received message on topic: {topic} (0 bytes)"),
            connections,
        )
        .await;
        self.stop().await
    }

    async fn wait_until_subscribed(&self, connections: usize) {
        self.wait_for_log("Subscription acknowledged", connections)
            .await;
    }

    /// Stop with SIGTERM, which writes everything received so far. Returns the log.
    async fn stop(mut self) -> String {
        let pid = self.process.id().to_string();
        let killed = Command::new("kill").arg(&pid).status().expect("kill");
        assert!(killed.success());
        let process = &mut self.process;
        wait_until("sinqtt stops", || {
            process.try_wait().expect("status").is_some()
        })
        .await;
        self.log()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Fails only if the process has already ended.
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

async fn influxdb() -> MockServer {
    MockServer::start(|_| (204, String::new())).await
}

/// All lines written so far without their timestamps, sorted.
fn written(influxdb: &MockServer) -> Vec<String> {
    let mut lines: Vec<String> = influxdb
        .requests()
        .iter()
        .flat_map(|request| request.body.lines())
        .filter_map(|line| line.rsplit_once(' '))
        .map(|(line, _timestamp)| line.to_string())
        .collect();
    lines.sort();
    lines
}

#[tokio::test]
#[ignore = "needs Mosquitto"]
async fn test_overlapping_filters_store_each_point_once() {
    let broker = Broker::start().await;
    let influxdb = influxdb().await;
    let bridge = Bridge::start(
        broker.port,
        &influxdb,
        "",
        &["a/#", "a/+/t", "+/x/#", "a/b/t"],
    );
    bridge.wait_until_subscribed(2).await;

    broker.publish("a/b/t", b"1", false);
    broker.publish("a/x/t", b"2", false);
    broker.publish("c/x", b"3", false);
    bridge.stop_after_delivery(&broker, "a/x/end", 2).await;

    assert_eq!(
        written(&influxdb),
        [
            "m0 v=1i", "m0 v=2i", "m1 v=1i", "m1 v=2i", "m2 v=2i", "m2 v=3i", "m3 v=1i"
        ]
    );
}

#[tokio::test]
#[ignore = "needs Mosquitto"]
async fn test_large_retained_message_does_not_stop_the_bridge() {
    let broker = Broker::start().await;
    let influxdb = influxdb().await;
    // Over the limit of sinqtt, but under the default one of Mosquitto (2 MB).
    broker.publish("a/firmware", &vec![b'x'; 1_500_000], true);
    let bridge = Bridge::start(broker.port, &influxdb, "", &["a/#"]);
    bridge
        .wait_for_log("Skipped a message of 1500000 bytes on topic a/firmware", 1)
        .await;

    broker.publish("a/t", b"1", false);
    let log = bridge.stop_after_delivery(&broker, "a/end", 1).await;

    assert_eq!(written(&influxdb), ["m0 v=1i"]);
    assert!(!log.contains("connection error"), "{log}");
}

#[tokio::test]
#[ignore = "needs Mosquitto"]
async fn test_client_id_keeps_messages_sent_during_a_restart() {
    let broker = Broker::start().await;
    let influxdb = influxdb().await;
    // Overlapping filters, so that both connections have to keep their session.
    let topics = ["a/#", "+/t"];
    let start = || Bridge::start(broker.port, &influxdb, "  client_id: gateway", &topics);

    let bridge = start();
    bridge.wait_until_subscribed(2).await;
    bridge.stop().await;
    broker.publish("a/t", b"1", false);
    let bridge = start();
    bridge.wait_until_subscribed(2).await;
    broker.publish("a/t", b"2", false);
    // The same topic, because it has to arrive on both connections.
    bridge.stop_after_delivery(&broker, "a/t", 2).await;

    assert_eq!(
        written(&influxdb),
        ["m0 v=1i", "m0 v=2i", "m1 v=1i", "m1 v=2i"]
    );
}

#[tokio::test]
#[ignore = "needs Mosquitto"]
async fn test_added_topic_that_overlaps_an_earlier_one_stores_points_once() {
    let broker = Broker::start().await;
    let influxdb = influxdb().await;
    let start =
        |topics: &[&str]| Bridge::start(broker.port, &influxdb, "  client_id: gateway", topics);

    let bridge = start(&["a/+/t"]);
    bridge.wait_until_subscribed(1).await;
    bridge.stop().await;
    // The broker still has the subscription to a/+/t.
    let bridge = start(&["a/+/t", "a/#"]);
    bridge.wait_for_log("The broker has removed", 1).await;
    broker.publish("a/b/t", b"1", false);
    bridge.stop_after_delivery(&broker, "a/end", 1).await;

    assert_eq!(written(&influxdb), ["m0 v=1i", "m1 v=1i"]);
}

#[tokio::test]
#[ignore = "needs Mosquitto"]
async fn test_subscriptions_of_an_earlier_configuration_are_removed() {
    // The first messages give the old subscription away, because no point uses their topic
    // or because they are equal. Not every version of Mosquitto delivers a message twice.
    for (earlier, current, first, expected) in [
        ("a/#", "a/t", "a/x", vec!["m0 v=3i"]),
        ("a/t", "a/#", "a/t", vec!["m0 v=2i", "m0 v=3i"]),
    ] {
        let broker = Broker::start().await;
        let influxdb = influxdb().await;
        let start =
            |topics: &[&str]| Bridge::start(broker.port, &influxdb, "  client_id: gateway", topics);

        let bridge = start(&[earlier]);
        bridge.wait_until_subscribed(1).await;
        bridge.stop().await;
        let bridge = start(&[current, "b"]);
        bridge.wait_until_subscribed(1).await;
        broker.publish(first, b"1", false);
        broker.publish(first, b"1", false);
        bridge.wait_for_log("The broker has removed", 1).await;
        broker.publish("a/x", b"2", false);
        broker.publish("a/t", b"3", false);
        let log = bridge.stop_after_delivery(&broker, "b", 1).await;

        let mut stored = written(&influxdb);
        stored.retain(|line| line != "m0 v=1i");
        assert_eq!(stored, expected, "{log}");
        let unused = "Ignoring messages on topic a/x, which no point uses";
        assert_eq!(log.contains(unused), first == "a/x", "{log}");
        assert!(!log.contains("connection error"), "{log}");
    }
}

#[tokio::test]
#[ignore = "needs Mosquitto"]
async fn test_qos_2_continues_after_restarts_under_load() {
    let broker = Broker::start().await;
    let influxdb = influxdb().await;
    let dir = TempDir::new().expect("directory");
    let values = dir.path().join("values");
    let numbers: Vec<String> = (10_000..14_000).map(|i| i.to_string()).collect();
    std::fs::write(&values, numbers.join("\n")).expect("values");
    let start = || {
        Bridge::start_with_points(
            broker.port,
            &influxdb,
            "  client_id: gateway",
            "  - {measurement: m0, topic: a/t, qos: 2, fields: {v: $.payload}}\n",
        )
    };

    let mut bridge = start();
    bridge.wait_until_subscribed(1).await;
    let mut publisher = Command::new("mosquitto_pub")
        .args(["-h", "127.0.0.1", "-q", "2", "-t", "a/t", "-l"])
        .args(["-p", &broker.port.to_string()])
        .stdin(File::open(&values).expect("values"))
        .spawn()
        .expect("mosquitto_pub is installed");
    let mut logs = String::new();
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        logs += &bridge.stop().await;
        bridge = start();
    }
    assert!(publisher.wait().expect("mosquitto_pub ends").success());
    // The queue of the broker is limited, so later messages may be missing, but not this one.
    bridge.wait_until_subscribed(1).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    broker.publish("a/t", b"1", false);
    bridge
        .wait_for_log("Received message on topic: a/t (1 bytes)", 1)
        .await;
    logs += &bridge.stop().await;

    assert!(!logs.contains("connection error"), "{logs}");
    let stored = written(&influxdb);
    let mut unique = stored.clone();
    unique.dedup();
    assert_eq!(stored, unique, "no message is stored twice");
    assert!(stored.contains(&"m0 v=1i".to_string()));
}

#[tokio::test]
#[ignore = "needs Mosquitto"]
async fn test_retained_messages_can_be_skipped() {
    let broker = Broker::start().await;
    broker.publish("a/t", b"1", true);
    for (option, expected) in [
        ("", vec!["m0 v=1i", "m0 v=2i"]),
        ("  skip_retained: true", vec!["m0 v=2i"]),
    ] {
        let influxdb = influxdb().await;
        let bridge = Bridge::start(broker.port, &influxdb, option, &["a/#"]);
        bridge.wait_until_subscribed(1).await;
        broker.publish("a/t", b"2", false);
        bridge.stop_after_delivery(&broker, "a/end", 1).await;
        assert_eq!(written(&influxdb), expected, "{option}");
    }
}

#[tokio::test]
#[ignore = "needs Mosquitto"]
async fn test_shared_subscription_divides_messages() {
    let broker = Broker::start().await;
    let influxdb = influxdb().await;
    let start = || Bridge::start(broker.port, &influxdb, "", &["$share/group/a/+"]);
    let bridges = [start(), start()];
    for bridge in &bridges {
        bridge.wait_until_subscribed(1).await;
    }

    for i in 10..30 {
        broker.publish("a/t", i.to_string().as_bytes(), false);
    }
    // Each message goes to only one of them, so a last message would not reach both.
    wait_until("all messages are stored", || written(&influxdb).len() >= 20).await;
    for bridge in bridges {
        let log = bridge.stop().await;
        assert!(log.contains("Queued for InfluxDB"), "both have a share");
    }

    let expected: Vec<String> = (10..30).map(|i| format!("m0 v={i}i")).collect();
    assert_eq!(written(&influxdb), expected);
}

#[tokio::test]
#[ignore = "needs Mosquitto"]
async fn test_reconnects_and_subscribes_again() {
    let mut broker = Broker::start().await;
    let influxdb = influxdb().await;
    let bridge = Bridge::start(broker.port, &influxdb, "  client_id: gateway", &["a/#"]);
    bridge.wait_until_subscribed(1).await;

    // The broker loses the session, so the subscriptions have to be sent again.
    broker.restart().await;
    bridge.wait_until_subscribed(2).await;
    broker.publish("a/t", b"1", false);
    bridge.stop_after_delivery(&broker, "a/end", 1).await;

    assert_eq!(written(&influxdb), ["m0 v=1i"]);
}

/// A broker that accepts one connection and refuses the subscriptions given by index.
async fn refusing_broker(refused: &'static [usize], subscriptions: usize) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local address").port();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("connection");
        let mut packet = [0; 1024];
        let read = stream.read(&mut packet).await.expect("CONNECT");
        assert!(read > 0 && packet[0] == 0x10);
        stream.write_all(&[0x20, 2, 0, 0]).await.expect("CONNACK");
        let read = stream.read(&mut packet).await.expect("SUBSCRIBE");
        assert!(read > 3 && packet[0] == 0x82 && packet[1] < 0x80);
        let mut suback = vec![
            0x90,
            u8::try_from(2 + subscriptions).expect("few subscriptions"),
            packet[2],
            packet[3],
        ];
        suback.extend((0..subscriptions).map(|i| if refused.contains(&i) { 0x80 } else { 1 }));
        stream.write_all(&suback).await.expect("SUBACK");
        // Keep the connection open until the client ends it.
        while stream.read(&mut packet).await.is_ok_and(|read| read > 0) {}
    });
    port
}

#[tokio::test]
async fn test_refused_subscriptions_are_named() {
    let influxdb = influxdb().await;
    let port = refusing_broker(&[2], 3).await;
    let bridge = Bridge::start(port, &influxdb, "", &["a/#", "secret/#", "c/#"]);
    bridge
        .wait_for_log("The broker refused 1 of 3 subscriptions: secret/#", 1)
        .await;

    let port = refusing_broker(&[0, 1], 2).await;
    let bridge = Bridge::start(port, &influxdb, "", &["a/#", "b/#"]);
    bridge
        .wait_for_log(
            "The broker refused all subscriptions, so no messages will arrive: a/#, b/#",
            1,
        )
        .await;
}
