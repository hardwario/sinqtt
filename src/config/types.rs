//! Configuration types for sinqtt.

use crate::error::ConfigError;
use reqwest::Url;
use reqwest::header::HeaderValue;
use serde::de::{self, Deserializer, Unexpected, Visitor};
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
}

impl InfluxDBConfig {
    /// The server's URL. `host` may include a scheme (`https://...`); plain
    /// HTTP is the default.
    pub(crate) fn base_url(&self) -> Result<Url, ConfigError> {
        let host = self.host.trim_end_matches('/');
        let url = if host.starts_with("http://") || host.starts_with("https://") {
            format!("{host}:{}", self.port)
        } else {
            format!("http://{host}:{}", self.port)
        };
        Url::parse(&url).map_err(|e| {
            ConfigError::Validation(format!(
                "influxdb.host and influxdb.port do not form a valid URL '{url}': {e}"
            ))
        })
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
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub username: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub password: Option<String>,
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
    pub fields: HashMap<String, FieldSpec>,
    #[serde(default)]
    pub tags: HashMap<String, String>,
    #[serde(default)]
    pub httpcontent: HashMap<String, String>,
}

/// Field specification - either a simple string or typed config.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum FieldSpec {
    Simple(String),
    Typed(FieldConfig),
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

struct PortVisitor;

impl Visitor<'_> for PortVisitor {
    type Value = u16;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a port number between 0 and 65535")
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<u16, E> {
        u16::try_from(value).map_err(|_| E::invalid_value(Unexpected::Unsigned(value), &self))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<u16, E> {
        u16::try_from(value).map_err(|_| E::invalid_value(Unexpected::Signed(value), &self))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<u16, E> {
        value
            .trim()
            .parse::<u16>()
            .map_err(|_| E::invalid_value(Unexpected::Str(value), &self))
    }
}

fn deserialize_port<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u16, D::Error> {
    deserializer.deserialize_any(PortVisitor)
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
