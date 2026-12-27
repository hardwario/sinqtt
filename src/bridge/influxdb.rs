//! `InfluxDB` writer using line protocol over HTTP.

use crate::config::InfluxDBConfig;
use crate::error::{SinqttError, error_chain};
use reqwest::header::{HeaderValue, LOCATION};
use reqwest::redirect::{Action, Attempt, Policy};
use reqwest::{Client, StatusCode, Url};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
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

impl WriteApi {
    /// The path of the write endpoint.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::V3 => "/api/v3/write_lp",
            Self::V2 => "/api/v2/write",
        }
    }
}

/// No write has succeeded yet.
const API_UNKNOWN: u8 = 0;
const API_V3: u8 = 1;
const API_V2: u8 = 2;

/// Longest part of a server's answer to log.
const MAX_ERROR_CHARS: usize = 500;

/// Why a write failed, and with it what to do with the lines.
#[derive(Debug)]
pub(super) enum WriteError {
    /// `InfluxDB` cannot be reached or is overloaded: keep the lines and try again.
    Unavailable {
        message: String,
        /// A smaller request could succeed, for example if this one was too slow.
        try_smaller: bool,
    },
    /// The server did not accept the write, but not because of the data: a wrong token,
    /// bucket or address. Keep the lines until somebody corrects it.
    Refused(String),
    /// `InfluxDB` stored nothing, because some lines are wrong.
    Rejected {
        message: String,
        api: WriteApi,
        /// Indices of the wrong lines, if the answer names them.
        named: Vec<usize>,
    },
    /// The request was too large.
    TooLarge(String),
}

impl From<WriteError> for SinqttError {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::Unavailable { message, .. } => Self::InfluxDbUnavailable(message),
            WriteError::Refused(message) => Self::InfluxDb(message),
            WriteError::Rejected { message, .. } => Self::InfluxDbRejected(message),
            WriteError::TooLarge(message) => Self::InfluxDbTooLarge(message),
        }
    }
}

