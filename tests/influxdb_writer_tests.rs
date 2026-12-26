//! `InfluxDB` writer and HTTP forwarder tests against a mock HTTP server.

use sinqtt::bridge::{BatchWriter, HttpForwarder, InfluxDBWriter, WriteApi, WriteBuffer};
use sinqtt::config::{HttpConfig, InfluxDBConfig};
use sinqtt::error::SinqttError;
use std::collections::BTreeSet;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
struct Request {
    target: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn is_v3(&self) -> bool {
        self.target.starts_with("/api/v3/write_lp?")
    }

    fn is_v2(&self) -> bool {
        self.target.starts_with("/api/v2/write?")
    }
}

/// Answers with a status and a body. The body of a redirect is its location.
type Responder = Arc<dyn Fn(&Request) -> (u16, String) + Send + Sync>;
type RequestLog = Arc<Mutex<Vec<Request>>>;

/// Minimal HTTP/1.1 server that records requests and answers via `respond`.
struct MockServer {
    port: u16,
    requests: RequestLog,
}

impl MockServer {
    async fn start(respond: impl Fn(&Request) -> (u16, String) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("local address").port();
        let requests: RequestLog = Arc::default();
        let respond: Responder = Arc::new(respond);
        let log = Arc::clone(&requests);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let respond = Arc::clone(&respond);
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    // Errors only mean the client went away.
                    let _ = serve(stream, respond, log).await;
                });
            }
        });
        Self { port, requests }
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("request log").clone()
    }

    fn config(&self, enable_gzip: bool) -> InfluxDBConfig {
        config_for_port(self.port, enable_gzip)
    }
}

fn config_for_port(port: u16, enable_gzip: bool) -> InfluxDBConfig {
    InfluxDBConfig {
        host: "127.0.0.1".to_string(),
        port,
        token: "secret".to_string(),
        org: "org".to_string(),
        bucket: "default".to_string(),
        enable_gzip,
    }
}

async fn serve(stream: TcpStream, respond: Responder, log: RequestLog) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).await? == 0 {
            return Ok(());
        }
        let target = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string();

        let mut headers = Vec::new();
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim().to_ascii_lowercase();
                let value = value.trim().to_string();
                if key == "content-length" {
                    content_length = value.parse().unwrap_or_default();
                }
                headers.push((key, value));
            }
        }

        let mut raw = vec![0; content_length];
        reader.read_exact(&mut raw).await?;
        let gzip = headers
            .iter()
            .any(|(key, value)| key == "content-encoding" && value == "gzip");
        let body = if gzip {
            let mut text = String::new();
            flate2::read::GzDecoder::new(raw.as_slice()).read_to_string(&mut text)?;
            text
        } else {
            String::from_utf8_lossy(&raw).into_owned()
        };

        let request = Request {
            target,
            headers,
            body,
        };
        let (status, response_body) = respond(&request);
        log.lock().expect("request log").push(request);

        let location = if (300..400).contains(&status) {
            format!("location: {response_body}\r\n")
        } else {
            String::new()
        };
        let response = format!(
            "HTTP/1.1 {status} Mock\r\n{location}content-type: application/json\r\ncontent-length: {}\r\n\r\n{response_body}",
            response_body.len()
        );
        reader.get_mut().write_all(response.as_bytes()).await?;
    }
}

