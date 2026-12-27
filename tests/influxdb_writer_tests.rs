//! `InfluxDB` writer and HTTP forwarder tests against a mock HTTP server.

mod common;

use common::{MockServer, Request, config_for_port};
use sinqtt::bridge::{
    BatchWriter, HttpForwarder, InfluxDBWriter, WriteApi, WriteBuffer, forward_queue,
};
use sinqtt::config::{HttpConfig, HttpFormat};
use sinqtt::error::SinqttError;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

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
        (408, "", "unavailable"),
        (
            400,
            r#"{"error":"parsing for line protocol failed"}"#,
            "rejected",
        ),
        // Answers of InfluxDB 3 that say nothing about the data.
        (
            422,
            r#"{"error":"Adding a new database would exceed limit of 5 databases"}"#,
            "other",
        ),
        (
            400,
            r#"{"error":"invalid character in database or rp name"}"#,
            "other",
        ),
        (413, "", "too large"),
        (401, "", "other"),
        (403, "", "other"),
        (404, "", "other"),
        (200, "<html>Sign in</html>", "other"),
        (202, "", "other"),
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

fn write_buffer() -> Arc<WriteBuffer> {
    Arc::new(WriteBuffer::new(10_000, 10_000_000))
}

/// The lines of all requests that `stored` accepts, sorted.
fn stored_lines(server: &MockServer, stored: impl Fn(&Request) -> bool) -> Vec<String> {
    let mut stored: Vec<String> = server
        .requests()
        .iter()
        .filter(|request| stored(request))
        .flat_map(|request| lines(&request.body.lines().collect::<Vec<_>>()))
        .collect();
    stored.sort();
    stored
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
    let buffer = write_buffer();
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
    let buffer = write_buffer();
    buffer.push("a", "m v=1".to_string());

    run_writer(&server, buffer, CancellationToken::new()).await;

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].body, "m v=1");
}

#[tokio::test]
async fn test_refused_points_are_given_up_at_shutdown() {
    let server = MockServer::start(|_| (401, String::new())).await;
    let buffer = write_buffer();
    buffer.push("a", "m v=1".to_string());
    let shutdown = CancellationToken::new();
    shutdown.cancel();

    // Another attempt a few seconds later would not help.
    run_writer(&server, buffer, shutdown).await;

    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn test_unavailable_server_is_tried_again_at_shutdown() {
    let attempts = AtomicUsize::new(0);
    let server = MockServer::start(move |_| {
        if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
            (503, "starting".to_string())
        } else {
            (204, String::new())
        }
    })
    .await;
    let buffer = write_buffer();
    buffer.push("a", "m v=1".to_string());
    let shutdown = CancellationToken::new();
    shutdown.cancel();

    run_writer(&server, buffer, shutdown).await;

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].body, "m v=1");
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
    let buffer = write_buffer();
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
    const REJECTED: &str = r#"{"error":"parsing for line protocol failed"}"#;
    let server = MockServer::start(|_| (400, REJECTED.to_string())).await;
    let buffer = write_buffer();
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
        let buffer = write_buffer();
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
async fn test_page_with_status_200_is_not_a_successful_write() {
    // A web application or the login page of a proxy that answers everything like this.
    let server = MockServer::start(|_| (200, "<html>Sign in</html>".to_string())).await;
    let writer = InfluxDBWriter::new(&server.config(false)).expect("writer");

    let result = writer.write_lines("db", &lines(&["m v=1"])).await;

    let Err(SinqttError::InfluxDb(message)) = result else {
        panic!("{result:?}");
    };
    assert!(message.contains("not InfluxDB"), "{message}");
}

#[tokio::test]
async fn test_404_after_a_success_does_not_switch_the_api() {
    // A reverse proxy answers 404 while InfluxDB 3 restarts.
    let restarting = Arc::new(AtomicUsize::new(0));
    let state = Arc::clone(&restarting);
    let server = MockServer::start(move |_| {
        if state.load(Ordering::SeqCst) == 1 {
            (404, "404 page not found".to_string())
        } else {
            (204, String::new())
        }
    })
    .await;
    let writer = InfluxDBWriter::new(&server.config(false)).expect("writer");
    let line = lines(&["m v=1"]);

    writer.write_lines("db", &line).await.expect("before");
    restarting.store(1, Ordering::SeqCst);
    assert!(matches!(
        writer.write_lines("db", &line).await,
        Err(SinqttError::InfluxDb(_))
    ));
    restarting.store(0, Ordering::SeqCst);
    writer.write_lines("db", &line).await.expect("after");

    assert_eq!(writer.api(), WriteApi::V3);
    assert!(server.requests().last().is_some_and(Request::is_v3));
}

