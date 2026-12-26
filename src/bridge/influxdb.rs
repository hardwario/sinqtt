//! `InfluxDB` writer using line protocol over HTTP.

use crate::config::InfluxDBConfig;
use crate::error::{SinqttError, error_chain};
use reqwest::header::{HeaderValue, LOCATION};
use reqwest::redirect::{Action, Attempt, Policy};
use reqwest::{Client, StatusCode, Url};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
use tracing::{debug, info, warn};

/// Timeout for establishing a connection to `InfluxDB` or an HTTP endpoint.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout for a whole request, including the response.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Build an HTTP client for the `InfluxDB` writer or the HTTP forwarder.
pub(crate) fn http_client(redirects: Policy) -> Result<Client, SinqttError> {
    Ok(Client::builder()
        .user_agent(concat!(
            env!("CARGO_PKG_NAME"),
            "/",
            env!("CARGO_PKG_VERSION")
        ))
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(redirects)
        .build()?)
}

/// Follow only redirects that repeat the write (HTTP 307 and 308).
///
/// The others turn the POST into a GET without a body. The page that answers it,
/// such as a login page, would then pass for a successful write.
fn follow_write_redirect(attempt: Attempt) -> Action {
    const MAX_REDIRECTS: usize = 5;
    let repeats_request = matches!(
        attempt.status(),
        StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
    );
    if repeats_request && attempt.previous().len() <= MAX_REDIRECTS {
        attempt.follow()
    } else {
        attempt.stop()
    }
}

/// `InfluxDB` write API in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteApi {
    /// `/api/v3/write_lp` (`InfluxDB` 3 Core/Enterprise). Accepts partial
    /// writes: valid lines are stored even if other lines in the batch fail.
    V3,
    /// `/api/v2/write` (`InfluxDB` 2.x, `InfluxDB` Cloud, and `InfluxDB` 3 compatibility).
    V2,
}

const API_V3: u8 = 0;
const API_V2: u8 = 1;

/// `InfluxDB` writer for sending data points.
///
/// The writer first uses the `InfluxDB` 3 write API and switches to the v2
/// API for good if the server does not provide it (HTTP 404 or 405, or the
/// HTTP 200 that `InfluxDB` 2 sends with the page of its web interface).
pub struct InfluxDBWriter {
    client: Client,
    v3_url: Url,
    v2_url: Url,
    authorization: HeaderValue,
    default_bucket: String,
    org: String,
    enable_gzip: bool,
    api: AtomicU8,
}

impl InfluxDBWriter {
    /// Create a new `InfluxDB` writer from configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the host does not form a valid URL, the token cannot
    /// be sent in an HTTP header, or the HTTP client cannot be created.
    pub fn new(config: &InfluxDBConfig) -> Result<Self, SinqttError> {
        let base_url = config.base_url()?;
        let endpoint = |path: &str| {
            base_url
                .join(path)
                .map_err(|e| SinqttError::InfluxDb(format!("invalid URL '{base_url}{path}': {e}")))
        };

        Ok(Self {
            client: http_client(Policy::custom(follow_write_redirect))?,
            v3_url: endpoint("/api/v3/write_lp")?,
            v2_url: endpoint("/api/v2/write")?,
            authorization: config.authorization()?,
            org: config.org.clone(),
            default_bucket: config.bucket.clone(),
            enable_gzip: config.enable_gzip,
            api: AtomicU8::new(API_V3),
        })
    }

    /// The write API currently in use.
    #[must_use]
    pub fn api(&self) -> WriteApi {
        if self.api.load(Ordering::Relaxed) == API_V2 {
            WriteApi::V2
        } else {
            WriteApi::V3
        }
    }

    /// Write a point to `InfluxDB`.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or `InfluxDB` returns an error status.
    pub async fn write_point(
        &self,
        point: &Point,
        bucket: Option<&str>,
    ) -> Result<(), SinqttError> {
        let line = point.to_line_protocol();
        debug!("Writing to InfluxDB: {}", line);
        self.write_lines(bucket.unwrap_or(&self.default_bucket), &[line])
            .await
    }

