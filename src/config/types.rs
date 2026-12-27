//! Configuration types for sinqtt.

use crate::bridge::DEFAULT_QOS;
use crate::error::ConfigError;
use reqwest::Url;
use reqwest::header::HeaderValue;
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, Deserializer, MapAccess, Unexpected, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;

/// Root configuration structure.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub mqtt: MqttConfig,
    pub influxdb: InfluxDBConfig,
    #[serde(default)]
    pub http: Option<HttpConfig>,
    #[serde(default)]
    pub base64decode: Option<Base64DecodeConfig>,
    pub points: Vec<PointConfig>,
}

/// MQTT broker configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MqttConfig {
    pub host: String,
    #[serde(deserialize_with = "deserialize_port")]
    pub port: u16,
    /// Fixed client id. With it, the broker keeps the session and queues messages while
    /// sinqtt is not connected.
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub client_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub username: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub password: Option<String>,
    /// CA certificate (PEM). Setting it enables TLS.
    #[serde(default, deserialize_with = "deserialize_optional_path")]
    pub cafile: Option<PathBuf>,
    /// Client certificate (PEM) for mutual TLS.
    #[serde(default, deserialize_with = "deserialize_optional_path")]
    pub certfile: Option<PathBuf>,
    /// Client private key (PEM) for mutual TLS.
    #[serde(default, deserialize_with = "deserialize_optional_path")]
    pub keyfile: Option<PathBuf>,
    /// Ignore the messages that the broker had stored before sinqtt subscribed.
    #[serde(default, deserialize_with = "deserialize_bool")]
    pub skip_retained: bool,
}

impl MqttConfig {
    /// Whether the connection uses TLS: a CA or a client certificate is set.
    #[must_use]
    pub fn uses_tls(&self) -> bool {
        self.cafile.is_some() || self.certfile.is_some()
    }
}

/// `InfluxDB` configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InfluxDBConfig {
    pub host: String,
    #[serde(
        default = "default_influxdb_port",
        deserialize_with = "deserialize_port"
    )]
    pub port: u16,
    pub token: String,
    pub org: String,
    pub bucket: String,
    #[serde(default, deserialize_with = "deserialize_bool")]
    pub enable_gzip: bool,
    /// How JSON numbers are stored in fields without a `type`.
    #[serde(default)]
    pub numbers: NumberType,
}

/// How JSON numbers are stored in fields without a `type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NumberType {
    /// `21` as an integer and `21.5` as a float. `InfluxDB` accepts only one of them in the
    /// same field.
    #[default]
    Auto,
    /// All as floats.
    Float,
}

impl InfluxDBConfig {
    /// The server's URL. `host` can be a name or a URL with a scheme (plain HTTP is the
    /// default), a port, which then takes precedence over `port`, and a path.
    pub(crate) fn base_url(&self) -> Result<Url, ConfigError> {
        // The host is not shown, because it can include a password.
        let invalid = |reason: &str| {
            ConfigError::Validation(format!(
                "influxdb.host is not a host name or an http(s) URL: {reason}"
            ))
        };

        let text = if self.host.contains("://") {
            self.host.clone()
        } else {
            format!("http://{}", self.host)
        };
        let mut url = Url::parse(&text).map_err(|e| invalid(&e.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(invalid(&format!("unknown scheme '{}'", url.scheme())));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(invalid("it must not contain '?' or '#'"));
        }
        // `Url::port` does not tell a missing port from the default one of the scheme.
        let authority = text
            .split_once("://")
            .and_then(|(_, rest)| rest.split('/').next())
            .unwrap_or_default();
        let has_port = authority
            .rsplit_once(':')
            .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
        if !has_port {
            url.set_port(Some(self.port))
                .map_err(|()| invalid("it cannot have a port"))?;
        }
        Ok(url)
    }

    /// The server's address for the log, without a user name or password.
    #[must_use]
    pub fn address(&self) -> String {
        self.base_url().map_or_else(
            |e| e.to_string(),
            |url| {
                let path = url.path().trim_end_matches('/');
                format!("{}{path}", url.origin().ascii_serialization())
            },
        )
    }

    /// The `Authorization` header for the token.
    pub(crate) fn authorization(&self) -> Result<HeaderValue, ConfigError> {
        let mut value = HeaderValue::from_str(&format!("Token {}", self.token)).map_err(|_| {
            ConfigError::Validation(
                "influxdb.token contains a line break or another character that cannot be sent in an HTTP header"
                    .into(),
            )
        })?;
        value.set_sensitive(true);
        Ok(value)
    }
}

fn default_influxdb_port() -> u16 {
    8181
}

/// HTTP forwarding configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    pub destination: String,
    pub action: String,
    /// How the values are encoded in the request body.
    #[serde(default)]
    pub format: HttpFormat,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub username: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub password: Option<String>,
}

impl HttpConfig {
    pub(crate) fn destination_url(&self) -> Result<Url, ConfigError> {
        // The address of a webhook is often a secret, so it is not shown.
        let url = Url::parse(&self.destination).map_err(|e| {
            ConfigError::Validation(format!("http.destination is not a valid URL: {e}"))
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ConfigError::Validation(format!(
                "http.destination must use http or https, got '{}'",
                url.scheme()
            )));
        }
        Ok(url)
    }
}

