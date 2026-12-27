//! Message processing pipeline.

use super::influxdb::{FieldValue, Point};
use super::payload::parse_payload;
use super::spec::{CompiledPath, ValueSpec, as_f64};
use super::topics::topic_matches;
use crate::config::{
    Base64DecodeConfig, FieldSpec, NumberType, PointConfig, TimestampSource, parse_cron_schedule,
};
use crate::error::SinqttError;
use base64::Engine;
use croner::Cron;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;
use tracing::{debug, warn};

/// Parsed MQTT message ready for processing.
///
/// The message is exposed to JSONPath as an object with the keys `topic`
/// (list of topic levels), `payload`, `timestamp`, `qos`, `retain`, for a payload that is
/// not text `payload_binary`, and, when base64 decoding is configured, `base64decoded`.
#[derive(Debug, Clone)]
pub struct ParsedMessage {
    topic: Vec<String>,
    qos: u8,
    base64decoded: Option<HashMap<String, Base64Decoded>>,
    /// JSON object used for JSONPath queries, built once per message.
    object: Value,
    /// Why a payload that looks like JSON was not parsed as JSON.
    json_error: Option<String>,
}

impl ParsedMessage {
    /// Topic levels (the topic split on `/`).
    #[must_use]
    pub fn topic(&self) -> &[String] {
        &self.topic
    }

    /// Parsed payload: JSON if the payload is valid JSON, otherwise the raw
    /// string, or `null` for an empty payload.
    #[must_use]
    pub fn payload(&self) -> &Value {
        &self.object["payload"]
    }

    /// QoS level the message was received with.
    #[must_use]
    pub fn qos(&self) -> u8 {
        self.qos
    }

    /// Base64-decoded data, keyed by the configured target name.
    #[must_use]
    pub fn base64decoded(&self) -> Option<&HashMap<String, Base64Decoded>> {
        self.base64decoded.as_ref()
    }

    /// The time in the `timestamp` of a JSON payload: Unix time in seconds, as mqtt2influxdb
    /// reads it.
    ///
    /// Anything else gives `None`: other types, times in milliseconds (the year 50000),
    /// and times before 2000, which come from a clock that is not set or from a counter.
    #[must_use]
    pub fn payload_timestamp(&self) -> Option<jiff::Timestamp> {
        const MIN: jiff::Timestamp = jiff::Timestamp::constant(946_684_800, 0);
        let value = self.object["payload"].get("timestamp")?;
        let nanos = if let Some(seconds) = value.as_i64() {
            i128::from(seconds) * 1_000_000_000
        } else {
            // A float holds the current time with a precision of about 0.2 µs.
            let micros = (value.as_f64()? * 1e6).round();
            micros
                .is_finite()
                .then_some(micros as i128)?
                .checked_mul(1000)?
        };
        let timestamp = jiff::Timestamp::from_nanosecond(nanos).ok()?;
        // InfluxDB stores nanoseconds in 64 bits, which ends in the year 2262.
        (timestamp >= MIN && i64::try_from(nanos).is_ok()).then_some(timestamp)
    }

    /// The JSON object that JSONPath expressions are evaluated against.
    #[must_use]
    pub fn as_value(&self) -> &Value {
        &self.object
    }
}

/// Base64 decoded data.
#[derive(Debug, Clone)]
pub struct Base64Decoded {
    pub raw: Vec<u8>,
    pub hex: String,
}

/// Message processor for transforming MQTT messages.
pub struct MessageProcessor {
    base64: Option<(Base64DecodeConfig, CompiledPath)>,
}

impl MessageProcessor {
    /// Create a new message processor.
    #[must_use]
    pub fn new(base64_config: Option<Base64DecodeConfig>) -> Self {
        let base64 = base64_config.map(|config| {
            let source = CompiledPath::parse(&config.source);
            (config, source)
        });
        Self { base64 }
    }

    /// Parse an MQTT message that is not a retained one, see [`Self::parse`].
    ///
    /// # Errors
    ///
    /// This function is currently infallible but returns `Result` for API consistency.
    pub fn parse_message(
        &self,
        topic: &str,
        payload: &[u8],
        qos: u8,
    ) -> Result<ParsedMessage, SinqttError> {
        Ok(self.parse(topic, payload, qos, false))
    }