fn lines(items: &[&str]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

const PARTIAL_WRITE: &str = r#"{"error":"partial write of line protocol occurred","data":[{"error_message":"invalid column type","line_number":2,"original_line":"m v=2i"}]}"#;

#[tokio::test]
async fn test_v3_write_request() {
    let server = MockServer::start(|_| (204, String::new())).await;
    let writer = InfluxDBWriter::new(&server.config(false)).expect("writer");

    writer
        .write_lines("db1", &lines(&["m v=1", "m v=2"]))
        .await
        .expect("write");

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert!(request.is_v3(), "{}", request.target);
    assert!(request.target.contains("db=db1"));
    assert!(request.target.contains("precision=nanosecond"));
    assert_eq!(request.header("authorization"), Some("Token secret"));
    assert_eq!(request.body, "m v=1\nm v=2");
    assert_eq!(writer.api(), WriteApi::V3);
}

#[tokio::test]
async fn test_falls_back_to_v2_when_v3_missing() {
    let server = MockServer::start(|request| {
        if request.is_v3() {
            (404, "Not found".to_string())
        } else {
            (204, String::new())
        }
    })
    .await;
    let writer = InfluxDBWriter::new(&server.config(false)).expect("writer");

    writer
        .write_lines("bucket1", &lines(&["m v=1"]))
        .await
        .expect("first write");
    writer
        .write_lines("bucket1", &lines(&["m v=2"]))
        .await
        .expect("second write");

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "one v3 probe, then two v2 writes");
    assert!(requests[0].is_v3());
    assert!(requests[1].is_v2());
    assert!(requests[1].target.contains("org=org"));
    assert!(requests[1].target.contains("bucket=bucket1"));
    assert!(requests[1].target.contains("precision=ns"));
    assert_eq!(requests[1].body, "m v=1");
    assert!(requests[2].is_v2());
    assert_eq!(writer.api(), WriteApi::V2);
}

#[tokio::test]
async fn test_falls_back_to_v2_when_v3_answers_with_a_page() {
    // InfluxDB 2 with its web interface answers every unknown path like this.
    let server = MockServer::start(|request| {
        if request.is_v3() {
            (200, "<!doctype html><html></html>".to_string())
        } else {
            (204, String::new())
        }
    })
    .await;
    let writer = InfluxDBWriter::new(&server.config(false)).expect("writer");

    writer
        .write_lines("bucket1", &lines(&["m v=1"]))
        .await
        .expect("first write");
    writer
        .write_lines("bucket1", &lines(&["m v=2"]))
        .await
        .expect("second write");

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "one v3 probe, then two v2 writes");
    assert!(requests[0].is_v3());
    assert!(requests[1].is_v2());
    assert_eq!(requests[1].body, "m v=1");
    assert!(requests[2].is_v2());
    assert_eq!(writer.api(), WriteApi::V2);
}

#[tokio::test]
async fn test_v3_partial_write_counts_as_success() {
    let server = MockServer::start(|_| (400, PARTIAL_WRITE.to_string())).await;
    let writer = InfluxDBWriter::new(&server.config(false)).expect("writer");

    let result = writer
        .write_lines("db", &lines(&["m v=1", "m v=2i", "m v=3"]))
        .await;

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(writer.api(), WriteApi::V3);
}