/// `InfluxDB` writer for sending data points.
///
/// The writer uses the `InfluxDB` 3 write API. If the server does not provide it (HTTP 404
/// or 405, or the HTTP 200 that `InfluxDB` 2 sends with the page of its web interface), it
/// tries the v2 API, and keeps to it once a write has succeeded there.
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
        // The host can include a path, such as https://example.com/influx.
        let endpoint = |api: WriteApi| {
            let mut url = base_url.clone();
            url.set_path(&format!(
                "{}{}",
                base_url.path().trim_end_matches('/'),
                api.path()
            ));
            url
        };

        Ok(Self {
            client: http_client(Policy::custom(follow_write_redirect))?,
            v3_url: endpoint(WriteApi::V3),
            v2_url: endpoint(WriteApi::V2),
            authorization: config.authorization()?,
            org: config.org.clone(),
            default_bucket: config.bucket.clone(),
            enable_gzip: config.enable_gzip,
            api: AtomicU8::new(API_UNKNOWN),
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
    /// Lines that `InfluxDB` rejects while it stores the others are logged, and the write
    /// counts as a success.
    ///
    /// # Errors
    ///
    /// - [`SinqttError::InfluxDbUnavailable`] for failures worth retrying (connection
    ///   errors, timeouts, HTTP 408, 429 and 5xx).
    /// - [`SinqttError::InfluxDbRejected`] when the data was rejected (HTTP 400 or 422).
    /// - [`SinqttError::InfluxDbTooLarge`] when the request was too large (HTTP 413).
    /// - [`SinqttError::InfluxDb`] for anything else, such as a wrong token, bucket or
    ///   address. The data itself can be right.
    pub async fn write_lines(&self, bucket: &str, lines: &[String]) -> Result<(), SinqttError> {
        Ok(self.send_lines(bucket, lines).await?)
    }

    /// [`Self::write_lines`] with the details the batch writer needs.
    pub(super) async fn send_lines<L: AsRef<str>>(
        &self,
        bucket: &str,
        lines: &[L],
    ) -> Result<(), WriteError> {
        if lines.is_empty() {
            return Ok(());
        }

        let mut v3_status = None;
        if self.api() == WriteApi::V3 {
            let request = self
                .client
                .post(self.v3_url.clone())
                .query(&[("db", bucket), ("precision", "nanosecond")]);
            let response = self.send(request, lines).await?;
            let status = response.status();
            // InfluxDB 2 does not know this path. With its web interface, it answers with
            // 200 and a page, whatever the token is.
            let not_provided = matches!(
                status,
                StatusCode::OK | StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            );
            if !not_provided {
                return self
                    .check_response(WriteApi::V3, bucket, lines, response)
                    .await;
            }
            v3_status = Some(status);
        }

        let request = self.client.post(self.v2_url.clone()).query(&[
            ("org", self.org.as_str()),
            ("bucket", bucket),
            ("precision", "ns"),
        ]);
        let response = self.send(request, lines).await?;
        match (
            self.check_response(WriteApi::V2, bucket, lines, response)
                .await,
            v3_status,
        ) {
            (Err(WriteError::Refused(message)), Some(v3_status)) => {
                Err(WriteError::Refused(format!(
                    "{message} (and {} answers with {v3_status})",
                    WriteApi::V3.path()
                )))
            }
            (result, _) => result,
        }
    }

    /// Whether `InfluxDB` stored the lines.
    async fn check_response<L: AsRef<str>>(
        &self,
        api: WriteApi,
        bucket: &str,
        lines: &[L],
        response: reqwest::Response,
    ) -> Result<(), WriteError> {
        let status = response.status();
        // InfluxDB confirms a write with 204 only. Another success, such as 200 with a
        // login page, comes from something else.
        if status == StatusCode::NO_CONTENT {
            self.confirm(api);
            return Ok(());
        }
        if status.is_success() {
            return Err(WriteError::Refused(format!(
                "the server is not InfluxDB or does not accept writes: it answered {} with {status} instead of 204",
                api.path()
            )));
        }

        let answer = error_detail(response).await;
        let message = format!(
            "write to bucket '{bucket}' failed with status {status}: {}",
            shorten(&answer)
        );
        Err(match status {
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                if let Some(partial) = PartialWrite::parse(&answer) {
                    self.confirm(api);
                    partial.log(bucket, lines.len());
                    return Ok(());
                }
                // InfluxDB 3 describes wrong lines as errors of the line protocol. Its other
                // answers with this status are about the database, such as an invalid name
                // or the limit on the number of databases.
                if api == WriteApi::V3 && !answer.contains("line protocol") {
                    return Err(WriteError::Refused(message));
                }
                WriteError::Rejected {
                    message,
                    api,
                    named: named_lines(&answer, lines),
                }
            }
            StatusCode::PAYLOAD_TOO_LARGE => WriteError::TooLarge(message),
            StatusCode::TOO_MANY_REQUESTS => WriteError::Unavailable {
                message,
                try_smaller: false,
            },
            _ if status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT => {
                WriteError::Unavailable {
                    message,
                    try_smaller: true,
                }
            }
            _ => WriteError::Refused(message),
        })
    }

    /// Remember which API works. The first success decides, so that a proxy that answers
    /// 404 while `InfluxDB` 3 restarts does not switch the API.
    fn confirm(&self, api: WriteApi) {
        let value = match api {
            WriteApi::V3 => API_V3,
            WriteApi::V2 => API_V2,
        };
        if self
            .api
            .compare_exchange(API_UNKNOWN, value, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            info!("Writing to InfluxDB using {}", api.path());
        }
    }

    /// Join lines into a request body, gzip-compressed if enabled.
    fn encode_body<L: AsRef<str>>(&self, lines: &[L]) -> std::io::Result<Vec<u8>> {
        let size = lines.iter().map(|line| line.as_ref().len() + 1).sum();
        let mut body = String::with_capacity(size);
        for line in lines {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(line.as_ref());
        }
        if !self.enable_gzip {
            return Ok(body.into_bytes());
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(body.as_bytes())?;
        encoder.finish()
    }

    /// Add headers and the lines, and send the request.
    async fn send<L: AsRef<str>>(
        &self,
        mut request: reqwest::RequestBuilder,
        lines: &[L],
    ) -> Result<reqwest::Response, WriteError> {
        let body = self
            .encode_body(lines)
            .map_err(|e| WriteError::Refused(format!("cannot compress the write request: {e}")))?;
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
            .map_err(|e| WriteError::Unavailable {
                message: error_chain(&e),
                // Without a connection, the size of the request makes no difference.
                try_smaller: !e.is_connect(),
            })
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

/// `text` on one line and not longer than [`MAX_ERROR_CHARS`], for the log. An answer can
/// be a whole page, or repeat every rejected line.
pub(super) fn shorten(text: &str) -> String {
    let mut words = text.split_whitespace();
    let mut short = String::new();
    let mut chars = 0;
    for word in &mut words {
        if chars > 0 {
            short.push(' ');
        }
        for c in word.chars() {
            if chars >= MAX_ERROR_CHARS {
                short.push_str(" ...");
                return short;
            }
            short.push(c);
            chars += 1;
        }
        chars += 1;
    }
    short
}

/// An answer saying that `InfluxDB` stored the batch except for some lines.
#[derive(Debug, PartialEq, Eq)]
struct PartialWrite {
    /// Number of lines that were not stored, if the answer gives it.
    rejected: Option<usize>,
    reasons: Vec<String>,
}

impl PartialWrite {
    /// Parse the answer of `InfluxDB` 3, which lists the rejected lines:
    /// `{"error": "partial write ...", "data": [{"error_message": ..., "line_number": 2, ...}]}`
    /// or the one of `InfluxDB` 2, which describes one of them:
    /// `{"code": ..., "message": "... partial write: field type conflict: ... dropped=2"}`
    fn parse(body: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(body).ok()?;
        let message = value
            .get("error")
            .or_else(|| value.get("message"))?
            .as_str()?;
        if !message.contains("partial write") {
            return None;
        }

        let Some(lines) = value.get("data").and_then(Value::as_array) else {
            let rejected = message
                .rsplit_once("dropped=")
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .and_then(|count| count.parse().ok());
            return Some(Self {
                rejected,
                reasons: vec![message.to_string()],
            });
        };
        let reasons = lines
            .iter()
            .map(|line| {
                let number = line
                    .get("line_number")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                let reason = line
                    .get("error_message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                format!("line {number}: {reason}")
            })
            .collect();
        Some(Self {
            rejected: Some(lines.len()),
            reasons,
        })
    }

    fn log(&self, bucket: &str, total: usize) {
        const SHOWN: usize = 5;
        match self.rejected {
            Some(rejected) => {
                warn!("InfluxDB rejected {rejected} of {total} points in bucket '{bucket}'");
            }
            None => warn!("InfluxDB rejected some of {total} points in bucket '{bucket}'"),
        }
        for reason in self.reasons.iter().take(SHOWN) {
            warn!("  {}", shorten(reason));
        }
        if self.reasons.len() > SHOWN {
            warn!("  ... and {} more", self.reasons.len() - SHOWN);
        }
    }
}

/// The lines that `InfluxDB` 2 could not parse. It rejects the whole request, but names each
/// of them: `unable to parse '<line>': <reason>`, one per line of the message.
fn named_lines<L: AsRef<str>>(body: &str, lines: &[L]) -> Vec<usize> {
    let message = serde_json::from_str::<Value>(body).ok().and_then(|value| {
        value
            .get("message")
            .and_then(Value::as_str)
            .map(ToString::to_string)
    });
    let Some(message) = message else {
        return Vec::new();
    };
    let mut wrong: HashSet<&str> = HashSet::new();
    for part in message.lines() {
        let Some(part) = part.strip_prefix("unable to parse '") else {
            continue;
        };
        // A line can contain the separator itself, so take every possible end.
        wrong.extend(part.match_indices("': ").map(|(end, _)| &part[..end]));
    }
    if wrong.is_empty() {
        return Vec::new();
    }
    (0..lines.len())
        .filter(|&index| wrong.contains(lines[index].as_ref()))
        .collect()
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

    /// An integer as a float. Beyond 2^53, it is rounded.
    #[must_use]
    pub fn integer_to_float(self) -> Self {
        match self {
            Self::Int(i) => Self::Float(i as f64),
            Self::UInt(u) => Self::Float(u as f64),
            other => other,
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
    fn test_parse_partial_write_v3() {
        let body = r#"{"error":"partial write of line protocol occurred","data":[{"error_message":"invalid column type","line_number":2,"original_line":"m v=1i"},{"error_message":"No fields were provided","line_number":4,"original_line":"broken"}]}"#;
        let partial = PartialWrite::parse(body).expect("partial write response");
        assert_eq!(partial.rejected, Some(2));
        assert_eq!(
            partial.reasons,
            [
                "line 2: invalid column type",
                "line 4: No fields were provided"
            ]
        );
    }

    #[test]
    fn test_parse_partial_write_v2() {
        // The answer of InfluxDB 2.7, with status 422. It stores the other points.
        let body = r#"{"code":"unprocessable entity","message":"failure writing points to database: partial write: field type conflict: input field \"v\" on measurement \"m\" is type float, already exists as type integer dropped=2"}"#;
        let partial = PartialWrite::parse(body).expect("partial write response");
        assert_eq!(partial.rejected, Some(2));
        assert_eq!(partial.reasons.len(), 1);
    }

    #[test]
    fn test_parse_partial_write_other_errors() {
        for body in [
            r#"{"error":"database not found"}"#,
            r#"{"code":"invalid","message":"unable to parse 'm v=': missing field value"}"#,
            "Not found",
            "[1]",
        ] {
            assert_eq!(PartialWrite::parse(body), None, "{body}");
        }
    }

    #[test]
    fn test_named_lines() {
        // The answer of InfluxDB 2.7, with status 400. It stores nothing.
        let body = r#"{"code":"invalid","message":"unable to parse 'p,s=b v=abc 17': invalid boolean\nunable to parse 'p,s=d v=\"it': s\" x': missing field value"}"#;
        let lines = [
            "p,s=a v=2i 17",
            "p,s=b v=abc 17",
            "p,s=c v=3i 17",
            r#"p,s=d v="it': s" x"#,
        ];
        assert_eq!(named_lines(body, &lines), [1, 3]);
        assert!(named_lines(r#"{"message":"unable to parse"}"#, &lines).is_empty());
        assert!(named_lines("<html></html>", &lines).is_empty());
    }

    #[test]
    fn test_shorten() {
        assert_eq!(shorten("  a\n\n b\tc "), "a b c");
        assert_eq!(shorten(""), "");
        let long = shorten(&"é ".repeat(100_000));
        assert!(long.chars().count() <= MAX_ERROR_CHARS + 5);
        assert!(long.ends_with(" ..."));
        assert!(shorten(&"x".repeat(100_000)).len() <= MAX_ERROR_CHARS + 5);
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