/// Encoding of the values in an HTTP forwarding request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HttpFormat {
    /// A JSON object of strings.
    #[default]
    Json,
    /// An HTML form (`application/x-www-form-urlencoded`), as sent by mqtt2influxdb.
    Form,
}

/// Base64 decoding configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Base64DecodeConfig {
    pub source: String,
    pub target: String,
}

/// Point configuration for mapping MQTT topics to `InfluxDB` points.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PointConfig {
    pub measurement: String,
    pub topic: String,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub bucket: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub schedule: Option<String>,
    /// QoS of the subscription.
    #[serde(default = "default_qos", deserialize_with = "deserialize_qos")]
    pub qos: u8,
    /// Where the time of the point comes from.
    #[serde(default)]
    pub timestamp: TimestampSource,
    pub fields: HashMap<String, FieldSpec>,
    #[serde(default)]
    pub tags: HashMap<String, String>,
    #[serde(default)]
    pub httpcontent: HashMap<String, String>,
}

fn default_qos() -> u8 {
    DEFAULT_QOS
}

/// Where the time of a point comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TimestampSource {
    /// The `timestamp` of a JSON payload (Unix time in seconds) if it has a valid one,
    /// otherwise the time of receipt.
    #[default]
    Payload,
    /// Always the time of receipt.
    Received,
}

/// Field specification - either a simple string or typed config.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum FieldSpec {
    Simple(String),
    Typed(FieldConfig),
}

/// Not derived: for an untagged enum, every mistake gives only "data did not match any
/// variant".
impl<'de> Deserialize<'de> for FieldSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldSpecVisitor;

        impl<'de> Visitor<'de> for FieldSpecVisitor {
            type Value = FieldSpec;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a string (literal, JSONPath or expression) or a map with `value` and `type`",
                )
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<FieldSpec, E> {
                Ok(FieldSpec::Simple(value.to_string()))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<FieldSpec, A::Error> {
                FieldConfig::deserialize(MapAccessDeserializer::new(map)).map(FieldSpec::Typed)
            }
        }

        deserializer.deserialize_any(FieldSpecVisitor)
    }
}

impl FieldSpec {
    /// The value spec (literal, JSONPath or expression) of this field.
    #[must_use]
    pub fn value(&self) -> &str {
        match self {
            Self::Simple(value) => value,
            Self::Typed(config) => &config.value,
        }
    }
}

/// Typed field configuration with optional type conversion.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FieldConfig {
    pub value: String,
    #[serde(rename = "type")]
    pub field_type: Option<String>,
}

/// Field type names accepted by the `type` option of a field.
pub const FIELD_TYPES: &[&str] = &["float", "int", "str", "string", "bool", "booltoint"];

// ----------------------------------------------------------------------------
// Lenient deserializers
//
// Environment variable substitution always produces strings, so values such as
// `port: ${MQTT_PORT:1883}` arrive as "1883". These helpers accept both the
// native YAML type and its string form.
// ----------------------------------------------------------------------------

struct NumberVisitor {
    max: u16,
    expecting: &'static str,
}

impl NumberVisitor {
    fn check(&self, value: Option<u16>) -> Option<u16> {
        value.filter(|value| *value <= self.max)
    }
}

impl Visitor<'_> for NumberVisitor {
    type Value = u16;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.expecting)
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<u16, E> {
        self.check(u16::try_from(value).ok())
            .ok_or_else(|| E::invalid_value(Unexpected::Unsigned(value), &self))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<u16, E> {
        self.check(u16::try_from(value).ok())
            .ok_or_else(|| E::invalid_value(Unexpected::Signed(value), &self))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<u16, E> {
        self.check(value.trim().parse().ok())
            .ok_or_else(|| E::invalid_value(Unexpected::Str(value), &self))
    }
}

fn deserialize_port<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u16, D::Error> {
    deserializer.deserialize_any(NumberVisitor {
        max: u16::MAX,
        expecting: "a port number between 0 and 65535",
    })
}

fn deserialize_qos<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
    let qos = deserializer.deserialize_any(NumberVisitor {
        max: 2,
        expecting: "a QoS level (0, 1 or 2)",
    })?;
    u8::try_from(qos).map_err(de::Error::custom)
}

struct BoolVisitor;

impl Visitor<'_> for BoolVisitor {
    type Value = bool;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a boolean (true/false)")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<bool, E> {
        Ok(value)
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<bool, E> {
        match value.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Ok(true),
            "false" | "no" | "off" | "0" | "" => Ok(false),
            _ => Err(E::invalid_value(Unexpected::Str(value), &self)),
        }
    }
}

fn deserialize_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    deserializer.deserialize_any(BoolVisitor)
}

/// Optional string where an empty string (e.g. from `${VAR:}`) means "not set".
fn deserialize_optional_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.filter(|s| !s.is_empty()))
}

/// Optional path where an empty string (e.g. from `${VAR:}`) means "not set".
fn deserialize_optional_path<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<PathBuf>, D::Error> {
    Ok(deserialize_optional_string(deserializer)?.map(PathBuf::from))
}