    /// Parse an MQTT message into a structured format.
    ///
    /// Payloads that are valid JSON are parsed as JSON; anything else is kept as a string.
    /// An empty payload becomes `null`. In JSON, `NaN`, `Infinity` and numbers out of range
    /// become `null` too, because `InfluxDB` cannot store them.
    ///
    /// Of a payload that is not UTF-8, the invalid parts are replaced in the string, and the
    /// bytes are available as `payload_binary`.
    #[must_use]
    pub fn parse(&self, topic: &str, payload: &[u8], qos: u8, retain: bool) -> ParsedMessage {
        let topic_parts: Vec<String> = topic.split('/').map(String::from).collect();
        let text = String::from_utf8_lossy(payload);
        let is_text = matches!(text, Cow::Borrowed(_));
        let (payload_value, json_error) = parse_payload(text);

        let mut object = json!({
            "topic": topic_parts,
            "payload": payload_value,
            "timestamp": null,
            "qos": qos,
            "retain": retain,
        });
        if !is_text {
            object["payload_binary"] = json!({
                "raw": payload,
                "hex": hex::encode(payload),
                "size": payload.len(),
            });
        }

        let mut base64decoded = None;
        if let Some((config, source)) = &self.base64
            && let Some(decoded) = decode_base64(&object, config, source)
        {
            object["base64decoded"] = json!({
                config.target.as_str(): {
                    "raw": decoded.raw,
                    "hex": decoded.hex,
                }
            });
            base64decoded = Some(HashMap::from([(config.target.clone(), decoded)]));
        }

        ParsedMessage {
            topic: topic_parts,
            qos,
            base64decoded,
            object,
            json_error,
        }
    }

    /// Build a JSON object representing the message for JSONPath queries.
    #[must_use]
    pub fn build_message_object(&self, msg: &ParsedMessage) -> Value {
        msg.object.clone()
    }

    /// Extract a value using the given specification.
    ///
    /// Supports three modes:
    /// - Expression mode (starts with `=`): Evaluate mathematical expression
    /// - JSONPath mode (contains `$.` or starts with `$[`): Extract using JSONPath
    /// - Literal mode: Return the spec string as-is
    ///
    /// The spec is parsed on every call; the bridge uses [`CompiledPoint`],
    /// which parses its specs once.
    #[must_use]
    pub fn get_value(&self, spec: &str, msg: &ParsedMessage) -> Option<Value> {
        ValueSpec::parse(spec).evaluate(&msg.object)
    }

    /// Convert a value to the specified type.
    ///
    /// Supported types: `float`, `int`, `str` (or `string`), `bool` and
    /// `booltoint`. Returns `None` if the value cannot be converted.
    #[must_use]
    pub fn convert_type(&self, value: &Value, type_name: &str) -> Option<Value> {
        convert_type(value, type_name)
    }

    /// Extract field value according to field specification.
    #[must_use]
    pub fn extract_field(&self, spec: &FieldSpec, msg: &ParsedMessage) -> Option<Value> {
        CompiledField::new(String::new(), spec).extract(msg)
    }

    /// Build the `InfluxDB` point for a point configuration.
    ///
    /// Returns `None` (and logs why) if the measurement name cannot be
    /// determined or no field has a value. The timestamp is left unset.
    #[must_use]
    pub fn build_point(&self, config: &PointConfig, msg: &ParsedMessage) -> Option<Point> {
        CompiledPoint::new(config.clone()).build(msg)
    }

    /// Check if a topic matches a subscription filter (`+` and `#` wildcards).
    ///
    /// Topics starting with `$` (such as `$SYS/...`) are not matched by a
    /// wildcard in the first level, as required by the MQTT specification. Of a shared
    /// subscription (`$share/<group>/<filter>`), the filter is compared.
    #[must_use]
    pub fn topic_matches(&self, pattern: &str, topic: &str) -> bool {
        topic_matches(pattern, topic)
    }