#[tokio::test]
async fn test_error_classification() {
    for (status, body, expected) in [
        (503, "", "unavailable"),
        (500, "", "unavailable"),
        (429, "", "unavailable"),
        (400, r#"{"error":"bad line"}"#, "rejected"),
        (422, "", "rejected"),
        (413, "", "too large"),
        (401, "", "other"),
    ] {
        let server = MockServer::start(move |_| (status, body.to_string())).await;
        let writer = InfluxDBWriter::new(&server.config(false)).expect("writer");
        let kind = match writer.write_lines("db", &lines(&["m v=1"])).await {
            Err(SinqttError::InfluxDbUnavailable(_)) => "unavailable",
            Err(SinqttError::InfluxDbRejected(_)) => "rejected",
            Err(SinqttError::InfluxDbTooLarge(_)) => "too large",
            Err(_) => "other",
            Ok(()) => "ok",
        };
        assert_eq!(kind, expected, "status {status}");
    }
}

#[tokio::test]
async fn test_connection_refused_is_retryable() {
    // Reserve a port, then free it so nothing listens there.
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        listener.local_addr().expect("local address").port()
    };
    let writer = InfluxDBWriter::new(&config_for_port(port, false)).expect("writer");

    let result = writer.write_lines("db", &lines(&["m v=1"])).await;

    assert!(
        matches!(result, Err(SinqttError::InfluxDbUnavailable(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn test_gzip_body() {
    let server = MockServer::start(|_| (204, String::new())).await;
    let writer = InfluxDBWriter::new(&server.config(true)).expect("writer");

    writer
        .write_lines("db", &lines(&["m v=1", "m v=2"]))
        .await
        .expect("write");

    let requests = server.requests();
    assert_eq!(requests[0].header("content-encoding"), Some("gzip"));
    assert_eq!(requests[0].body, "m v=1\nm v=2");
}

async fn run_writer(server: &MockServer, buffer: Arc<WriteBuffer>, shutdown: CancellationToken) {
    let writer = InfluxDBWriter::new(&server.config(false)).expect("writer");
    buffer.close();
    tokio::time::timeout(
        Duration::from_secs(20),
        BatchWriter::new(writer, buffer).run(shutdown),
    )
    .await
    .expect("writer finishes");
}

#[tokio::test]
async fn test_batch_writer_one_request_per_bucket() {
    let server = MockServer::start(|_| (204, String::new())).await;
    let buffer = Arc::new(WriteBuffer::new(100));
    for i in 1..=3 {
        buffer.push("a", format!("m v={i}"));
    }
    buffer.push("b", "n v=1".to_string());
    buffer.push("b", "n v=2".to_string());

    run_writer(&server, Arc::clone(&buffer), CancellationToken::new()).await;

    let mut requests = server.requests();
    requests.sort_by(|x, y| x.target.cmp(&y.target));
    assert_eq!(requests.len(), 2);
    assert!(requests[0].target.contains("db=a"));
    assert_eq!(requests[0].body, "m v=1\nm v=2\nm v=3");
    assert!(requests[1].target.contains("db=b"));
    assert_eq!(requests[1].body, "n v=1\nn v=2");
    assert!(buffer.is_empty());
}

#[tokio::test]
async fn test_batch_writer_retries_when_unavailable() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    let server = MockServer::start(move |_| {
        if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            (503, "starting".to_string())
        } else {
            (204, String::new())
        }
    })
    .await;
    let buffer = Arc::new(WriteBuffer::new(100));
    buffer.push("a", "m v=1".to_string());

    run_writer(&server, buffer, CancellationToken::new()).await;

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].body, "m v=1");
}

#[tokio::test]
async fn test_batch_writer_does_not_retry_after_shutdown() {
    let server = MockServer::start(|_| (503, String::new())).await;
    let buffer = Arc::new(WriteBuffer::new(100));
    buffer.push("a", "m v=1".to_string());
    let shutdown = CancellationToken::new();
    shutdown.cancel();

    run_writer(&server, buffer, shutdown).await;

    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn test_batch_writer_v2_isolates_rejected_lines() {
    let server = MockServer::start(|request| {
        if request.is_v3() {
            (404, String::new())
        } else if request.body.contains("bad") {
            (
                400,
                r#"{"code":"invalid","message":"unable to parse"}"#.to_string(),
            )
        } else {
            (204, String::new())
        }
    })
    .await;
    let buffer = Arc::new(WriteBuffer::new(100));
    for line in ["m v=1", "m v=2", "bad", "m v=3", "m v=4", "m v=5"] {
        buffer.push("a", line.to_string());
    }

    run_writer(&server, buffer, CancellationToken::new()).await;

    let written: BTreeSet<String> = server
        .requests()
        .iter()
        .filter(|request| request.is_v2() && !request.body.contains("bad"))
        .flat_map(|request| {
            request
                .body
                .lines()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    let expected: BTreeSet<String> = ["m v=1", "m v=2", "m v=3", "m v=4", "m v=5"]
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(written, expected);
}

#[tokio::test]
async fn test_batch_writer_v3_rejected_batch_not_split() {
    let server = MockServer::start(|_| (400, r#"{"error":"bad request"}"#.to_string())).await;
    let buffer = Arc::new(WriteBuffer::new(100));
    for i in 1..=4 {
        buffer.push("a", format!("m v={i}"));
    }

    run_writer(&server, buffer, CancellationToken::new()).await;

    // InfluxDB 3 reports rejected lines itself, so the batch is not split.
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn test_redirect_to_a_page_is_not_a_successful_write() {
    // A proxy that sends clients to a login page. Following the redirect would
    // turn the write into a GET, whose 200 would pass for a stored write.
    for status in [301, 302, 303] {
        let server = MockServer::start(move |request| {
            if request.target == "/login" {
                (200, "<html></html>".to_string())
            } else {
                (status, "/login".to_string())
            }
        })
        .await;
        let writer = InfluxDBWriter::new(&server.config(false)).expect("writer");

        let result = writer.write_lines("db", &lines(&["m v=1"])).await;

        let Err(SinqttError::InfluxDb(message)) = result else {
            panic!("status {status}: {result:?}");
        };
        assert!(message.contains("redirects to /login"), "{message}");
        assert_eq!(server.requests().len(), 1, "status {status}");
        assert_eq!(writer.api(), WriteApi::V3);
    }
}

#[tokio::test]
async fn test_redirect_that_repeats_the_write_is_followed() {
    for status in [307, 308] {
        let server = MockServer::start(move |request| {
            if request.target == "/moved" {
                (204, String::new())
            } else {
                (status, "/moved".to_string())
            }
        })
        .await;
        let writer = InfluxDBWriter::new(&server.config(false)).expect("writer");

        writer
            .write_lines("db", &lines(&["m v=1"]))
            .await
            .expect("write");

        let requests = server.requests();
        assert_eq!(requests.len(), 2, "status {status}");
        assert_eq!(requests[1].body, "m v=1");
    }
}

#[tokio::test]
async fn test_batch_writer_splits_too_large_batches() {
    // InfluxDB 3 limits a request to 10 MB by default, and nginx to 1 MB.
    for v3 in [true, false] {
        let server = MockServer::start(move |request| {
            if request.is_v3() && !v3 {
                (404, String::new())
            } else if request.body.len() > 20 {
                (413, "too large".to_string())
            } else {
                (204, String::new())
            }
        })
        .await;
        let buffer = Arc::new(WriteBuffer::new(100));
        for i in 1..=9 {
            buffer.push("a", format!("m v={i}"));
        }
        buffer.push("a", "m v=\"longer than the server accepts\"".to_string());

        run_writer(&server, buffer, CancellationToken::new()).await;

        // Everything that fits is written once, in order; the long line is dropped.
        let written: Vec<String> = server
            .requests()
            .iter()
            .filter(|request| request.is_v3() == v3 && request.body.len() <= 20)
            .flat_map(|request| lines(&request.body.lines().collect::<Vec<_>>()))
            .collect();
        let expected: Vec<String> = (1..=9).map(|i| format!("m v={i}")).collect();
        assert_eq!(written, expected, "v3: {v3}");
    }
}

#[tokio::test]
async fn test_unusable_token_is_an_error_at_start() {
    // Sending it can never succeed, so it must not look like an outage.
    let mut config = config_for_port(8181, false);
    config.token = "secret\n".to_string();
    assert!(matches!(
        InfluxDBWriter::new(&config),
        Err(SinqttError::Config(_))
    ));
}

#[tokio::test]
async fn test_http_forwarder_sends_queue_in_order_and_continues_after_errors() {
    let server = MockServer::start(|request| {
        if request.body.contains("bad") {
            (500, String::new())
        } else {
            (200, String::new())
        }
    })
    .await;
    let forwarder = HttpForwarder::new(&HttpConfig {
        destination: format!("http://127.0.0.1:{}/hook", server.port),
        action: "post".to_string(),
        username: None,
        password: None,
    })
    .expect("forwarder");
    let (sender, receiver) = tokio::sync::mpsc::channel(10);
    for value in ["1", "bad", "3"] {
        sender
            .send(serde_json::json!({ "v": value }))
            .await
            .expect("queue");
    }
    drop(sender);

    tokio::time::timeout(Duration::from_secs(20), forwarder.run(receiver))
        .await
        .expect("the forwarder stops when the queue is closed");

    let bodies: Vec<String> = server.requests().into_iter().map(|r| r.body).collect();
    assert_eq!(bodies, [r#"{"v":"1"}"#, r#"{"v":"bad"}"#, r#"{"v":"3"}"#]);
}