#[tokio::test]
async fn test_host_with_port_and_path() {
    let server = MockServer::start(|_| (204, String::new())).await;
    let mut config = config_for_port(1, false);
    config.host = format!("http://127.0.0.1:{}/influx/", server.port);
    let writer = InfluxDBWriter::new(&config).expect("writer");

    writer
        .write_lines("db", &lines(&["m v=1"]))
        .await
        .expect("write");

    let target = &server.requests()[0].target;
    assert!(target.starts_with("/influx/api/v3/write_lp?"), "{target}");
}

#[tokio::test]
async fn test_v2_partial_write_counts_as_success() {
    // InfluxDB 2 stores the other points of the batch itself.
    const CONFLICT: &str = r#"{"code":"unprocessable entity","message":"failure writing points to database: partial write: field type conflict: input field \"v\" on measurement \"m\" is type float, already exists as type integer dropped=1"}"#;
    let server = MockServer::start(|request| {
        if request.is_v3() {
            (404, String::new())
        } else {
            (422, CONFLICT.to_string())
        }
    })
    .await;
    let buffer = write_buffer();
    for i in 1..=8 {
        buffer.push("a", format!("m v={i}"));
    }

    run_writer(&server, buffer, CancellationToken::new()).await;

    assert_eq!(server.requests().len(), 2, "one v3 probe and one v2 write");
}

#[tokio::test]
async fn test_v2_lines_that_cannot_be_parsed_are_left_out_at_once() {
    let server = MockServer::start(|request| {
        let bad: Vec<String> = request
            .body
            .lines()
            .filter(|line| line.contains("bad"))
            .map(|line| format!("unable to parse '{line}': invalid number"))
            .collect();
        if request.is_v3() {
            (404, String::new())
        } else if bad.is_empty() {
            (204, String::new())
        } else {
            let answer = serde_json::json!({"code": "invalid", "message": bad.join("\n")});
            (400, answer.to_string())
        }
    })
    .await;
    let buffer = write_buffer();
    for i in 0..1000 {
        let value = if i % 3 == 0 { "bad" } else { "1" };
        buffer.push("a", format!("m{i:04} v={value}"));
    }

    run_writer(&server, buffer, CancellationToken::new()).await;

    let v2: Vec<Request> = server
        .requests()
        .into_iter()
        .filter(Request::is_v2)
        .collect();
    assert_eq!(v2.len(), 2);
    assert_eq!(v2[1].body.lines().count(), 666);
    assert!(!v2[1].body.contains("bad"));
}

