//! A mock HTTP server for the integration tests.

// Each test file is a crate of its own and uses only a part of this module.
#![allow(dead_code)]

use sinqtt::config::{InfluxDBConfig, NumberType};
use std::io::Read;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone)]
pub struct Request {
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn is_v3(&self) -> bool {
        self.target.starts_with("/api/v3/write_lp?")
    }

    pub fn is_v2(&self) -> bool {
        self.target.starts_with("/api/v2/write?")
    }
}

/// Answers with a status and a body. The body of a redirect is its location.
type Responder = Arc<dyn Fn(&Request) -> (u16, String) + Send + Sync>;
type RequestLog = Arc<Mutex<Vec<Request>>>;

/// Minimal HTTP/1.1 server that records requests and answers via `respond`.
pub struct MockServer {
    pub port: u16,
    requests: RequestLog,
}

impl MockServer {
    pub async fn start(
        respond: impl Fn(&Request) -> (u16, String) + Send + Sync + 'static,
    ) -> Self {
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

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("request log").clone()
    }

    pub fn config(&self, enable_gzip: bool) -> InfluxDBConfig {
        config_for_port(self.port, enable_gzip)
    }
}

pub fn config_for_port(port: u16, enable_gzip: bool) -> InfluxDBConfig {
    InfluxDBConfig {
        host: "127.0.0.1".to_string(),
        port,
        token: "secret".to_string(),
        org: "org".to_string(),
        bucket: "default".to_string(),
        enable_gzip,
        numbers: NumberType::Auto,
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