    /// Write multiple points to `InfluxDB` in a single request.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or `InfluxDB` returns an error status.
    pub async fn write_points(
        &self,
        points: &[Point],
        bucket: Option<&str>,
    ) -> Result<(), SinqttError> {
        let lines: Vec<String> = points.iter().map(Point::to_line_protocol).collect();
        self.write_lines(bucket.unwrap_or(&self.default_bucket), &lines)
            .await
    }

    /// Write line protocol lines to `bucket` in a single request.
    ///
    /// With the v3 API, lines that `InfluxDB` rejects are logged and the rest
    /// are stored; this counts as success.
    ///
    /// # Errors
    ///
    /// [`SinqttError::InfluxDbUnavailable`] for failures worth retrying
    /// (connection errors, timeouts, HTTP 429 and 5xx),
    /// [`SinqttError::InfluxDbRejected`] when the data was rejected (HTTP 400
    /// or 422), [`SinqttError::InfluxDbTooLarge`] when the request was too large
    /// (HTTP 413), and [`SinqttError::InfluxDb`] for anything else.
    pub async fn write_lines(&self, bucket: &str, lines: &[String]) -> Result<(), SinqttError> {
        if lines.is_empty() {
            return Ok(());
        }
        let body = self.encode_body(lines)?;

        if self.api() == WriteApi::V3 {
            let request = self
                .client
                .post(self.v3_url.clone())
                .query(&[("db", bucket), ("precision", "nanosecond")]);
            let response = self.send(request, body.clone()).await?;
            let status = response.status();

            // InfluxDB 3 confirms a write with 204. InfluxDB 2 does not know
            // this path and answers it with 200 and the page of its web
            // interface, whatever the token is.
            let not_provided = status == StatusCode::OK
                || status == StatusCode::NOT_FOUND
                || status == StatusCode::METHOD_NOT_ALLOWED;
            if status.is_success() && !not_provided {
                return Ok(());
            }
            if not_provided {
                info!("InfluxDB does not provide /api/v3/write_lp ({status}); using /api/v2/write");
                self.api.store(API_V2, Ordering::Relaxed);
            } else {
                let text = error_detail(response).await;
                if status == StatusCode::BAD_REQUEST
                    && let Some(rejected) = parse_partial_write(&text)
                {
                    log_rejected_lines(bucket, lines.len(), &rejected);
                    return Ok(());
                }
                return Err(status_error(bucket, status, &text));
            }
        }

        let request = self.client.post(self.v2_url.clone()).query(&[
            ("org", self.org.as_str()),
            ("bucket", bucket),
            ("precision", "ns"),
        ]);
        let response = self.send(request, body).await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let text = error_detail(response).await;
        Err(status_error(bucket, status, &text))
    }

    /// Join lines into a request body, gzip-compressed if enabled.
    fn encode_body(&self, lines: &[String]) -> Result<Vec<u8>, SinqttError> {
        let body = lines.join("\n");
        if !self.enable_gzip {
            return Ok(body.into_bytes());
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(body.as_bytes())?;
        Ok(encoder.finish()?)
    }

    /// Add headers and body, and send the request.
    async fn send(
        &self,
        mut request: reqwest::RequestBuilder,
        body: Vec<u8>,
    ) -> Result<reqwest::Response, SinqttError> {
        request = request
            .header("Authorization", self.authorization.clone())
            .header("Content-Type", "text/plain; charset=utf-8");
        if self.enable_gzip {
            request = request.header("Content-Encoding", "gzip");
        }
        request
            .body(body)
            .send()
            .await
            .map_err(|e| SinqttError::InfluxDbUnavailable(error_chain(&e)))
    }

    /// Get the default bucket name.
    #[must_use]
    pub fn default_bucket(&self) -> &str {
        &self.default_bucket
    }
}

/// What an unsuccessful response says: where it redirects to, or its body.
async fn error_detail(response: reqwest::Response) -> String {
    if response.status().is_redirection()
        && let Some(location) = response.headers().get(LOCATION)
    {
        return format!(
            "the server redirects to {}",
            String::from_utf8_lossy(location.as_bytes())
        );
    }
    response.text().await.unwrap_or_default()
}

/// Map an unsuccessful HTTP status to an error, marking retryable ones.
fn status_error(bucket: &str, status: StatusCode, body: &str) -> SinqttError {
    let message = format!(
        "write to bucket '{bucket}' failed with status {status}: {}",
        body.trim()
    );
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        SinqttError::InfluxDbUnavailable(message)
    } else if status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY {
        SinqttError::InfluxDbRejected(message)
    } else if status == StatusCode::PAYLOAD_TOO_LARGE {
        SinqttError::InfluxDbTooLarge(message)
    } else {
        SinqttError::InfluxDb(message)
    }
}