#[tokio::test]
async fn test_v2_search_for_wrong_lines_is_limited() {
    // A server that does not say which lines are wrong, and half of them are.
    let server = MockServer::start(|request| {
        if request.is_v3() {
            (404, String::new())
        } else if request.body.contains("bad") {
            (400, r#"{"code":"invalid","message":"no"}"#.to_string())
        } else {
            (204, String::new())
        }
    })
    .await;
    let buffer = write_buffer();
    for i in 0..2000 {
        let value = if i % 2 == 0 { "bad" } else { "1" };
        buffer.push("a", format!("m{i:04} v={value}"));
    }

    run_writer(&server, buffer, CancellationToken::new()).await;

    let requests = server.requests().len();
    assert!(requests < 450, "{requests} requests");
}

#[tokio::test]
async fn test_batch_that_is_too_slow_gets_smaller() {
    // A proxy gives up on large requests, as a slow connection does after an outage.
    let small = |request: &Request| request.body.lines().count() < 100;
    let server = MockServer::start(move |request| {
        if small(request) {
            (204, String::new())
        } else {
            (504, "timeout".to_string())
        }
    })
    .await;
    let buffer = write_buffer();
    let expected: Vec<String> = (0..300).map(|i| format!("m{i:04} v=1")).collect();
    for line in &expected {
        buffer.push("a", line.clone());
    }

    run_writer(&server, buffer, CancellationToken::new()).await;

    assert_eq!(stored_lines(&server, small), expected);
}

#[tokio::test]
async fn test_failing_bucket_does_not_hold_up_others() {
    let server = MockServer::start(|request| {
        if request.target.contains("db=broken") {
            (500, String::new())
        } else {
            (204, String::new())
        }
    })
    .await;
    let buffer = write_buffer();
    buffer.push("broken", "m v=0".to_string());
    let writer = InfluxDBWriter::new(&server.config(false)).expect("writer");
    let shutdown = CancellationToken::new();
    let writing = tokio::spawn(BatchWriter::new(writer, Arc::clone(&buffer)).run(shutdown.clone()));

    let mut expected = Vec::new();
    for i in 0..5 {
        expected.push(format!("m v={i}"));
        buffer.push("healthy", format!("m v={i}"));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let healthy = |request: &Request| request.target.contains("db=healthy");
    assert_eq!(stored_lines(&server, healthy), expected);
    assert_eq!(buffer.len(), 1, "the broken bucket keeps its point");

    // At shutdown, the broken bucket gets a few more attempts.
    shutdown.cancel();
    buffer.close();
    tokio::time::timeout(Duration::from_secs(20), writing)
        .await
        .expect("the writer stops")
        .expect("no panic");
    assert!(buffer.is_empty());
}

#[tokio::test]
async fn test_points_are_kept_until_the_problem_is_corrected() {
    // A wrong token, a missing bucket and a slow request say nothing about the data.
    for status in [401, 403, 404, 408, 200] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let server = MockServer::start(move |_| {
            // The first attempt can use both APIs.
            if counter.fetch_add(1, Ordering::SeqCst) < 2 {
                (status, "not now".to_string())
            } else {
                (204, String::new())
            }
        })
        .await;
        let buffer = write_buffer();
        buffer.push("a", "m v=1".to_string());
        buffer.push("a", "m v=2".to_string());

        run_writer(&server, buffer, CancellationToken::new()).await;

        // Together or one by one, depending on the status.
        let mut kept: Vec<String> = server.requests()[2..]
            .iter()
            .flat_map(|request| request.body.lines().map(ToString::to_string))
            .collect();
        kept.sort();
        assert_eq!(kept, ["m v=1", "m v=2"], "status {status}");
    }
}

#[tokio::test]
async fn test_line_that_always_fails_does_not_hold_up_its_bucket() {
    let server = MockServer::start(|request| {
        if request.body.contains("broken") {
            (500, String::new())
        } else {
            (204, String::new())
        }
    })
    .await;
    let buffer = write_buffer();
    buffer.push("a", "broken v=1".to_string());
    buffer.push("a", "m v=1".to_string());
    buffer.push("a", "m v=2".to_string());
    let writer = InfluxDBWriter::new(&server.config(false)).expect("writer");
    let writing =
        tokio::spawn(BatchWriter::new(writer, Arc::clone(&buffer)).run(CancellationToken::new()));

    let stored = |request: &Request| !request.body.contains("broken");
    for _ in 0..150 {
        if stored_lines(&server, stored).len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(stored_lines(&server, stored), ["m v=1", "m v=2"]);
    writing.abort();
}

#[tokio::test]
async fn test_unreachable_server_at_shutdown_is_given_up() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        listener.local_addr().expect("local address").port()
    };
    let buffer = write_buffer();
    for i in 0..10_000 {
        buffer.push("a", format!("m v={i}"));
    }
    buffer.close();
    let shutdown = CancellationToken::new();
    shutdown.cancel();
    let writer = InfluxDBWriter::new(&config_for_port(port, false)).expect("writer");

    let started = std::time::Instant::now();
    let writer = BatchWriter::new(writer, Arc::clone(&buffer));
    tokio::time::timeout(
        Duration::from_secs(20),
        writer.shutdown_retry(Duration::from_secs(2)).run(shutdown),
    )
    .await
    .expect("the writer stops");
    assert!(buffer.is_empty());
    assert!(started.elapsed() >= Duration::from_secs(1));
}

fn http_config(port: u16, format: HttpFormat) -> HttpConfig {
    HttpConfig {
        destination: format!("http://127.0.0.1:{port}/hook/SECRET?key=SECRET"),
        action: "post".to_string(),
        format,
        username: None,
        password: None,
    }
}

