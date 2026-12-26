//! HTTP forwarding for webhook support.

use super::influxdb::http_client;
use crate::config::HttpConfig;
use crate::error::{SinqttError, error_chain};
use reqwest::Client;
use reqwest::redirect::Policy;
use serde_json::Value;
use std::collections::HashMap;
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// HTTP forwarder for sending data to webhooks.
pub struct HttpForwarder {
    client: Client,
    destination: String,
    action: HttpAction,
    username: Option<String>,
    password: Option<String>,
}

/// Supported HTTP actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HttpAction {
    #[default]
    Post,
    Put,
    Patch,
}

impl std::str::FromStr for HttpAction {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "post" => Ok(Self::Post),
            "put" => Ok(Self::Put),
            "patch" => Ok(Self::Patch),
            _ => Err(()),
        }
    }
}

impl HttpAction {
    /// Get the action name as a string.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
        }
    }
}

impl HttpForwarder {
    /// Create a new HTTP forwarder from configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the action is not `post`, `put` or `patch`
    /// (case-insensitive), or the HTTP client cannot be created.
    pub fn new(config: &HttpConfig) -> Result<Self, SinqttError> {
        let action = config.action.parse().map_err(|()| {
            SinqttError::HttpForward(format!(
                "unsupported HTTP action '{}' (expected post, put or patch)",
                config.action
            ))
        })?;

        Ok(Self {
            client: http_client(Policy::default())?,
            destination: config.destination.clone(),
            action,
            username: config.username.clone(),
            password: config.password.clone(),
        })
    }

    /// Get the destination URL.
    #[must_use]
    pub fn destination(&self) -> &str {
        &self.destination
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

    /// Forward JSON data to the configured destination.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the server returns an error status.
    pub async fn forward_json(&self, data: &Value) -> Result<(), SinqttError> {
        debug!(
            "Forwarding JSON to {} via {}",
            self.destination,
            self.action.as_str()
        );

        let request = self.build_request();
        let response = request.json(data).send().await?;

        self.handle_response(response).await
    }

    /// Forward queued data in order until the queue is closed and empty.
    /// Failures are logged and not retried.
    ///
    /// Runs in its own task, so that a slow destination holds up neither
    /// message processing nor `InfluxDB` writes.
    pub async fn run(self, mut queue: mpsc::Receiver<Value>) {
        while let Some(data) = queue.recv().await {
            if let Err(e) = self.forward_json(&data).await {
                warn!("HTTP forward failed: {}", error_chain(&e));
            }
        }
    }

    /// Build the base request with method and auth.
    fn build_request(&self) -> reqwest::RequestBuilder {
        let mut request = match self.action {
            HttpAction::Post => self.client.post(&self.destination),
            HttpAction::Put => self.client.put(&self.destination),
            HttpAction::Patch => self.client.patch(&self.destination),
        };

        // Add basic auth if configured (the password is optional)
        if let Some(username) = &self.username {
            request = request.basic_auth(username, self.password.as_ref());
        }

        request
    }

    /// Handle the HTTP response.
    async fn handle_response(&self, response: reqwest::Response) -> Result<(), SinqttError> {
        let status = response.status();

        if status.is_success() {
            debug!("HTTP forward successful: {}", status);
            Ok(())
        } else {
            let body = response.text().await.unwrap_or_default();
            Err(SinqttError::HttpForward(format!(
                "HTTP {} to {} failed: {} - {}",
                self.action.as_str(),
                self.destination,
                status,
                body.trim()
            )))
        }
    }
}

/// Builder for extracting and formatting HTTP content from messages.
#[derive(Debug, Clone)]
pub struct HttpContentBuilder {
    content: HashMap<String, String>,
}

impl HttpContentBuilder {
    /// Create a new HTTP content builder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            content: HashMap::new(),
        }
    }

    /// Add a field to the content.
    pub fn add(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.content.insert(key.into(), value.into());
        self
    }

    /// Add a field from a JSON value.
    pub fn add_from_json(&mut self, key: impl Into<String>, value: &Value) -> &mut Self {
        let string_value = match value {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Null => String::new(),
            _ => value.to_string(),
        };
        self.content.insert(key.into(), string_value);
        self
    }

    /// Check if the content is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    /// Build the content as a `HashMap`.
    #[must_use]
    pub fn build(self) -> HashMap<String, String> {
        self.content
    }

    /// Build the content as a JSON Value.
    #[must_use]
    pub fn build_json(self) -> Value {
        let map: serde_json::Map<String, Value> = self
            .content
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        Value::Object(map)
    }
}

