//! Configuration validation.

use super::types::{Config, FIELD_TYPES, FieldSpec, MqttConfig, PointConfig};
use crate::bridge::{HttpAction, is_jsonpath, parse_path, split_shared};
use crate::error::ConfigError;
use crate::expr::Expression;
use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};
use std::path::Path;
use tracing::warn;

/// The column in which `InfluxDB` stores the time of a point.
const TIME: &str = "time";

/// Validate the configuration.
///
/// Every JSONPath, expression, cron schedule and topic filter is checked here,
/// so that `--test` reports mistakes before the bridge starts.
///
/// # Errors
///
/// Returns the first problem found.
pub fn validate_config(config: &Config) -> Result<(), ConfigError> {
    validate_mqtt(&config.mqtt)?;
    validate_influxdb(config)?;
    validate_http(config)?;

    if let Some(b64) = &config.base64decode {
        if !is_jsonpath(&b64.source) {
            return Err(ConfigError::Validation(format!(
                "base64decode.source must be a JSONPath (e.g. $.payload.data), got '{}'",
                b64.source
            )));
        }
        validate_jsonpath(&b64.source)?;
        require_non_empty(&b64.target, "base64decode.target")?;
    }

    if config.points.is_empty() {
        return Err(ConfigError::Validation(
            "At least one point must be configured".into(),
        ));
    }

    for (index, point) in config.points.iter().enumerate() {
        validate_point(index, point)?;
    }

    Ok(())
}

fn validate_mqtt(mqtt: &MqttConfig) -> Result<(), ConfigError> {
    require_non_empty(&mqtt.host, "MQTT host")?;
    let colons = mqtt.host.matches(':').count();
    // An IPv6 address has more than one colon.
    if colons == 1 || mqtt.host.contains(['/', ' ']) {
        return Err(ConfigError::Validation(format!(
            "mqtt.host must be only a host name or an address, without a scheme or port, got '{}'",
            mqtt.host
        )));
    }

    for file in [&mqtt.cafile, &mqtt.certfile, &mqtt.keyfile]
        .into_iter()
        .flatten()
    {
        require_file(file)?;
    }

    if mqtt.certfile.is_some() != mqtt.keyfile.is_some() {
        return Err(ConfigError::Validation(
            "MQTT certfile and keyfile must be set together".into(),
        ));
    }

    // The files exist, but can they be used?
    crate::tls::client_config(mqtt)
        .map(|_| ())
        .map_err(|e| ConfigError::Validation(format!("mqtt: {e}")))
}

fn validate_influxdb(config: &Config) -> Result<(), ConfigError> {
    let influxdb = &config.influxdb;
    require_non_empty(&influxdb.host, "InfluxDB host")?;
    require_non_empty(&influxdb.token, "InfluxDB token")?;
    require_non_empty(&influxdb.org, "InfluxDB org")?;
    require_non_empty(&influxdb.bucket, "InfluxDB bucket")?;
    influxdb.base_url()?;
    influxdb.authorization()?;
    Ok(())
}

fn validate_http(config: &Config) -> Result<(), ConfigError> {
    let Some(http) = &config.http else {
        return Ok(());
    };

    http.destination_url()?;

    if http.action.parse::<HttpAction>().is_err() {
        let actions: Vec<String> = HttpAction::ALL
            .iter()
            .map(|action| action.as_str().to_lowercase())
            .collect();
        return Err(ConfigError::Validation(format!(
            "http.action must be one of {}, got '{}'",
            actions.join(", "),
            http.action
        )));
    }

    Ok(())
}