    /// Check if a cron schedule matches the current minute in local time.
    ///
    /// Like Python's `pycron.is_now()`, this is true for the whole minute in
    /// which the schedule fires. The local time zone is taken from the `TZ`
    /// environment variable or the system configuration.
    #[must_use]
    pub fn schedule_matches(&self, schedule: &str) -> bool {
        self.schedule_matches_at(schedule, jiff::ZonedDateTime::now().datetime())
    }

    /// Check if a cron schedule fires within the minute of the given wall-clock time.
    #[must_use]
    pub fn schedule_matches_at(&self, schedule: &str, time: jiff::civil::DateTime) -> bool {
        parse_cron_schedule(schedule).is_ok_and(|cron| fires_within_minute(&cron, time))
    }
}

/// A point configuration with its specs and schedule parsed once.
///
/// The bridge makes one for each configured point when it starts, so that no
/// JSONPath, expression or schedule is parsed again for each message.
#[derive(Debug, Clone)]
pub struct CompiledPoint {
    config: PointConfig,
    measurement: ValueSpec,
    tags: Vec<(String, ValueSpec)>,
    fields: Vec<CompiledField>,
    httpcontent: Vec<(String, ValueSpec)>,
    schedule: Schedule,
    numbers: NumberType,
}

#[derive(Debug, Clone)]
enum Schedule {
    /// No schedule: every message is written.
    Always,
    Cron(Box<Cron>),
    /// A schedule that cannot be parsed matches nothing. Configuration
    /// validation rejects these.
    Never,
}

#[derive(Debug, Clone)]
struct CompiledField {
    name: String,
    value: ValueSpec,
    field_type: Option<String>,
}

impl CompiledField {
    fn new(name: String, spec: &FieldSpec) -> Self {
        let field_type = match spec {
            FieldSpec::Simple(_) => None,
            FieldSpec::Typed(config) => config.field_type.clone(),
        };
        Self {
            name,
            value: ValueSpec::parse(spec.value()),
            field_type,
        }
    }

    fn extract(&self, msg: &ParsedMessage) -> Option<Value> {
        let value = self.value.evaluate(&msg.object)?;
        let Some(type_name) = &self.field_type else {
            return Some(value);
        };
        let converted = convert_type(&value, type_name);
        if converted.is_none() {
            debug!("Cannot convert {value} to type '{type_name}'");
        }
        converted
    }
}

impl CompiledPoint {
    /// Parse the specs and the schedule of a point configuration.
    #[must_use]
    pub fn new(config: PointConfig) -> Self {
        let measurement = ValueSpec::parse(&config.measurement);
        let tags = config
            .tags
            .iter()
            .map(|(name, spec)| (name.clone(), ValueSpec::parse(spec)))
            .collect();
        let fields = config
            .fields
            .iter()
            .map(|(name, spec)| CompiledField::new(name.clone(), spec))
            .collect();
        let mut httpcontent: Vec<(String, ValueSpec)> = config
            .httpcontent
            .iter()
            .map(|(key, spec)| (key.clone(), ValueSpec::parse(spec)))
            .collect();
        httpcontent.sort_by(|(a, _), (b, _)| a.cmp(b));
        let schedule = match config.schedule.as_deref() {
            None => Schedule::Always,
            Some(schedule) => parse_cron_schedule(schedule)
                .map_or(Schedule::Never, |cron| Schedule::Cron(Box::new(cron))),
        };
        Self {
            config,
            measurement,
            tags,
            fields,
            httpcontent,
            schedule,
            numbers: NumberType::default(),
        }
    }

    /// Set how JSON numbers are stored in fields without a `type`.
    #[must_use]
    pub const fn numbers(mut self, numbers: NumberType) -> Self {
        self.numbers = numbers;
        self
    }

    /// The point configuration.
    #[must_use]
    pub fn config(&self) -> &PointConfig {
        &self.config
    }

    /// Whether the point has no schedule, or its schedule matches the current
    /// minute in local time (see [`MessageProcessor::schedule_matches`]).
    #[must_use]
    pub fn schedule_matches(&self) -> bool {
        match &self.schedule {
            Schedule::Always => true,
            Schedule::Never => false,
            Schedule::Cron(cron) => {
                fires_within_minute(cron, jiff::ZonedDateTime::now().datetime())
            }
        }
    }