impl Default for HttpContentBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_config(action: &str) -> HttpConfig {
        HttpConfig {
            destination: "http://example.com/webhook".to_string(),
            action: action.to_string(),
            username: None,
            password: None,
        }
    }

    fn make_config_with_auth(action: &str, username: &str, password: &str) -> HttpConfig {
        HttpConfig {
            destination: "http://example.com/webhook".to_string(),
            action: action.to_string(),
            username: Some(username.to_string()),
            password: Some(password.to_string()),
        }
    }

    #[test]
    fn test_http_forwarder_creation_post() {
        let config = make_config("post");
        let forwarder = HttpForwarder::new(&config).expect("valid forwarder config");

        assert_eq!(forwarder.destination(), "http://example.com/webhook");
        assert_eq!(forwarder.action(), HttpAction::Post);
        assert!(!forwarder.has_auth());
    }

    #[test]
    fn test_http_forwarder_creation_put() {
        let config = make_config("put");
        let forwarder = HttpForwarder::new(&config).expect("valid forwarder config");

        assert_eq!(forwarder.action(), HttpAction::Put);
    }

    #[test]
    fn test_http_forwarder_creation_patch() {
        let config = make_config("patch");
        let forwarder = HttpForwarder::new(&config).expect("valid forwarder config");

        assert_eq!(forwarder.action(), HttpAction::Patch);
    }

    #[test]
    fn test_http_forwarder_case_insensitive() {
        let config = make_config("POST");
        let forwarder = HttpForwarder::new(&config).expect("valid forwarder config");
        assert_eq!(forwarder.action(), HttpAction::Post);

        let config = make_config("Put");
        let forwarder = HttpForwarder::new(&config).expect("valid forwarder config");
        assert_eq!(forwarder.action(), HttpAction::Put);

        let config = make_config("PATCH");
        let forwarder = HttpForwarder::new(&config).expect("valid forwarder config");
        assert_eq!(forwarder.action(), HttpAction::Patch);
    }

    #[test]
    fn test_http_forwarder_unknown_action_is_error() {
        let config = make_config("unknown");
        assert!(HttpForwarder::new(&config).is_err());
    }

    #[test]
    fn test_http_forwarder_with_auth() {
        let config = make_config_with_auth("post", "user", "secret");
        let forwarder = HttpForwarder::new(&config).expect("valid forwarder config");

        assert!(forwarder.has_auth());
    }

    #[test]
    fn test_http_action_as_str() {
        assert_eq!(HttpAction::Post.as_str(), "POST");
        assert_eq!(HttpAction::Put.as_str(), "PUT");
        assert_eq!(HttpAction::Patch.as_str(), "PATCH");
    }

    #[test]
    fn test_http_action_from_str() {
        assert_eq!("post".parse(), Ok(HttpAction::Post));
        assert_eq!("put".parse(), Ok(HttpAction::Put));
        assert_eq!("patch".parse(), Ok(HttpAction::Patch));
        assert!("get".parse::<HttpAction>().is_err());
        assert!("delete".parse::<HttpAction>().is_err());
    }

    #[test]
    fn test_http_content_builder_basic() {
        let mut builder = HttpContentBuilder::new();
        builder.add("key1", "value1");
        builder.add("key2", "value2");

        let content = builder.build();

        assert_eq!(content.get("key1"), Some(&"value1".to_string()));
        assert_eq!(content.get("key2"), Some(&"value2".to_string()));
    }

    #[test]
    fn test_http_content_builder_from_json() {
        let mut builder = HttpContentBuilder::new();
        builder.add_from_json("string", &serde_json::json!("hello"));
        builder.add_from_json("number", &serde_json::json!(42));
        builder.add_from_json("float", &serde_json::json!(3.15));
        builder.add_from_json("bool", &serde_json::json!(true));
        builder.add_from_json("null", &serde_json::json!(null));

        let content = builder.build();

        assert_eq!(content.get("string"), Some(&"hello".to_string()));
        assert_eq!(content.get("number"), Some(&"42".to_string()));
        assert_eq!(content.get("float"), Some(&"3.15".to_string()));
        assert_eq!(content.get("bool"), Some(&"true".to_string()));
        assert_eq!(content.get("null"), Some(&"".to_string()));
    }

    #[test]
    fn test_http_content_builder_is_empty() {
        let builder = HttpContentBuilder::new();
        assert!(builder.is_empty());

        let mut builder = HttpContentBuilder::new();
        builder.add("key", "value");
        assert!(!builder.is_empty());
    }

    #[test]
    fn test_http_content_builder_build_json() {
        let mut builder = HttpContentBuilder::new();
        builder.add("key1", "value1");
        builder.add("key2", "value2");

        let json = builder.build_json();

        assert!(json.is_object());
        assert_eq!(json["key1"], serde_json::json!("value1"));
        assert_eq!(json["key2"], serde_json::json!("value2"));
    }

    #[test]
    fn test_http_content_builder_chaining() {
        let mut builder = HttpContentBuilder::new();
        builder.add("a", "1").add("b", "2").add("c", "3");

        let content = builder.build();
        assert_eq!(content.len(), 3);
    }
}