#[tokio::test]
async fn test_http_forwarder_sends_queue_in_order_and_continues_after_errors() {
    for (format, content_type, expected) in [
        (
            HttpFormat::Json,
            "application/json",
            [r#"{"v":"1"}"#, r#"{"v":"bad"}"#, r#"{"v":"3"}"#],
        ),
        (
            HttpFormat::Form,
            "application/x-www-form-urlencoded",
            ["v=1", "v=bad", "v=3"],
        ),
    ] {
        let server = MockServer::start(|request| {
            if request.body.contains("bad") {
                (500, String::new())
            } else {
                (200, String::new())
            }
        })
        .await;
        let forwarder = HttpForwarder::new(&http_config(server.port, format)).expect("forwarder");
        let (queue, receiver) = forward_queue(format, 10, 1000);
        for value in ["1", "bad", "3"] {
            queue.push(&[("v", value.to_string())]);
        }
        drop(queue);

        tokio::time::timeout(Duration::from_secs(20), forwarder.run(receiver))
            .await
            .expect("the forwarder stops when the queue is closed");

        let requests = server.requests();
        let bodies: Vec<&str> = requests.iter().map(|r| r.body.as_str()).collect();
        assert_eq!(bodies, expected);
        assert_eq!(requests[0].header("content-type"), Some(content_type));
        assert_eq!(requests[0].target, "/hook/SECRET?key=SECRET");
    }
}

/// Forward a value to a destination that answers the first request with a redirect.
/// Returns the result and the requests after the first.
async fn forward_with_redirect(
    action: &str,
    status: u16,
    location: &'static str,
) -> (Result<(), String>, Vec<Request>) {
    let server = MockServer::start(move |request| {
        if request.target == "/hook/SECRET?key=SECRET" {
            (status, location.to_string())
        } else {
            (200, String::new())
        }
    })
    .await;
    let mut config = http_config(server.port, HttpFormat::Json);
    config.action = action.to_string();
    let forwarder = HttpForwarder::new(&config).expect("forwarder");
    let result = forwarder
        .forward("{}".to_string())
        .await
        .map_err(|e| sinqtt::error::error_chain(&e));
    (result, server.requests().split_off(1))
}

#[tokio::test]
async fn test_redirect_that_loses_the_values_is_an_error() {
    // The destination has moved: permanently, or to the same path on another server.
    for (action, status, location) in [
        ("post", 301, "/other"),
        ("post", 302, "https://example.com/hook/SECRET?key=SECRET"),
        ("post", 303, "https://example.com/hook/SECRET/?key=SECRET"),
        ("put", 303, "https://example.com/hook/SECRET?key=SECRET"),
    ] {
        let (result, requests) = forward_with_redirect(action, status, location).await;
        let error = result.expect_err("the values were not sent");
        assert!(
            error.contains("The destination has moved to http"),
            "{error}"
        );
        assert!(!error.contains("SECRET"), "{error}");
        assert!(requests.is_empty());
    }
}

#[tokio::test]
async fn test_other_redirects_are_followed() {
    for (action, status, repeated) in [
        ("post", 307, true),
        ("post", 308, true),
        ("put", 301, true),
        ("get", 301, true),
        // Google Apps Script takes the values and shows its answer at another address.
        ("post", 302, false),
        ("post", 303, false),
    ] {
        let (result, requests) = forward_with_redirect(action, status, "/answer").await;
        assert_eq!(result, Ok(()), "{action} {status}");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].target, "/answer");
        let expected = if repeated { "{}" } else { "" };
        assert_eq!(requests[0].body, expected, "{action} {status}");
    }
}

#[tokio::test]
async fn test_http_forwarder_errors_do_not_show_the_secret_address() {
    let server = MockServer::start(|_| (500, "broken".to_string())).await;
    let closed_port = {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        listener.local_addr().expect("local address").port()
    };
    for port in [server.port, closed_port] {
        let config = http_config(port, HttpFormat::Json);
        let forwarder = HttpForwarder::new(&config).expect("forwarder");
        let error = forwarder
            .forward("{}".to_string())
            .await
            .expect_err("the request fails");
        let message = sinqtt::error::error_chain(&error);
        assert!(message.contains(&format!("127.0.0.1:{port}")), "{message}");
        assert!(!message.contains("SECRET"), "{message}");
    }
}