    /// Build the `InfluxDB` point for a message.
    ///
    /// Returns `None` (and logs why) if the measurement name cannot be
    /// determined or no field has a value. The timestamp is left unset.
    #[must_use]
    pub fn build(&self, msg: &ParsedMessage) -> Option<Point> {
        let Some(measurement) = self
            .measurement
            .evaluate(&msg.object)
            .as_ref()
            .and_then(value_to_string)
            .filter(|m| !m.is_empty())
        else {
            warn!(
                "Could not determine measurement name from '{}'{}",
                self.config.measurement,
                not_json(msg)
            );
            return None;
        };
        if measurement.starts_with('#') {
            warn!(
                "Cannot write measurement '{measurement}': InfluxDB takes a line starting with '#' for a comment"
            );
            return None;
        }

        let mut point = Point::new(measurement);

        for (name, spec) in &self.tags {
            if let Some(value) = spec
                .evaluate(&msg.object)
                .as_ref()
                .and_then(value_to_string)
                .filter(|v| !v.is_empty())
            {
                point.add_tag(name, value);
            }
        }

        for field in &self.fields {
            match field.extract(msg).as_ref().and_then(FieldValue::from_json) {
                Some(value) => {
                    let value = match (self.numbers, field.field_type.as_ref()) {
                        (NumberType::Float, None) => value.integer_to_float(),
                        _ => value,
                    };
                    point.add_field(&field.name, value);
                }
                None => debug!(
                    "No value for field '{}' of measurement '{}'",
                    field.name, point.measurement
                ),
            }
        }

        if !point.has_fields() {
            warn!(
                "No fields to write for measurement: {}{}",
                point.measurement,
                not_json(msg)
            );
            return None;
        }

        Some(point)
    }

    /// The time to store the point with: the one in the payload, unless there is none or
    /// the configuration says to use the time of receipt.
    #[must_use]
    pub fn timestamp(&self, msg: &ParsedMessage, received_at: jiff::Timestamp) -> jiff::Timestamp {
        match self.config.timestamp {
            TimestampSource::Payload => msg.payload_timestamp().unwrap_or(received_at),
            TimestampSource::Received => received_at,
        }
    }

    /// The values to forward over HTTP (`httpcontent`) for a message, sorted by key. Those
    /// without a value are left out.
    #[must_use]
    pub fn build_http_content(&self, msg: &ParsedMessage) -> Vec<(&str, String)> {
        self.httpcontent
            .iter()
            .filter_map(|(key, spec)| {
                let value = value_to_string(&spec.evaluate(&msg.object)?)?;
                Some((key.as_str(), value))
            })
            .collect()
    }
}

/// A hint for messages without values: the payload was meant to be JSON but is not.
fn not_json(msg: &ParsedMessage) -> String {
    msg.json_error
        .as_ref()
        .map(|e| format!(" (the payload is not valid JSON: {e})"))
        .unwrap_or_default()
}

/// Whether a schedule fires within the minute of the given wall-clock time.
fn fires_within_minute(cron: &Cron, time: jiff::civil::DateTime) -> bool {
    // Any second at which the schedule can fire will do. Looking for the next occurrence
    // instead takes milliseconds if it is far away.
    (0..60)
        .find(|second| cron.pattern.second_match(*second).unwrap_or(false))
        .and_then(|second| i8::try_from(second).ok())
        .and_then(|second| time.with().second(second).subsec_nanosecond(0).build().ok())
        .is_some_and(|time| cron.is_time_matching(&time).unwrap_or(false))
}

/// Convert a value to the named field type, or `None` if it cannot be converted.
fn convert_type(value: &Value, type_name: &str) -> Option<Value> {
    match type_name {
        "float" => as_f64(value).map(Value::from),
        "int" => match value {
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Some(Value::from(i))
                } else if let Some(u) = n.as_u64() {
                    Some(Value::from(u))
                } else {
                    n.as_f64().and_then(f64_to_i64).map(Value::from)
                }
            }
            Value::String(s) => s.trim().parse::<i64>().ok().map(Value::from),
            Value::Bool(b) => Some(Value::from(i64::from(*b))),
            _ => None,
        },
        "str" | "string" => match value {
            Value::String(s) => Some(Value::String(s.clone())),
            Value::Null => None,
            other => Some(Value::String(other.to_string())),
        },
        "bool" => as_bool(value).map(Value::Bool),
        "booltoint" => as_bool(value).map(|b| Value::from(i64::from(b))),
        _ => None,
    }
}

