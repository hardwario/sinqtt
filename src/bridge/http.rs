//! HTTP forwarding for webhook support.

use super::influxdb::{http_client, shorten};
use crate::config::{HttpConfig, HttpFormat};
use crate::error::{SinqttError, error_chain};
use form_urlencoded::Serializer;
use reqwest::header::{CONTENT_TYPE, HeaderValue, LOCATION};
use reqwest::redirect::Policy;
use reqwest::{Client, Method, StatusCode, Url};
use serde_json::Value;
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tracing::{debug, info, warn};

/// HTTP forwarder for sending data to webhooks.
pub struct HttpForwarder {
    client: Client,
    destination: Url,
    action: HttpAction,
    format: HttpFormat,
    username: Option<String>,
    password: Option<String>,
}

/// Follow redirects, unless the values would be lost.
///
/// After HTTP 301, 302 and 303, the next request is a GET without a body. That is right if
/// the destination has taken the values and only shows its answer elsewhere, as Google Apps
/// Script does. It is wrong if the destination has moved, usually from HTTP to HTTPS.
fn redirect_policy(action: HttpAction) -> Policy {
    const MAX_REDIRECTS: usize = 10;
    let logged = AtomicBool::new(false);
    Policy::custom(move |attempt| {
        let previous = attempt.previous();
        if previous.len() > MAX_REDIRECTS {
            return attempt.stop();
        }
        let status = attempt.status();
        let to = attempt.url();
        if action.loses_body(status)
            // Later redirects are those of the answer.
            && let [destination] = previous
        {
            let path = |url: &Url| url.path().trim_end_matches('/').to_string();
            let moved = status == StatusCode::MOVED_PERMANENTLY
                || (path(destination) == path(to) && destination.query() == to.query());
            if moved {
                return attempt.stop();
            }
            if !logged.swap(true, Ordering::Relaxed) {
                info!(
                    "The HTTP destination answers with {status} and refers to {}. This is fine if it has taken the values, but not if it is a login page",
                    to.origin().ascii_serialization()
                );
            }
        }
        attempt.follow()
    })
}

/// Supported HTTP actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HttpAction {
    #[default]
    Post,
    Put,
    Patch,
    Get,
    Delete,
    Head,
}

impl HttpAction {
    /// All supported actions.
    pub const ALL: &'static [Self] = &[
        Self::Post,
        Self::Put,
        Self::Patch,
        Self::Get,
        Self::Delete,
        Self::Head,
    ];

    /// Get the action name as a string.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Get => "GET",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
        }
    }

    const fn method(self) -> Method {
        match self {
            Self::Post => Method::POST,
            Self::Put => Method::PUT,
            Self::Patch => Method::PATCH,
            Self::Get => Method::GET,
            Self::Delete => Method::DELETE,
            Self::Head => Method::HEAD,
        }
    }

    /// Whether the request after a redirect with this status has no body.
    fn loses_body(self, status: StatusCode) -> bool {
        match status {
            StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => self == Self::Post,
            StatusCode::SEE_OTHER => true,
            _ => false,
        }
    }
}

impl std::str::FromStr for HttpAction {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .find(|action| action.as_str().eq_ignore_ascii_case(s))
            .copied()
            .ok_or(())
    }
}

impl HttpForwarder {
    /// Create a new HTTP forwarder from configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the destination or the action (case-insensitive) is not valid,
    /// or the HTTP client cannot be created.
    pub fn new(config: &HttpConfig) -> Result<Self, SinqttError> {
        let action = config.action.parse().map_err(|()| {
            SinqttError::HttpForward(format!("unsupported HTTP action '{}'", config.action))
        })?;

        Ok(Self {
            client: http_client(redirect_policy(action))?,
            destination: config.destination_url()?,
            action,
            format: config.format,
            username: config.username.clone(),
            password: config.password.clone(),
        })
    }

    /// The destination without its path, query and credentials, for the log. The address of
    /// a webhook is often the only secret that protects it.
    #[must_use]
    pub fn destination(&self) -> String {
        self.destination.origin().ascii_serialization()
    }

    /// Get the HTTP action.
    #[must_use]
    pub const fn action(&self) -> HttpAction {
        self.action
    }

    /// Check if authentication is configured.
    #[must_use]
    pub const fn has_auth(&self) -> bool {
        self.username.is_some()
    }

    /// Send a request body to the configured destination.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the server returns an error status.
    pub async fn forward(&self, body: String) -> Result<(), SinqttError> {
        let target = format!("HTTP {} to {}", self.action.as_str(), self.destination());

        let mut request = self
            .client
            .request(self.action.method(), self.destination.clone())
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static(self.format.content_type()),
            )
            .body(body);
        // Add basic auth if configured (the password is optional)
        if let Some(username) = &self.username {
            request = request.basic_auth(username, self.password.as_ref());
        }

        let response = request.send().await.map_err(|e| {
            SinqttError::HttpForward(format!(
                "{target} failed: {}",
                error_chain(&e.without_url())
            ))
        })?;
        let status = response.status();
        if status.is_success() {
            debug!("{target} successful: {status}");
            return Ok(());
        }
        if status.is_redirection() {
            // Only the origin, as for the destination.
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|location| location.to_str().ok())
                .and_then(|location| response.url().join(location).ok())
                .map_or_else(
                    || "nowhere".to_string(),
                    |url| url.origin().ascii_serialization(),
                );
            return Err(SinqttError::HttpForward(format!(
                "{target} failed: {status}. The destination has moved to {location}: correct http.destination"
            )));
        }
        let answer = response.text().await.unwrap_or_default();
        Err(SinqttError::HttpForward(format!(
            "{target} failed: {status} - {}",
            shorten(&answer)
        )))
    }

    /// Forward queued data in order until the queue is closed and empty.
    /// Failures are logged and not retried.
    ///
    /// Runs in its own task, so that a slow destination holds up neither
    /// message processing nor `InfluxDB` writes.
    pub async fn run(self, mut queue: mpsc::Receiver<PendingForward>) {
        while let Some(PendingForward { body, _memory }) = queue.recv().await {
            if let Err(e) = self.forward(body).await {
                warn!("{e}");
            }
        }
    }
}