fn validate_point(index: usize, point: &PointConfig) -> Result<(), ConfigError> {
    let context = if point.measurement.is_empty() {
        format!("points[{index}]")
    } else {
        format!("points[{index}] ({})", point.measurement)
    };
    let with_context = |e: ConfigError| match e {
        ConfigError::Validation(msg) => ConfigError::Validation(format!("{context}: {msg}")),
        ConfigError::InvalidJsonPath(msg) => {
            ConfigError::InvalidJsonPath(format!("{context}: {msg}"))
        }
        ConfigError::InvalidExpression(msg) => {
            ConfigError::InvalidExpression(format!("{context}: {msg}"))
        }
        ConfigError::InvalidCron(msg) => ConfigError::InvalidCron(format!("{context}: {msg}")),
        other => other,
    };

    if point.measurement.is_empty() {
        return Err(ConfigError::Validation(format!(
            "Point {index} measurement cannot be empty"
        )));
    }
    validate_value_spec(&point.measurement).map_err(with_context)?;

    if point.topic.is_empty() {
        return Err(ConfigError::Validation(format!(
            "Point {index} topic cannot be empty"
        )));
    }
    if !rumqttc::valid_filter(&point.topic) {
        return Err(with_context(ConfigError::Validation(format!(
            "invalid MQTT topic filter '{}' ('+' and '#' must occupy a whole level, '#' must be last)",
            point.topic
        ))));
    }
    if point.topic.starts_with("$share") {
        // `split_shared` finds no group if there is no filter after it.
        let (group, filter) = split_shared(&point.topic);
        if group.is_none_or(|group| group.is_empty() || group.contains('+')) || filter.is_empty() {
            return Err(with_context(ConfigError::Validation(format!(
                "invalid shared subscription '{}' (expected $share/<group>/<topic filter>)",
                point.topic
            ))));
        }
    }

    if point.fields.is_empty() {
        return Err(ConfigError::Validation(format!(
            "Point {index} must have at least one field"
        )));
    }

    if point.fields.keys().all(|name| name == TIME) {
        return Err(with_context(ConfigError::Validation(format!(
            "InfluxDB does not accept a field called '{TIME}'"
        ))));
    }
    if point.tags.contains_key(TIME) {
        return Err(with_context(ConfigError::Validation(format!(
            "InfluxDB does not accept a tag called '{TIME}'"
        ))));
    }
    // InfluxDB 2 stores the other fields of these points.
    if point.fields.contains_key(TIME) {
        warn!(
            "{context}: InfluxDB 3 rejects points with a field called '{TIME}', and InfluxDB 2 leaves it out"
        );
    }
    for name in point.fields.keys() {
        if point.tags.contains_key(name) {
            warn!("{context}: InfluxDB 3 rejects points with a tag and a field called '{name}'");
        }
    }

    for (name, spec) in &point.fields {
        require_non_empty(name, "field name").map_err(with_context)?;
        validate_value_spec(spec.value())
            .map_err(|e| with_context(prefix(e, &format!("field '{name}'"))))?;
        if let FieldSpec::Typed(typed) = spec
            && let Some(field_type) = &typed.field_type
            && !FIELD_TYPES.contains(&field_type.as_str())
        {
            return Err(with_context(ConfigError::Validation(format!(
                "field '{name}' has unknown type '{field_type}' (expected one of {})",
                FIELD_TYPES.join(", ")
            ))));
        }
    }

    for (name, spec) in &point.tags {
        require_non_empty(name, "tag name").map_err(with_context)?;
        validate_value_spec(spec).map_err(|e| with_context(prefix(e, &format!("tag '{name}'"))))?;
    }

    for (name, spec) in &point.httpcontent {
        validate_value_spec(spec)
            .map_err(|e| with_context(prefix(e, &format!("httpcontent '{name}'"))))?;
    }

    if let Some(schedule) = &point.schedule {
        let cron = parse_cron_schedule(schedule).map_err(with_context)?;
        // Searched from a fixed date, so that a schedule for one year does not become an
        // error when the year is over.
        let start = jiff::civil::date(1970, 1, 1).at(0, 0, 0, 0);
        if cron.find_next_occurrence(&start, true).is_err() {
            return Err(with_context(ConfigError::InvalidCron(format!(
                "'{schedule}' never occurs"
            ))));
        }
    }

    Ok(())
}

/// Validate a value spec: an expression (`= ...`), a JSONPath (contains `$.` or starts
/// with `$[`) or a literal.
fn validate_value_spec(spec: &str) -> Result<(), ConfigError> {
    if spec.starts_with('=') {
        Expression::parse(spec)
            .map(|_| ())
            .map_err(|e| ConfigError::InvalidExpression(format!("'{spec}': {e}")))
    } else if is_jsonpath(spec) {
        validate_jsonpath(spec)
    } else {
        Ok(())
    }
}