/// Decode base64 content from the message object.
fn decode_base64(
    object: &Value,
    config: &Base64DecodeConfig,
    source: &CompiledPath,
) -> Option<Base64Decoded> {
    let Some(value) = source.first(object) else {
        debug!("Base64 source {} not found in message", config.source);
        return None;
    };
    let Some(encoded) = value.as_str() else {
        debug!("Base64 source {} is not a string", config.source);
        return None;
    };
    match base64::engine::general_purpose::STANDARD.decode(encoded.trim()) {
        Ok(raw) => {
            let hex = hex::encode(&raw);
            Some(Base64Decoded { raw, hex })
        }
        Err(e) => {
            warn!("Base64 decode of {} failed: {e}", config.source);
            None
        }
    }
}

/// Boolean view of a JSON value: booleans, numbers (non-zero is true) and
/// the strings true/false, yes/no, on/off, 1/0 (case-insensitive).
fn as_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_f64().map(|f| f != 0.0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Truncate a float to an integer if it is finite and in range.
fn f64_to_i64(f: f64) -> Option<i64> {
    // `i64::MAX as f64` rounds up to 2^63, so the upper bound is exclusive.
    let in_range = f.is_finite() && f >= i64::MIN as f64 && f < i64::MAX as f64;
    in_range.then(|| f.trunc() as i64)
}

/// String form of a JSON value for measurement names and tags.
/// `null` has no string form.
fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(topic: &str, payload: &[u8]) -> ParsedMessage {
        match MessageProcessor::new(None).parse_message(topic, payload, 0) {
            Ok(msg) => msg,
            Err(e) => panic!("parse_message failed: {e}"),
        }
    }

    #[test]
    fn test_parse_message_json() {
        let msg = parse("test/topic", b"{\"value\": 42}");
        assert_eq!(msg.topic(), vec!["test", "topic"]);
        assert_eq!(msg.payload()["value"], 42);
    }

    #[test]
    fn test_parse_message_raw_string() {
        let msg = parse("test/topic", b"hello");
        assert_eq!(msg.payload(), &Value::String("hello".to_string()));
    }

    #[test]
    fn test_topic_matches() {
        let processor = MessageProcessor::new(None);

        assert!(processor.topic_matches("test/+/temp", "test/sensor1/temp"));
        assert!(processor.topic_matches("test/#", "test/sensor1/temp"));
        assert!(processor.topic_matches("test/#", "test"));
        assert!(processor.topic_matches("test/sensor1/temp", "test/sensor1/temp"));
        assert!(!processor.topic_matches("test/sensor1/temp", "test/sensor2/temp"));
        assert!(!processor.topic_matches("test/+", "test/a/b"));
        assert!(!processor.topic_matches("test/+/temp", "test/temp"));
    }

    #[test]
    fn test_topic_matches_dollar_topics() {
        let processor = MessageProcessor::new(None);

        assert!(!processor.topic_matches("#", "$SYS/broker/uptime"));
        assert!(!processor.topic_matches("+/broker/uptime", "$SYS/broker/uptime"));
        assert!(processor.topic_matches("$SYS/#", "$SYS/broker/uptime"));
        assert!(processor.topic_matches("$SYS/broker/+", "$SYS/broker/uptime"));
    }

    #[test]
    fn test_numbers_can_be_stored_as_floats() {
        let config: PointConfig = serde_json::from_value(json!({
            "measurement": "m",
            "topic": "t",
            "fields": {
                "whole": "$.payload.whole",
                "large": "$.payload.large",
                "decimal": "$.payload.decimal",
                "count": {"value": "$.payload.whole", "type": "int"},
                "on": "$.payload.on",
                "text": "$.payload.text",
            },
        }))
        .expect("point");
        let msg = parse(
            "t",
            br#"{"whole": -21, "large": 18446744073709551615, "decimal": 0.5, "on": true, "text": "21"}"#,
        );
        let line = |point: CompiledPoint| point.build(&msg).expect("point").to_line_protocol();
        let point = CompiledPoint::new(config);
        assert_eq!(
            line(point.clone()),
            r#"m count=-21i,decimal=0.5,large=18446744073709551615u,on=true,text="21",whole=-21i"#
        );
        // Those with a type, and everything that is not a number, stay as they are.
        assert_eq!(
            line(point.numbers(NumberType::Float)),
            r#"m count=-21i,decimal=0.5,large=18446744073709552000.0,on=true,text="21",whole=-21.0"#
        );
    }

    #[test]
    fn test_get_value_literal() {
        let processor = MessageProcessor::new(None);
        let msg = parse("test/topic", b"42");
        assert_eq!(
            processor.get_value("literal_value", &msg),
            Some(Value::String("literal_value".to_string()))
        );
    }

    #[test]
    fn test_get_value_jsonpath() {
        let processor = MessageProcessor::new(None);
        let msg = parse("test/sensor1/temp", b"{\"temperature\": 23.5}");
        assert_eq!(
            processor.get_value("$.payload.temperature", &msg),
            Some(json!(23.5))
        );
    }

    #[test]
    fn test_expression_uses_numeric_strings_and_bools() {
        let processor = MessageProcessor::new(None);
        let msg = parse("t", br#"{"temp": "21.5", "on": true}"#);
        assert_eq!(
            processor.get_value("= $.payload.temp * 2", &msg),
            Some(json!(43.0))
        );
        assert_eq!(
            processor.get_value("= $.payload.on * 100", &msg),
            Some(json!(100.0))
        );
    }

    #[test]
    fn test_expression_with_non_numeric_variable_is_none() {
        let processor = MessageProcessor::new(None);
        let msg = parse("t", br#"{"state": "ON"}"#);
        assert_eq!(processor.get_value("= $.payload.state * 2", &msg), None);
    }

    #[test]
    fn test_convert_type() {
        let processor = MessageProcessor::new(None);

        assert_eq!(
            processor.convert_type(&json!("42.5"), "float"),
            Some(json!(42.5))
        );
        assert_eq!(
            processor.convert_type(&json!(true), "float"),
            Some(json!(1.0))
        );
        assert_eq!(processor.convert_type(&json!(42.7), "int"), Some(json!(42)));
        assert_eq!(processor.convert_type(&json!(true), "int"), Some(json!(1)));
        assert_eq!(
            processor.convert_type(&json!("true"), "bool"),
            Some(json!(true))
        );
        assert_eq!(
            processor.convert_type(&json!("false"), "bool"),
            Some(json!(false))
        );
        assert_eq!(
            processor.convert_type(&json!(0.0), "bool"),
            Some(json!(false))
        );
        assert_eq!(
            processor.convert_type(&json!(5), "booltoint"),
            Some(json!(1))
        );
        assert_eq!(processor.convert_type(&json!(12), "str"), Some(json!("12")));
        assert_eq!(processor.convert_type(&json!(null), "str"), None);
        assert_eq!(processor.convert_type(&json!("abc"), "int"), None);
        assert_eq!(processor.convert_type(&json!(1), "unknown"), None);
    }

    #[test]
    fn test_build_point_skips_null_tags() {
        let processor = MessageProcessor::new(None);
        let msg = parse("dev/1", br#"{"v": 1, "loc": null}"#);
        let config: PointConfig = match serde_json::from_value(json!({
            "measurement": "m",
            "topic": "dev/+",
            "fields": {"v": "$.payload.v"},
            "tags": {"id": "$.topic[1]", "loc": "$.payload.loc"}
        })) {
            Ok(config) => config,
            Err(e) => panic!("invalid test config: {e}"),
        };

        let point = processor.build_point(&config, &msg);
        assert_eq!(
            point.map(|p| p.to_line_protocol()).as_deref(),
            Some("m,id=1 v=1i")
        );
    }

    fn point_config(value: Value) -> PointConfig {
        match serde_json::from_value(value) {
            Ok(config) => config,
            Err(e) => panic!("invalid test config: {e}"),
        }
    }

    #[test]
    fn test_compiled_point_builds_point_and_http_content() {
        let config = point_config(json!({
            "measurement": "$.topic[0]",
            "topic": "chester/+/data",
            "fields": {
                "voltage": "$.payload.battery.voltage",
                "rssi": {"value": "$.payload.rssi", "type": "float"},
                "fahrenheit": "= 32 + $.payload.thermometer.temperature * 9 / 5",
                "missing": "$.payload.nothing"
            },
            "tags": {"id": "$.topic[1]", "kind": "sensor"},
            "httpcontent": {"t": "$.payload.thermometer.temperature"}
        }));
        let compiled = CompiledPoint::new(config.clone());
        let msg = parse(
            "chester/dev-1/data",
            br#"{"battery": {"voltage": 3.6}, "thermometer": {"temperature": 20}, "rssi": -80}"#,
        );

        let line = compiled.build(&msg).map(|p| p.to_line_protocol());
        assert_eq!(
            line.as_deref().map(|l| l.split(' ').next()),
            Some(Some("chester,id=dev-1,kind=sensor"))
        );
        let point = compiled.build(&msg).expect("point");
        assert_eq!(point.fields.get("voltage"), Some(&FieldValue::Float(3.6)));
        assert_eq!(point.fields.get("rssi"), Some(&FieldValue::Float(-80.0)));
        assert_eq!(
            point.fields.get("fahrenheit"),
            Some(&FieldValue::Float(68.0))
        );
        assert_eq!(point.fields.len(), 3);
        assert_eq!(compiled.build_http_content(&msg), [("t", "20".to_string())]);

        // The string-based API gives the same result.
        let processor = MessageProcessor::new(None);
        assert_eq!(
            processor
                .build_point(&config, &msg)
                .map(|p| p.to_line_protocol()),
            line
        );
    }

    #[test]
    fn test_compiled_point_schedule() {
        let mut config = point_config(json!({
            "measurement": "m",
            "topic": "t",
            "fields": {"v": "$.payload"}
        }));
        assert!(CompiledPoint::new(config.clone()).schedule_matches());

        config.schedule = Some("* * * * *".to_string());
        assert!(CompiledPoint::new(config.clone()).schedule_matches());

        // Validation rejects invalid schedules; a point with one is never written.
        config.schedule = Some("not a schedule".to_string());
        assert!(!CompiledPoint::new(config).schedule_matches());
    }

    #[test]
    fn test_schedule_uses_standard_weekdays() {
        let processor = MessageProcessor::new(None);
        // 2026-12-14 is a Monday, 2026-12-13 a Sunday.
        let monday = jiff::civil::date(2026, 12, 14).at(8, 0, 0, 0);
        let sunday = jiff::civil::date(2026, 12, 13).at(8, 0, 0, 0);

        assert!(processor.schedule_matches_at("0 8 * * 1", monday));
        assert!(!processor.schedule_matches_at("0 8 * * 1", sunday));
        assert!(processor.schedule_matches_at("0 8 * * 0", sunday));
        assert!(processor.schedule_matches_at("0 8 * * 7", sunday));
        assert!(processor.schedule_matches_at("0 8 * * 1-5", monday));
        assert!(!processor.schedule_matches_at("0 8 * * 1-5", sunday));
        assert!(processor.schedule_matches_at("0 8 * * MON-FRI", monday));
    }

    #[test]
    fn test_schedule_with_seconds_matches_the_whole_minute() {
        let processor = MessageProcessor::new(None);
        let at = |hour, minute, second| jiff::civil::date(2026, 12, 14).at(hour, minute, second, 5);
        assert!(processor.schedule_matches_at("30 0 9 * * *", at(9, 0, 0)));
        assert!(processor.schedule_matches_at("30 0 9 * * *", at(9, 0, 59)));
        assert!(!processor.schedule_matches_at("30 0 9 * * *", at(9, 1, 30)));
        assert!(processor.schedule_matches_at("* * 9 * * *", at(9, 1, 30)));
        assert!(processor.schedule_matches_at("0 0 9 14 12 * 2026", at(9, 0, 30)));
        assert!(!processor.schedule_matches_at("0 0 9 14 12 * 2027", at(9, 0, 30)));
    }

    #[test]
    fn test_payload_timestamp() {
        let time = |payload: &str| {
            parse("t", payload.as_bytes())
                .payload_timestamp()
                .map(|t| t.as_nanosecond())
        };
        assert_eq!(
            time(r#"{"timestamp": 1798376214}"#),
            Some(1_798_376_214_000_000_000)
        );
        assert_eq!(
            time(r#"{"timestamp": 1798376214.123456}"#),
            Some(1_798_376_214_123_456_000)
        );
        for payload in [
            r#"{"v": 1}"#,
            r#"{"timestamp": "1798376214"}"#,
            r#"{"timestamp": null}"#,
            r#"{"timestamp": true}"#,
            // Milliseconds, a counter, a negative number, and out of any range.
            r#"{"timestamp": 1798376214000}"#,
            r#"{"timestamp": 86400}"#,
            r#"{"timestamp": -1798376214}"#,
            r#"{"timestamp": 1e300}"#,
            r#"{"timestamp": 18446744073709551615}"#,
            "1798376214",
            r#"[{"timestamp": 1798376214}]"#,
        ] {
            assert_eq!(time(payload), None, "{payload}");
        }
    }

    #[test]
    fn test_timestamp_source() {
        let received = jiff::Timestamp::constant(1_800_000_000, 5);
        let sent = jiff::Timestamp::constant(1_798_376_214, 0);
        let mut config = point_config(json!({
            "measurement": "m", "topic": "t", "fields": {"v": "$.payload.v"}
        }));
        let with = parse("t", br#"{"v": 1, "timestamp": 1798376214}"#);
        let without = parse("t", br#"{"v": 1}"#);

        let point = CompiledPoint::new(config.clone());
        assert_eq!(point.timestamp(&with, received), sent);
        assert_eq!(point.timestamp(&without, received), received);

        config.timestamp = TimestampSource::Received;
        let point = CompiledPoint::new(config);
        assert_eq!(point.timestamp(&with, received), received);
    }

    #[test]
    fn test_binary_payload() {
        let msg = parse("t", &[0x01, 0xff, 0x02]);
        assert_eq!(
            msg.as_value()["payload_binary"],
            json!({"raw": [1, 255, 2], "hex": "01ff02", "size": 3})
        );
        let text = parse("t", "příliš".as_bytes());
        assert!(text.as_value().get("payload_binary").is_none());
    }

    #[test]
    fn test_retain_is_available() {
        let processor = MessageProcessor::new(None);
        let msg = processor.parse("t", b"1", 0, true);
        assert_eq!(processor.get_value("$.retain", &msg), Some(json!(true)));
    }

    #[test]
    fn test_measurement_starting_with_hash_is_refused() {
        // InfluxDB would skip the line as a comment and still confirm the write.
        let processor = MessageProcessor::new(None);
        let config = point_config(json!({
            "measurement": "$.payload.name", "topic": "t", "fields": {"v": "$.payload.v"}
        }));
        let build = |payload: &[u8]| processor.build_point(&config, &parse("t", payload));
        assert!(build(br##"{"name": "#1 pump", "v": 5}"##).is_none());
        assert!(build(br##"{"name": "pump #1", "v": 5}"##).is_some());
    }

    #[test]
    fn test_nan_in_json_does_not_lose_the_other_values() {
        let config = point_config(json!({
            "measurement": "m",
            "topic": "t",
            "fields": {"temp": "$.payload.temp", "hum": "$.payload.hum"}
        }));
        let line = |payload: &[u8]| {
            CompiledPoint::new(config.clone())
                .build(&parse("t", payload))
                .map(|p| p.to_line_protocol())
        };
        assert_eq!(
            line(br#"{"temp": NaN, "hum": 40}"#).as_deref(),
            Some("m hum=40i")
        );
        assert_eq!(line(br#"{"temp": 21, "hum": 40"#), None);
    }
}