/// A request body waiting to be sent.
#[derive(Debug)]
pub struct PendingForward {
    body: String,
    /// The part of the queue's memory limit that the body takes, free again when dropped.
    _memory: OwnedSemaphorePermit,
}

/// Create the queue between message processing and [`HttpForwarder::run`]. It holds at most
/// `max_requests` requests with at most `max_bytes` bytes in total.
#[must_use]
pub fn forward_queue(
    format: HttpFormat,
    max_requests: usize,
    max_bytes: usize,
) -> (ForwardQueue, mpsc::Receiver<PendingForward>) {
    let (sender, receiver) = mpsc::channel(max_requests);
    let queue = ForwardQueue {
        sender,
        memory: Arc::new(Semaphore::new(max_bytes)),
        format,
        dropped: Cell::new(0),
    };
    (queue, receiver)
}

/// Sends values to the HTTP forwarder's task without waiting for it.
pub struct ForwardQueue {
    sender: mpsc::Sender<PendingForward>,
    memory: Arc<Semaphore>,
    format: HttpFormat,
    /// Requests dropped since the queue became full.
    dropped: Cell<u64>,
}

impl ForwardQueue {
    /// Queue the values as one request, or drop it if the queue is full.
    pub fn push(&self, content: &[(&str, String)]) {
        let body = self.format.encode(content);
        let queued = u32::try_from(body.len())
            .ok()
            .and_then(|size| Arc::clone(&self.memory).try_acquire_many_owned(size).ok())
            .is_some_and(|_memory| {
                self.sender
                    .try_send(PendingForward { body, _memory })
                    .is_ok()
            });

        let dropped = self.dropped.get();
        if queued {
            if dropped > 0 {
                warn!("HTTP forwarding continues; {dropped} forwards were dropped");
                self.dropped.set(0);
            }
        } else {
            // Logged once, not for every message while the destination is slow.
            if dropped == 0 {
                let waiting = self.sender.max_capacity() - self.sender.capacity();
                warn!(
                    "HTTP destination is too slow, {waiting} forwards are waiting: dropping new ones"
                );
            }
            self.dropped.set(dropped + 1);
        }
    }
}

impl HttpFormat {
    const fn content_type(self) -> &'static str {
        match self {
            Self::Json => "application/json",
            Self::Form => "application/x-www-form-urlencoded",
        }
    }

    fn encode(self, content: &[(&str, String)]) -> String {
        match self {
            Self::Json => {
                let object: serde_json::Map<String, Value> = content
                    .iter()
                    .map(|(key, value)| ((*key).to_string(), Value::from(value.as_str())))
                    .collect();
                Value::Object(object).to_string()
            }
            Self::Form => Serializer::new(String::new())
                .extend_pairs(content)
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_config(action: &str) -> HttpConfig {
        HttpConfig {
            destination: "https://user:pass@hooks.example.com:8443/services/SECRET?key=SECRET"
                .to_string(),
            action: action.to_string(),
            format: HttpFormat::Json,
            username: None,
            password: None,
        }
    }

    #[test]
    fn test_action_names() {
        for action in HttpAction::ALL {
            assert_eq!(action.as_str().parse(), Ok(*action));
            assert_eq!(action.as_str().to_lowercase().parse(), Ok(*action));
            assert_eq!(action.method().as_str(), action.as_str());
        }
        assert!("unknown".parse::<HttpAction>().is_err());
        assert!(HttpForwarder::new(&make_config("unknown")).is_err());
    }

    #[test]
    fn test_forwarder_hides_the_secret_part_of_the_destination() {
        let forwarder = HttpForwarder::new(&make_config("Put")).expect("forwarder");
        assert_eq!(forwarder.destination(), "https://hooks.example.com:8443");
        assert_eq!(forwarder.action(), HttpAction::Put);
        assert!(!forwarder.has_auth());
    }

    #[test]
    fn test_encode() {
        let content = [("a b", "1&2".to_string()), ("t", "21.5".to_string())];
        assert_eq!(
            HttpFormat::Json.encode(&content),
            r#"{"a b":"1&2","t":"21.5"}"#
        );
        assert_eq!(HttpFormat::Form.encode(&content), "a+b=1%262&t=21.5");
    }

    #[test]
    fn test_queue_drops_new_requests_when_full() {
        let (queue, mut receiver) = forward_queue(HttpFormat::Form, 2, 1000);
        let push = |value: &str| queue.push(&[("v", value.to_string())]);
        for value in ["1", "2", "3", "4"] {
            push(value);
        }
        assert_eq!(queue.dropped.get(), 2);
        assert_eq!(receiver.try_recv().expect("first").body, "v=1");

        // Once there is room, forwarding continues.
        push("5");
        assert_eq!(queue.dropped.get(), 0);
        assert_eq!(receiver.try_recv().expect("second").body, "v=2");
        assert_eq!(receiver.try_recv().expect("third").body, "v=5");
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn test_queue_limits_memory() {
        let (queue, mut receiver) = forward_queue(HttpFormat::Form, 100, 250);
        let large = [("v", "x".repeat(98))];
        for _ in 0..3 {
            queue.push(&large);
        }
        assert_eq!(queue.dropped.get(), 1);
        drop(receiver.try_recv().expect("first"));
        queue.push(&large);
        assert_eq!(queue.dropped.get(), 0);
    }
}