/// A line rejected in a partial write.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RejectedLine {
    line_number: u64,
    error_message: String,
}

/// Parse an `InfluxDB` 3 partial-write response, which lists rejected lines:
/// `{"error": "partial write ...", "data": [{"error_message": ..., "line_number": 2, ...}]}`
fn parse_partial_write(body: &str) -> Option<Vec<RejectedLine>> {
    let value: Value = serde_json::from_str(body).ok()?;
    let error = value.get("error")?.as_str()?;
    if !error.contains("partial write") {
        return None;
    }
    let rejected = value
        .get("data")?
        .as_array()?
        .iter()
        .map(|item| RejectedLine {
            line_number: item
                .get("line_number")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            error_message: item
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
        .collect();
    Some(rejected)
}

fn log_rejected_lines(bucket: &str, total: usize, rejected: &[RejectedLine]) {
    const SHOWN: usize = 5;
    warn!(
        "InfluxDB rejected {} of {total} points in bucket '{bucket}'",
        rejected.len()
    );
    for line in rejected.iter().take(SHOWN) {
        warn!("  line {}: {}", line.line_number, line.error_message);
    }
    if rejected.len() > SHOWN {
        warn!("  ... and {} more", rejected.len() - SHOWN);
    }
}

/// Represents an InfluxDB data point.
#[derive(Debug, Clone)]
pub struct Point {
    pub measurement: String,
    pub tags: HashMap<String, String>,
    pub fields: HashMap<String, FieldValue>,
    pub timestamp: Option<i64>,
}

/// Field value types supported by InfluxDB.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldValue {
    /// Floating-point number.
    Float(f64),
    /// Signed integer.
    Int(i64),
    /// Unsigned integer.
    UInt(u64),
    /// String value.
    String(String),
    /// Boolean value.
    Bool(bool),
}

impl FieldValue {
    /// Create a `FieldValue` from a `serde_json::Value`.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        match value {
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Some(Self::Int(i))
                } else if let Some(u) = n.as_u64() {
                    Some(Self::UInt(u))
                } else {
                    n.as_f64().filter(|f| f.is_finite()).map(Self::Float)
                }
            }
            Value::String(s) => Some(Self::String(s.clone())),
            Value::Bool(b) => Some(Self::Bool(*b)),
            _ => None,
        }
    }

    /// Create a Float field value.
    #[must_use]
    pub const fn float(value: f64) -> Self {
        Self::Float(value)
    }

    /// Create an Int field value.
    #[must_use]
    pub const fn int(value: i64) -> Self {
        Self::Int(value)
    }

    /// Create a String field value.
    #[must_use]
    pub fn string(value: impl Into<String>) -> Self {
        Self::String(value.into())
    }

    /// Create a Bool field value.
    #[must_use]
    pub const fn bool(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl Point {
    /// Create a new point with the given measurement name.
    #[must_use]
    pub fn new(measurement: impl Into<String>) -> Self {
        Self {
            measurement: measurement.into(),
            tags: HashMap::new(),
            fields: HashMap::new(),
            timestamp: None,
        }
    }

    /// Add a tag to the point.
    #[must_use]
    pub fn tag(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.tags.insert(key.into(), value.into());
        self
    }

    /// Add a tag to the point (mutable reference version).
    pub fn add_tag(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.tags.insert(key.into(), value.into());
        self
    }

    /// Add a field to the point.
    #[must_use]
    pub fn field(mut self, key: impl Into<String>, value: FieldValue) -> Self {
        self.fields.insert(key.into(), value);
        self
    }

    /// Add a field to the point (mutable reference version).
    pub fn add_field(&mut self, key: impl Into<String>, value: FieldValue) -> &mut Self {
        self.fields.insert(key.into(), value);
        self
    }

    /// Add a field from a JSON value.
    #[must_use]
    pub fn field_from_json(mut self, key: impl Into<String>, value: &Value) -> Self {
        if let Some(field_value) = FieldValue::from_json(value) {
            self.fields.insert(key.into(), field_value);
        }
        self
    }

    /// Set the timestamp in nanoseconds.
    #[must_use]
    pub const fn timestamp(mut self, ts: i64) -> Self {
        self.timestamp = Some(ts);
        self
    }

    /// Set the timestamp from a `jiff::Timestamp`.
    ///
    /// Timestamps outside the range of `InfluxDB` nanosecond timestamps
    /// (years 1677 to 2262) leave the point without a timestamp.
    #[must_use]
    pub fn timestamp_from(mut self, ts: jiff::Timestamp) -> Self {
        self.timestamp = i64::try_from(ts.as_nanosecond()).ok();
        self
    }

    /// Check if the point has any fields.
    #[must_use]
    pub fn has_fields(&self) -> bool {
        !self.fields.is_empty()
    }

    /// Convert the point to InfluxDB line protocol format.
    #[must_use]
    pub fn to_line_protocol(&self) -> String {
        let mut line = escape_measurement(&self.measurement);

        // Add tags (sorted for consistency)
        let mut tag_pairs: Vec<_> = self.tags.iter().collect();
        tag_pairs.sort_by_key(|(k, _)| *k);
        for (key, value) in tag_pairs {
            let value = escape_tag_value(value);
            if !value.is_empty() {
                line.push(',');
                line.push_str(&escape_tag_key(key));
                line.push('=');
                line.push_str(&value);
            }
        }

        // Add fields (sorted for consistency)
        line.push(' ');
        let mut field_pairs: Vec<_> = self.fields.iter().collect();
        field_pairs.sort_by_key(|(k, _)| *k);
        let field_strs: Vec<String> = field_pairs
            .iter()
            // Line protocol has no representation for NaN or infinity.
            .filter(|(_, value)| !matches!(value, FieldValue::Float(f) if !f.is_finite()))
            .map(|(key, value)| {
                let escaped_key = escape_field_key(key);
                let value_str = match value {
                    // Always write a decimal point so InfluxDB stores a float.
                    FieldValue::Float(f) if f.fract() == 0.0 => format!("{f}.0"),
                    FieldValue::Float(f) => format!("{f}"),
                    FieldValue::Int(i) => format!("{i}i"),
                    FieldValue::UInt(u) => format!("{u}u"),
                    FieldValue::String(s) => format!("\"{}\"", escape_string_value(s)),
                    FieldValue::Bool(b) => format!("{b}"),
                };
                format!("{escaped_key}={value_str}")
            })
            .collect();
        line.push_str(&field_strs.join(","));

        // Add timestamp if present
        if let Some(ts) = self.timestamp {
            line.push(' ');
            line.push_str(&ts.to_string());
        }

        line
    }
}

/// Escape `s` for line protocol, backslash-escaping `special` characters.
///
/// Line breaks and tabs are always written as `\n`, `\r` and `\t` so that a
/// value can never start a new line (which would inject another point).
///
/// Trailing backslashes are left out: line protocol cannot express them, and
/// they would escape the separator that follows.
fn escape(s: &str, special: &[char]) -> String {
    let s = s.trim_end_matches('\\');
    let mut out = String::with_capacity(s.len());
    // Number of backslashes directly before the current character.
    let mut backslashes = 0;
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if special.contains(&c) => {
                // InfluxDB 3 reads `\\,` as a backslash and a separator, so
                // backslashes before an escaped character are escaped too.
                out.extend(std::iter::repeat_n('\\', backslashes + 1));
                out.push(c);
            }
            c => out.push(c),
        }
        backslashes = if c == '\\' { backslashes + 1 } else { 0 };
    }
    out
}