/// Validate a JSONPath expression.
///
/// # Errors
///
/// Returns [`ConfigError::InvalidJsonPath`] if the path cannot be parsed.
pub fn validate_jsonpath(path: &str) -> Result<(), ConfigError> {
    parse_path(path)
        .map(|_| ())
        .map_err(|e| ConfigError::InvalidJsonPath(format!("{path}: {e}")))
}

/// Parse a cron schedule.
///
/// Accepts standard 5-field cron (`minute hour day month weekday`), an optional
/// leading seconds field and an optional trailing year field. Weekdays follow
/// standard cron numbering (0 or 7 = Sunday, 1 = Monday, ..., 6 = Saturday) and
/// names (`MON-FRI`) are accepted. When both day-of-month and day-of-week are
/// restricted, both must match.
///
/// # Errors
///
/// Returns [`ConfigError::InvalidCron`] if the expression is not valid.
pub fn parse_cron_schedule(schedule: &str) -> Result<Cron, ConfigError> {
    let fields = schedule.split_whitespace().count();
    if !(5..=7).contains(&fields) {
        return Err(ConfigError::InvalidCron(format!(
            "'{schedule}' must have 5 fields (minute hour day month weekday), optionally with leading seconds and trailing year"
        )));
    }

    CronParser::builder()
        .seconds(Seconds::Optional)
        .year(Year::Optional)
        .dom_and_dow(true)
        .build()
        .parse(schedule)
        .map_err(|e| ConfigError::InvalidCron(format!("'{schedule}': {e}")))
}

fn prefix(err: ConfigError, what: &str) -> ConfigError {
    match err {
        ConfigError::InvalidJsonPath(msg) => ConfigError::InvalidJsonPath(format!("{what}: {msg}")),
        ConfigError::InvalidExpression(msg) => {
            ConfigError::InvalidExpression(format!("{what}: {msg}"))
        }
        other => other,
    }
}

fn require_non_empty(value: &str, what: &str) -> Result<(), ConfigError> {
    if value.is_empty() {
        return Err(ConfigError::Validation(format!("{what} cannot be empty")));
    }
    Ok(())
}

fn require_file(path: &Path) -> Result<(), ConfigError> {
    if !path.is_file() {
        return Err(ConfigError::FileNotFound(path.display().to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_cron_valid() {
        // Standard 5-field cron expressions
        assert!(parse_cron_schedule("0 * * * *").is_ok());
        assert!(parse_cron_schedule("*/5 * * * *").is_ok());
        assert!(parse_cron_schedule("0 0 * * *").is_ok());
        assert!(parse_cron_schedule("0 8 * * 1-5").is_ok());
        assert!(parse_cron_schedule("0 8 * * MON-FRI").is_ok());
        assert!(parse_cron_schedule("0 8 * * 0,7").is_ok());
        // 6-field cron expression (with seconds)
        assert!(parse_cron_schedule("0 0 * * * *").is_ok());
        // 7-field cron expression (with seconds and year)
        assert!(parse_cron_schedule("0 0 12 1 1 * 2030").is_ok());
    }

    #[test]
    fn test_validate_cron_invalid() {
        assert!(parse_cron_schedule("invalid").is_err());
        assert!(parse_cron_schedule("* *").is_err());
        assert!(parse_cron_schedule("").is_err());
        assert!(parse_cron_schedule("60 * * * *").is_err());
        assert!(parse_cron_schedule("* * * * 8").is_err());
        assert!(parse_cron_schedule("* * * * * * * *").is_err());
    }

    #[test]
    fn test_validate_value_spec() {
        assert!(validate_value_spec("literal").is_ok());
        assert!(validate_value_spec("$.payload.temp").is_ok());
        assert!(validate_value_spec("$.payload['pm2.5']").is_ok());
        assert!(validate_value_spec("$.payload.co2-level").is_ok());
        assert!(validate_value_spec("$['payload']['x']").is_ok());
        assert!(validate_value_spec("$['payload'").is_err());
        assert!(validate_value_spec("= $.payload * 2").is_ok());
        assert!(validate_value_spec("$.payload[[").is_err());
        assert!(validate_value_spec("= 1 + ((").is_err());
        assert!(validate_value_spec("= unknown(1)").is_err());
    }
}
