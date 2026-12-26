//! Configuration validation.

use super::types::{Config, FIELD_TYPES, FieldSpec, PointConfig};
use crate::error::ConfigError;
use crate::expr::Expression;
use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};
use jsonpath_rust::parser::parse_json_path;
use std::path::Path;

/// HTTP methods supported for forwarding.
const HTTP_ACTIONS: &[&str] = &["post", "put", "patch"];

/// Validate the configuration.
///
/// Every JSONPath, expression, cron schedule and topic filter is checked here,
/// so that `--test` reports mistakes before the bridge starts.
///
/// # Errors
///
/// Returns the first problem found.
pub fn validate_config(config: &Config) -> Result<(), ConfigError> {
    validate_mqtt(config)?;
    validate_influxdb(config)?;
    validate_http(config)?;

    if let Some(b64) = &config.base64decode {
        if !b64.source.contains("$.") {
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

fn validate_mqtt(config: &Config) -> Result<(), ConfigError> {
    let mqtt = &config.mqtt;
    require_non_empty(&mqtt.host, "MQTT host")?;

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
    if mqtt.certfile.is_some() && mqtt.cafile.is_none() {
        return Err(ConfigError::Validation(
            "MQTT certfile/keyfile require cafile (TLS is enabled by cafile)".into(),
        ));
    }

    Ok(())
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

    let url = reqwest::Url::parse(&http.destination).map_err(|e| {
        ConfigError::Validation(format!(
            "http.destination '{}' is not a valid URL: {e}",
            http.destination
        ))
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ConfigError::Validation(format!(
            "http.destination must use http or https, got '{}'",
            url.scheme()
        )));
    }

    if !HTTP_ACTIONS.contains(&http.action.to_ascii_lowercase().as_str()) {
        return Err(ConfigError::Validation(format!(
            "http.action must be one of {}, got '{}'",
            HTTP_ACTIONS.join(", "),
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

    if point.fields.is_empty() {
        return Err(ConfigError::Validation(format!(
            "Point {index} must have at least one field"
        )));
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
        parse_cron_schedule(schedule).map_err(with_context)?;
    }

    Ok(())
}

/// Validate a value spec: an expression (`= ...`), a JSONPath (contains `$.`)
/// or a literal.
fn validate_value_spec(spec: &str) -> Result<(), ConfigError> {
    if spec.starts_with('=') {
        Expression::parse(spec)
            .map(|_| ())
            .map_err(|e| ConfigError::InvalidExpression(format!("'{spec}': {e}")))
    } else if spec.contains("$.") {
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
    parse_json_path(path)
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
        assert!(validate_value_spec("= $.payload * 2").is_ok());
        assert!(validate_value_spec("$.payload[[").is_err());
        assert!(validate_value_spec("= 1 + ((").is_err());
        assert!(validate_value_spec("= unknown(1)").is_err());
    }
}