fn escape_measurement(s: &str) -> String {
    escape(s, &[',', ' '])
}

fn escape_tag_key(s: &str) -> String {
    escape(s, &[',', '=', ' '])
}

fn escape_tag_value(s: &str) -> String {
    escape(s, &[',', '=', ' '])
}

fn escape_field_key(s: &str) -> String {
    escape(s, &[',', '=', ' '])
}

fn escape_string_value(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_line_protocol_simple() {
        let point = Point::new("temperature").field("value", FieldValue::Float(23.5));

        assert_eq!(point.to_line_protocol(), "temperature value=23.5");
    }

    #[test]
    fn test_line_protocol_integer_float() {
        let point = Point::new("count").field("value", FieldValue::Float(100.0));

        // Should have .0 suffix for whole numbers
        assert_eq!(point.to_line_protocol(), "count value=100.0");
    }

    #[test]
    fn test_line_protocol_with_tags() {
        let point = Point::new("temperature")
            .tag("location", "room1")
            .field("value", FieldValue::Float(23.5));

        assert_eq!(
            point.to_line_protocol(),
            "temperature,location=room1 value=23.5"
        );
    }

    #[test]
    fn test_line_protocol_multiple_tags() {
        let point = Point::new("temperature")
            .tag("location", "room1")
            .tag("sensor", "dht22")
            .field("value", FieldValue::Float(23.5));

        // Tags should be sorted alphabetically
        assert_eq!(
            point.to_line_protocol(),
            "temperature,location=room1,sensor=dht22 value=23.5"
        );
    }

    #[test]
    fn test_line_protocol_with_timestamp() {
        let point = Point::new("temperature")
            .field("value", FieldValue::Float(23.5))
            .timestamp(1_609_459_200_000_000_000);

        assert_eq!(
            point.to_line_protocol(),
            "temperature value=23.5 1609459200000000000"
        );
    }

    #[test]
    fn test_line_protocol_integer_field() {
        let point = Point::new("count").field("value", FieldValue::Int(42));

        assert_eq!(point.to_line_protocol(), "count value=42i");
    }

    #[test]
    fn test_line_protocol_unsigned_field() {
        let point = Point::new("count").field("value", FieldValue::UInt(42));

        assert_eq!(point.to_line_protocol(), "count value=42u");
    }

    #[test]
    fn test_line_protocol_string_field() {
        let point = Point::new("event").field("message", FieldValue::String("hello world".into()));

        assert_eq!(point.to_line_protocol(), r#"event message="hello world""#);
    }

    #[test]
    fn test_line_protocol_bool_field() {
        let point = Point::new("status")
            .field("active", FieldValue::Bool(true))
            .field("error", FieldValue::Bool(false));

        assert_eq!(point.to_line_protocol(), "status active=true,error=false");
    }

    #[test]
    fn test_line_protocol_multiple_fields() {
        let point = Point::new("weather")
            .field("humidity", FieldValue::Float(65.2))
            .field("temperature", FieldValue::Float(23.5));

        // Fields should be sorted alphabetically
        assert_eq!(
            point.to_line_protocol(),
            "weather humidity=65.2,temperature=23.5"
        );
    }

    #[test]
    fn test_line_protocol_escape_measurement() {
        let point = Point::new("my measurement").field("value", FieldValue::Int(1));

        assert_eq!(point.to_line_protocol(), r"my\ measurement value=1i");
    }

    #[test]
    fn test_line_protocol_escape_tag_key() {
        let point = Point::new("test")
            .tag("my tag", "value")
            .field("value", FieldValue::Int(1));

        assert_eq!(point.to_line_protocol(), r"test,my\ tag=value value=1i");
    }

    #[test]
    fn test_line_protocol_escape_tag_value() {
        let point = Point::new("test")
            .tag("location", "room 1")
            .field("value", FieldValue::Int(1));

        assert_eq!(point.to_line_protocol(), r"test,location=room\ 1 value=1i");
    }

    #[test]
    fn test_line_protocol_escape_string_value() {
        let point =
            Point::new("event").field("message", FieldValue::String(r#"say "hello""#.into()));

        assert_eq!(point.to_line_protocol(), r#"event message="say \"hello\"""#);
    }

    #[test]
    fn test_line_protocol_escape_backslash() {
        let point = Point::new("event").field("path", FieldValue::String(r"C:\Users\test".into()));

        assert_eq!(point.to_line_protocol(), r#"event path="C:\\Users\\test""#);
    }

    #[test]
    fn test_line_protocol_newlines_cannot_inject_lines() {
        let point = Point::new("m\nx")
            .tag("t", "a\nb\rc\td")
            .field("f\nk", FieldValue::Int(1));

        let line = point.to_line_protocol();
        assert!(!line.contains('\n') && !line.contains('\r'));
        assert_eq!(line, r"m\nx,t=a\nb\rc\td f\nk=1i");
    }

    #[test]
    fn test_line_protocol_trailing_backslash_cannot_join_tags() {
        // `a=x\,b=y` would store the single tag a = "x,b=y".
        let point = Point::new(r"m\")
            .tag("a", r"x\")
            .tag(r"b\\", "y")
            .tag("c", r"\")
            .field(r"f\", FieldValue::Int(1));

        assert_eq!(point.to_line_protocol(), "m,a=x,b=y f=1i");
    }

    #[test]
    fn test_line_protocol_backslash_before_special_character() {
        let line = |value: &str| {
            Point::new("m")
                .tag("a", value)
                .field("v", FieldValue::Int(1))
                .to_line_protocol()
        };

        assert_eq!(line(r"x\,b=y"), r"m,a=x\\\,b\=y v=1i");
        assert_eq!(line(r"x\\ y"), r"m,a=x\\\\\ y v=1i");
        // Other backslashes need no escaping.
        assert_eq!(line(r"C:\dir\file"), r"m,a=C:\dir\file v=1i");
    }

    #[test]
    fn test_line_protocol_escape_equals_and_comma() {
        let point = Point::new("a,b")
            .tag("k=1", "v,2")
            .field("f=x", FieldValue::Int(1));

        assert_eq!(point.to_line_protocol(), r"a\,b,k\=1=v\,2 f\=x=1i");
    }

    #[test]
    fn test_field_value_from_json_large_unsigned() {
        let json = serde_json::json!(u64::MAX);
        assert_eq!(
            FieldValue::from_json(&json),
            Some(FieldValue::UInt(u64::MAX))
        );
    }

    #[test]
    fn test_timestamp_from_jiff() {
        let ts = jiff::Timestamp::from_second(1_609_459_200).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        let point = Point::new("m")
            .field("v", FieldValue::Int(1))
            .timestamp_from(ts);
        assert_eq!(point.timestamp, Some(1_609_459_200_000_000_000));
    }

    #[test]
    fn test_parse_partial_write() {
        let body = r#"{"error":"partial write of line protocol occurred","data":[{"error_message":"invalid column type","line_number":2,"original_line":"m v=1i"},{"error_message":"No fields were provided","line_number":4,"original_line":"broken"}]}"#;
        let rejected = parse_partial_write(body).expect("partial write response");
        assert_eq!(rejected.len(), 2);
        assert_eq!(rejected[0].line_number, 2);
        assert_eq!(rejected[1].error_message, "No fields were provided");
    }

    #[test]
    fn test_parse_partial_write_other_errors() {
        assert!(parse_partial_write(r#"{"error":"database not found"}"#).is_none());
        assert!(parse_partial_write("Not found").is_none());
    }

    #[test]
    fn test_status_error_classification() {
        let kind = |status| match status_error("b", status, "") {
            SinqttError::InfluxDbUnavailable(_) => "retry",
            SinqttError::InfluxDbRejected(_) => "rejected",
            SinqttError::InfluxDbTooLarge(_) => "too large",
            _ => "other",
        };
        assert_eq!(kind(StatusCode::SERVICE_UNAVAILABLE), "retry");
        assert_eq!(kind(StatusCode::INTERNAL_SERVER_ERROR), "retry");
        assert_eq!(kind(StatusCode::TOO_MANY_REQUESTS), "retry");
        assert_eq!(kind(StatusCode::BAD_REQUEST), "rejected");
        assert_eq!(kind(StatusCode::UNPROCESSABLE_ENTITY), "rejected");
        assert_eq!(kind(StatusCode::UNAUTHORIZED), "other");
        assert_eq!(kind(StatusCode::NOT_FOUND), "other");
        assert_eq!(kind(StatusCode::PAYLOAD_TOO_LARGE), "too large");
    }

    #[test]
    fn test_line_protocol_empty_tag_skipped() {
        let point = Point::new("test")
            .tag("filled", "value")
            .tag("empty", "")
            .field("value", FieldValue::Int(1));

        assert_eq!(point.to_line_protocol(), "test,filled=value value=1i");
    }

    #[test]
    fn test_line_protocol_full_example() {
        let point = Point::new("sensor_data")
            .tag("device", "sensor01")
            .tag("location", "room1")
            .field("humidity", FieldValue::Float(65.0))
            .field("temperature", FieldValue::Float(23.5))
            .timestamp(1_609_459_200_000_000_000);

        assert_eq!(
            point.to_line_protocol(),
            "sensor_data,device=sensor01,location=room1 humidity=65.0,temperature=23.5 1609459200000000000"
        );
    }

    #[test]
    fn test_field_value_from_json_int() {
        let json = serde_json::json!(42);
        let field = FieldValue::from_json(&json).unwrap();
        assert_eq!(field, FieldValue::Int(42));
    }

    #[test]
    fn test_field_value_from_json_float() {
        let json = serde_json::json!(23.5);
        let field = FieldValue::from_json(&json).unwrap();
        assert_eq!(field, FieldValue::Float(23.5));
    }

    #[test]
    fn test_field_value_from_json_string() {
        let json = serde_json::json!("hello");
        let field = FieldValue::from_json(&json).unwrap();
        assert_eq!(field, FieldValue::String("hello".into()));
    }

    #[test]
    fn test_field_value_from_json_bool() {
        let json = serde_json::json!(true);
        let field = FieldValue::from_json(&json).unwrap();
        assert_eq!(field, FieldValue::Bool(true));
    }

    #[test]
    fn test_field_value_from_json_null_returns_none() {
        let json = serde_json::json!(null);
        assert!(FieldValue::from_json(&json).is_none());
    }

    #[test]
    fn test_field_value_from_json_object_returns_none() {
        let json = serde_json::json!({"key": "value"});
        assert!(FieldValue::from_json(&json).is_none());
    }

    #[test]
    fn test_point_has_fields() {
        let point = Point::new("test");
        assert!(!point.has_fields());

        let point = point.field("value", FieldValue::Int(1));
        assert!(point.has_fields());
    }

    #[test]
    fn test_point_mutable_methods() {
        let mut point = Point::new("test");
        point.add_tag("location", "room1");
        point.add_field("value", FieldValue::Int(42));

        assert_eq!(point.to_line_protocol(), "test,location=room1 value=42i");
    }

    #[test]
    fn test_field_from_json() {
        let json = serde_json::json!({"temp": 23.5, "count": 42});
        let point = Point::new("test")
            .field_from_json("temp", &json["temp"])
            .field_from_json("count", &json["count"]);

        assert_eq!(point.to_line_protocol(), "test count=42i,temp=23.5");
    }
}
