//! Comprehensive tests for configuration module.

use sinqtt::config::{
    Config, FieldSpec, HttpFormat, NumberType, TimestampSource, parse_config_with_env,
};
use sinqtt::error::ConfigError;
use sinqtt::load_config;
use std::collections::HashMap;
use std::io::Write;
use tempfile::NamedTempFile;

// Helper to create a config file and load it
fn load_yaml_config(yaml: &str) -> Result<Config, ConfigError> {
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(yaml.as_bytes()).unwrap();
    load_config(file.path())
}

// ============================================================================
// MqttConfig Tests
// ============================================================================

#[test]
fn test_mqtt_config_minimal() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = load_yaml_config(yaml).unwrap();
    assert_eq!(config.mqtt.host, "localhost");
    assert_eq!(config.mqtt.port, 1883);
    assert!(config.mqtt.username.is_none());
    assert!(config.mqtt.password.is_none());
}

#[test]
fn test_mqtt_config_full() {
    let yaml = r#"
mqtt:
  host: mqtt.example.com
  port: 8883
  username: user
  password: secret
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = load_yaml_config(yaml).unwrap();
    assert_eq!(config.mqtt.host, "mqtt.example.com");
    assert_eq!(config.mqtt.port, 8883);
    assert_eq!(config.mqtt.username, Some("user".to_string()));
    assert_eq!(config.mqtt.password, Some("secret".to_string()));
}

#[test]
fn test_mqtt_port_validation_min() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 0
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = load_yaml_config(yaml).unwrap();
    assert_eq!(config.mqtt.port, 0);
}

#[test]
fn test_mqtt_port_validation_max() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 65535
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = load_yaml_config(yaml).unwrap();
    assert_eq!(config.mqtt.port, 65535);
}

#[test]
fn test_mqtt_empty_host_rejected() {
    let yaml = r#"
mqtt:
  host: ""
  port: 1883
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let result = load_yaml_config(yaml);
    assert!(result.is_err());
}

// ============================================================================
// InfluxDBConfig Tests
// ============================================================================

#[test]
fn test_influxdb_config_minimal() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: my-token
  org: my-org
  bucket: my-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = load_yaml_config(yaml).unwrap();
    assert_eq!(config.influxdb.host, "localhost");
    assert_eq!(config.influxdb.port, 8181); // Default
    assert_eq!(config.influxdb.token, "my-token");
    assert_eq!(config.influxdb.org, "my-org");
    assert_eq!(config.influxdb.bucket, "my-bucket");
    assert!(!config.influxdb.enable_gzip);
}

#[test]
fn test_influxdb_config_with_gzip() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
  enable_gzip: true
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = load_yaml_config(yaml).unwrap();
    assert!(config.influxdb.enable_gzip);
}

#[test]
fn test_influxdb_empty_token_rejected() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: ""
  org: org
  bucket: bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let result = load_yaml_config(yaml);
    assert!(result.is_err());
}

// ============================================================================
// HttpConfig Tests
// ============================================================================

#[test]
fn test_http_config_minimal() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
http:
  destination: http://example.com/api
  action: post
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = load_yaml_config(yaml).unwrap();
    let http = config.http.unwrap();
    assert_eq!(http.destination, "http://example.com/api");
    assert_eq!(http.action, "post");
    assert!(http.username.is_none());
    assert!(http.password.is_none());
}

#[test]
fn test_http_config_with_auth() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
http:
  destination: http://example.com/api
  action: post
  username: user
  password: pass
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = load_yaml_config(yaml).unwrap();
    let http = config.http.unwrap();
    assert_eq!(http.username, Some("user".to_string()));
    assert_eq!(http.password, Some("pass".to_string()));
}

// ============================================================================
// Base64DecodeConfig Tests
// ============================================================================

#[test]
fn test_base64decode_config() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
base64decode:
  source: "$.payload.data"
  target: decoded
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = load_yaml_config(yaml).unwrap();
    let b64 = config.base64decode.unwrap();
    assert_eq!(b64.source, "$.payload.data");
    assert_eq!(b64.target, "decoded");
}

// ============================================================================
// PointConfig Tests
// ============================================================================

#[test]
fn test_point_config_minimal() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
points:
  - measurement: temperature
    topic: test/+/temperature
    fields:
      value: "$.payload"
"#;
    let config = load_yaml_config(yaml).unwrap();
    let point = &config.points[0];
    assert_eq!(point.measurement, "temperature");
    assert_eq!(point.topic, "test/+/temperature");
    assert!(point.bucket.is_none());
    assert!(point.schedule.is_none());
}

#[test]
fn test_point_config_full() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
points:
  - measurement: temperature
    topic: node/+/thermometer/+/temperature
    bucket: custom-bucket
    schedule: "0 * * * *"
    fields:
      value: "$.payload"
    tags:
      sensor_id: "$.topic[1]"
"#;
    let config = load_yaml_config(yaml).unwrap();
    let point = &config.points[0];
    assert_eq!(point.bucket, Some("custom-bucket".to_string()));
    assert_eq!(point.schedule, Some("0 * * * *".to_string()));
    assert!(point.tags.contains_key("sensor_id"));
}

#[test]
fn test_point_valid_schedules() {
    let schedules = vec![
        "* * * * *",
        "0 * * * *",
        "*/5 * * * *",
        "0 9 * * 1-5",
        "30 14 * * *",
        "0 0 1 * *",
        "0,30 * * * *",
    ];

    for schedule in schedules {
        let yaml = format!(
            r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
points:
  - measurement: test
    topic: test
    schedule: "{}"
    fields:
      value: "$.payload"
"#,
            schedule
        );
        let result = load_yaml_config(&yaml);
        assert!(result.is_ok(), "Schedule '{}' should be valid", schedule);
    }
}

#[test]
fn test_point_invalid_schedule() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
points:
  - measurement: test
    topic: test
    schedule: "invalid"
    fields:
      value: "$.payload"
"#;
    let result = load_yaml_config(yaml);
    assert!(result.is_err());
}

#[test]
fn test_point_measurement_jsonpath() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
points:
  - measurement: "$.payload.type"
    topic: test
    fields:
      value: "$.payload"
"#;
    let config = load_yaml_config(yaml).unwrap();
    assert_eq!(config.points[0].measurement, "$.payload.type");
}

#[test]
fn test_point_invalid_measurement_jsonpath() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
points:
  - measurement: "$.invalid["
    topic: test
    fields:
      value: "$.payload"
"#;
    let result = load_yaml_config(yaml);
    assert!(result.is_err());
}

// ============================================================================
// Config Tests
// ============================================================================

#[test]
fn test_empty_points_rejected() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
points: []
"#;
    let result = load_yaml_config(yaml);
    assert!(result.is_err());
}

#[test]
fn test_missing_mqtt_rejected() {
    let yaml = r#"
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
points:
  - measurement: test
    topic: test
    fields:
      value: "$.payload"
"#;
    let result = load_yaml_config(yaml);
    assert!(result.is_err());
}

#[test]
fn test_missing_influxdb_rejected() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
points:
  - measurement: test
    topic: test
    fields:
      value: "$.payload"
"#;
    let result = load_yaml_config(yaml);
    assert!(result.is_err());
}

// ============================================================================
// LoadConfig Tests
// ============================================================================

#[test]
fn test_load_empty_file() {
    let result = load_yaml_config("");
    assert!(result.is_err());
}

#[test]
fn test_load_invalid_yaml() {
    let result = load_yaml_config("invalid: yaml: content:");
    assert!(result.is_err());
}

// ============================================================================
// Environment Variable Tests
//
// These use `parse_config_with_env` with an explicit variable map instead of
// mutating the process environment, which is unsound while tests run in
// parallel threads.
// ============================================================================

fn parse_with_env(yaml: &str, vars: &[(&str, &str)]) -> Result<Config, ConfigError> {
    let vars: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    parse_config_with_env(yaml, |name| vars.get(name).cloned())
}

#[test]
fn test_env_var_substitution() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: ${SINQTT_TEST_TOKEN}
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = parse_with_env(yaml, &[("SINQTT_TEST_TOKEN", "secret-token-123")]).unwrap();
    assert_eq!(config.influxdb.token, "secret-token-123");
}

#[test]
fn test_env_var_with_default() {
    let yaml = r#"
mqtt:
  host: ${SINQTT_NONEXISTENT_VAR:localhost}
  port: 1883
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = parse_with_env(yaml, &[]).unwrap();
    assert_eq!(config.mqtt.host, "localhost");
}

#[test]
fn test_env_var_with_default_override() {
    let yaml = r#"
mqtt:
  host: ${SINQTT_MQTT_HOST:localhost}
  port: 1883
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = parse_with_env(yaml, &[("SINQTT_MQTT_HOST", "mqtt.example.com")]).unwrap();
    assert_eq!(config.mqtt.host, "mqtt.example.com");
}

#[test]
fn test_env_var_missing_raises_error() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: ${SINQTT_MISSING_TOKEN}
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let result = parse_with_env(yaml, &[]);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("SINQTT_MISSING_TOKEN"));
}

#[test]
fn test_multiple_env_vars_in_string() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
http:
  destination: https://${SINQTT_HTTP_HOST}:${SINQTT_HTTP_PORT}/api
  action: post
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = parse_with_env(
        yaml,
        &[
            ("SINQTT_HTTP_HOST", "api.example.com"),
            ("SINQTT_HTTP_PORT", "443"),
        ],
    )
    .unwrap();
    assert_eq!(
        config.http.unwrap().destination,
        "https://api.example.com:443/api"
    );
}

/// The README example: numbers and booleans from environment variables.
#[test]
fn test_env_var_for_ports_and_booleans() {
    let yaml = r#"
mqtt:
  host: ${SINQTT_MQTT_HOST:localhost}
  port: ${SINQTT_MQTT_PORT:1883}
  username: ${SINQTT_MQTT_USERNAME:}
  password: ${SINQTT_MQTT_PASSWORD:}
influxdb:
  host: ${SINQTT_INFLUXDB_HOST:localhost}
  port: ${SINQTT_INFLUXDB_PORT:8181}
  token: ${SINQTT_INFLUXDB_TOKEN}
  org: ${SINQTT_INFLUXDB_ORG:default}
  bucket: ${SINQTT_INFLUXDB_BUCKET:metrics}
  enable_gzip: ${SINQTT_INFLUXDB_GZIP:false}
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = parse_with_env(
        yaml,
        &[
            ("SINQTT_INFLUXDB_TOKEN", "token"),
            ("SINQTT_MQTT_PORT", "8883"),
            ("SINQTT_INFLUXDB_GZIP", "true"),
        ],
    )
    .unwrap();
    assert_eq!(config.mqtt.port, 8883);
    assert_eq!(config.influxdb.port, 8181);
    assert!(config.influxdb.enable_gzip);
    // Empty defaults mean "not set".
    assert_eq!(config.mqtt.username, None);
    assert_eq!(config.mqtt.password, None);
}

#[test]
fn test_env_var_invalid_port_rejected() {
    let yaml = r#"
mqtt:
  host: localhost
  port: ${SINQTT_MQTT_PORT}
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    assert!(parse_with_env(yaml, &[("SINQTT_MQTT_PORT", "not-a-port")]).is_err());
    assert!(parse_with_env(yaml, &[("SINQTT_MQTT_PORT", "70000")]).is_err());
}

#[test]
fn test_env_var_empty_cafile_disables_tls() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
  cafile: ${SINQTT_MQTT_CAFILE:}
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = parse_with_env(yaml, &[]).unwrap();
    assert!(config.mqtt.cafile.is_none());
}

// ============================================================================
// Validation Tests
// ============================================================================

/// Build a config with one point whose body is `point` (indented YAML).
fn config_with_point(point: &str) -> String {
    format!(
        r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
{point}
"#
    )
}

#[test]
fn test_invalid_field_jsonpath_rejected() {
    let yaml = config_with_point(
        r#"    topic: test/#
    fields:
      value: "$.payload[[["
"#,
    );
    let err = parse_with_env(&yaml, &[]).unwrap_err();
    assert!(matches!(err, ConfigError::InvalidJsonPath(_)), "{err}");
    assert!(err.to_string().contains("field 'value'"), "{err}");
}

#[test]
fn test_invalid_tag_jsonpath_rejected() {
    let yaml = config_with_point(
        r#"    topic: test/#
    fields:
      value: "$.payload"
    tags:
      id: "$.topic[["
"#,
    );
    assert!(matches!(
        parse_with_env(&yaml, &[]),
        Err(ConfigError::InvalidJsonPath(_))
    ));
}

#[test]
fn test_invalid_expression_rejected() {
    let yaml = config_with_point(
        r#"    topic: test/#
    fields:
      value: "= 1 + (("
"#,
    );
    assert!(matches!(
        parse_with_env(&yaml, &[]),
        Err(ConfigError::InvalidExpression(_))
    ));
}

#[test]
fn test_unknown_field_type_rejected() {
    let yaml = config_with_point(
        r#"    topic: test/#
    fields:
      value:
        value: "$.payload"
        type: double
"#,
    );
    let err = parse_with_env(&yaml, &[]).unwrap_err();
    assert!(err.to_string().contains("unknown type 'double'"), "{err}");
}

#[test]
fn test_invalid_topic_filter_rejected() {
    for topic in ["test/#/more", "test/temp+", "test#"] {
        let yaml = config_with_point(&format!(
            r#"    topic: "{topic}"
    fields:
      value: "$.payload"
"#
        ));
        assert!(
            parse_with_env(&yaml, &[]).is_err(),
            "topic filter {topic} should be rejected"
        );
    }
}

#[test]
fn test_invalid_http_action_rejected() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
http:
  destination: https://example.com/hook
  action: options
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let err = parse_with_env(yaml, &[]).unwrap_err();
    assert!(err.to_string().contains("http.action"), "{err}");
}

#[test]
fn test_invalid_http_destination_rejected() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
http:
  destination: not a url
  action: post
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    assert!(parse_with_env(yaml, &[]).is_err());
}

#[test]
fn test_certfile_without_keyfile_rejected() {
    let cert = NamedTempFile::new().unwrap();
    let yaml = format!(
        r#"
mqtt:
  host: localhost
  port: 8883
  cafile: {path}
  certfile: {path}
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#,
        path = cert.path().display()
    );
    let err = parse_with_env(&yaml, &[]).unwrap_err();
    assert!(err.to_string().contains("keyfile"), "{err}");
}

#[test]
fn test_missing_cafile_rejected() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 8883
  cafile: /nonexistent/ca.crt
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    assert!(matches!(
        parse_with_env(yaml, &[]),
        Err(ConfigError::FileNotFound(_))
    ));
}

#[test]
fn test_unknown_key_rejected() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
  hostname: typo
influxdb:
  host: localhost
  token: test-token
  org: test-org
  bucket: test-bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let err = parse_with_env(yaml, &[]).unwrap_err();
    assert!(err.to_string().contains("hostname"), "{err}");
}

#[test]
fn test_load_config_missing_file_names_path() {
    let err = load_config(std::path::Path::new("/nonexistent/sinqtt.yml")).unwrap_err();
    assert!(matches!(err, ConfigError::FileNotFound(_)));
    assert!(err.to_string().contains("/nonexistent/sinqtt.yml"));
}

// ============================================================================
// Field Config Tests
// ============================================================================

#[test]
fn test_field_simple_spec() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    let config = load_yaml_config(yaml).unwrap();
    match &config.points[0].fields.get("value").unwrap() {
        FieldSpec::Simple(s) => assert_eq!(s, "$.payload"),
        _ => panic!("Expected Simple field spec"),
    }
}

#[test]
fn test_field_typed_spec() {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value:
        value: "$.payload.raw"
        type: float
"#;
    let config = load_yaml_config(yaml).unwrap();
    match &config.points[0].fields.get("value").unwrap() {
        FieldSpec::Typed(fc) => {
            assert_eq!(fc.value, "$.payload.raw");
            assert_eq!(fc.field_type, Some("float".to_string()));
        }
        _ => panic!("Expected Typed field spec"),
    }
}

// ============================================================================
// InfluxDB connection settings that can never work
// ============================================================================

fn influxdb_config(host: &str, token: &str) -> Result<Config, ConfigError> {
    let yaml = r#"
mqtt:
  host: localhost
  port: 1883
influxdb:
  host: ${HOST}
  token: ${TOKEN}
  org: org
  bucket: bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
"#;
    parse_config_with_env(yaml, |name| match name {
        "HOST" => Some(host.to_string()),
        "TOKEN" => Some(token.to_string()),
        _ => None,
    })
}

#[test]
fn test_influxdb_token_with_line_break_rejected() {
    // Typical for a token read from a file. The token itself is not shown.
    let result = influxdb_config("localhost", "secret-token\n");
    let Err(ConfigError::Validation(message)) = result else {
        panic!("expected a validation error, got {result:?}");
    };
    assert!(message.contains("influxdb.token"), "{message}");
    assert!(!message.contains("secret-token"), "{message}");
}

#[test]
fn test_influxdb_host_must_form_a_url() {
    // Without a port, the default one of `influxdb.port` is used. A port in the host takes
    // precedence, as in mqtt2influxdb.
    for (host, address) in [
        ("localhost", "http://localhost:8181"),
        ("10.0.0.1", "http://10.0.0.1:8181"),
        ("[::1]", "http://[::1]:8181"),
        ("https://example.com/", "https://example.com:8181"),
        (
            "https://example.com/influx",
            "https://example.com:8181/influx",
        ),
        (
            "https://example.com:8443/influx",
            "https://example.com:8443/influx",
        ),
        ("localhost:8086", "http://localhost:8086"),
        ("http://localhost:80", "http://localhost"),
        ("https://user:secret@example.com:443", "https://example.com"),
    ] {
        let config = influxdb_config(host, "token").expect("valid host");
        assert_eq!(config.influxdb.address(), address, "{host}");
    }
    for host in [
        "my host",
        "::1",
        "ftp://example.com",
        "http://",
        "http://example.com/?db=x",
        "localhost:99999",
    ] {
        let result = influxdb_config(host, "token");
        assert!(
            matches!(result, Err(ConfigError::Validation(_))),
            "{host}: {result:?}"
        );
    }
}

// ============================================================================
// Options and mistakes in points, the broker and HTTP forwarding
// ============================================================================

/// A configuration with the given additional lines.
fn config_with(mqtt: &str, point: &str, rest: &str) -> Result<Config, ConfigError> {
    let yaml = format!(
        r#"
mqtt:
  host: localhost
  port: 1883
{mqtt}
influxdb:
  host: localhost
  token: token
  org: org
  bucket: bucket
points:
  - measurement: test
    topic: test/#
    fields:
      value: "$.payload"
{point}
{rest}
"#
    );
    parse_config_with_env(&yaml, |name| match name {
        "QOS" => Some("2".to_string()),
        _ => None,
    })
}

fn error_of(result: Result<Config, ConfigError>) -> String {
    result.expect_err("an invalid configuration").to_string()
}

#[test]
fn test_qos() {
    let qos = |line: &str| config_with("", line, "").map(|c| c.points[0].qos);
    assert_eq!(qos("").expect("default"), 1);
    assert_eq!(qos("    qos: 0").expect("qos"), 0);
    assert_eq!(qos("    qos: ${QOS}").expect("qos from the environment"), 2);
    let error = error_of(config_with("", "    qos: 3", ""));
    assert!(
        error.contains("points[0].qos") && error.contains("0, 1 or 2"),
        "{error}"
    );
}

#[test]
fn test_timestamp_source() {
    let source = |line: &str| config_with("", line, "").map(|c| c.points[0].timestamp);
    assert_eq!(source("").expect("default"), TimestampSource::Payload);
    assert_eq!(
        source("    timestamp: received").expect("received"),
        TimestampSource::Received
    );
    assert!(source("    timestamp: sent").is_err());
}

#[test]
fn test_client_id_and_retained_messages() {
    let config = config_with("", "", "").expect("default");
    assert_eq!(config.mqtt.client_id, None);
    assert!(!config.mqtt.skip_retained);

    let config = config_with("  client_id: gateway\n  skip_retained: true", "", "").expect("set");
    assert_eq!(config.mqtt.client_id.as_deref(), Some("gateway"));
    assert!(config.mqtt.skip_retained);
}

#[test]
fn test_http_actions_and_format() {
    let http = |lines: &str| {
        config_with(
            "",
            "",
            &format!("http:\n  destination: http://localhost/\n{lines}"),
        )
    };
    for action in ["post", "PUT", "patch", "get", "delete", "Head"] {
        let config = http(&format!("  action: {action}")).expect(action);
        assert_eq!(config.http.map(|h| h.format), Some(HttpFormat::Json));
    }
    let config = http("  action: post\n  format: form").expect("form");
    assert_eq!(config.http.map(|h| h.format), Some(HttpFormat::Form));
    assert!(http("  action: options").is_err());
    assert!(http("  action: post\n  format: xml").is_err());
}

#[test]
fn test_http_destination_is_not_shown() {
    for destination in ["hooks.example.com/SECRET", "ftp://example.com/SECRET"] {
        let http = format!("http:\n  destination: {destination}\n  action: post");
        let error = error_of(config_with("", "", &http));
        assert!(error.contains("http.destination"), "{error}");
        assert!(!error.contains("SECRET"), "{error}");
    }
}

#[test]
fn test_field_mistakes_say_where_and_what() {
    for (field, expected) in [
        ("{value: $.payload, typ: float}", "`typ`"),
        ("{type: float}", "missing field `value`"),
        ("5", "expected a string"),
        ("[a]", "expected a string"),
    ] {
        let error = error_of(config_with("", &format!("      temp: {field}"), ""));
        assert!(
            error.contains("points[0].fields.temp") && error.contains(expected),
            "{field}: {error}"
        );
    }
}

#[test]
fn test_mqtt_host_must_be_only_a_host() {
    let host = |host: &str| influxdb_and_mqtt_host(host);
    for valid in [
        "localhost",
        "10.0.0.1",
        "::1",
        "fe80::1",
        "broker.example.com",
    ] {
        assert!(host(valid).is_ok(), "{valid}");
    }
    for invalid in ["mqtt://broker", "broker:1883", "broker/path", "my broker"] {
        let error = error_of(host(invalid));
        assert!(error.contains("mqtt.host"), "{error}");
    }
}

fn influxdb_and_mqtt_host(host: &str) -> Result<Config, ConfigError> {
    let yaml = r#"
mqtt: {host: "${HOST}", port: 1883}
influxdb: {host: localhost, token: token, org: org, bucket: bucket}
points:
  - {measurement: test, topic: test, fields: {value: $.payload}}
"#;
    parse_config_with_env(yaml, |_| Some(host.to_string()))
}

#[test]
fn test_schedule_that_never_occurs_rejected() {
    let error = error_of(config_with("", "    schedule: '0 0 31 2 *'", ""));
    assert!(error.contains("never occurs"), "{error}");
    // A schedule for a year that is over does not stop the bridge.
    assert!(config_with("", "    schedule: '0 0 12 1 1 * 2020'", "").is_ok());
    assert!(config_with("", "    schedule: '0 0 29 2 *'", "").is_ok());
}

#[test]
fn test_shared_subscriptions() {
    let topic = |topic: &str| {
        let yaml = r#"
mqtt: {host: localhost, port: 1883}
influxdb: {host: localhost, token: token, org: org, bucket: bucket}
points:
  - {measurement: test, topic: "${TOPIC}", fields: {value: $.payload}}
"#;
        parse_config_with_env(yaml, |_| Some(topic.to_string()))
    };
    assert!(topic("$share/group/sensors/+").is_ok());
    for invalid in [
        "$share",
        "$share/group",
        "$share/group/",
        "$share//a",
        "$share/+/a",
    ] {
        let error = error_of(topic(invalid));
        assert!(error.contains("shared subscription"), "{invalid}: {error}");
    }
}

#[test]
fn test_jsonpath_that_starts_with_a_bracket_is_checked() {
    assert!(config_with("", "      x: \"$['payload']['x']\"", "").is_ok());
    let error = error_of(config_with("", "      x: \"$['payload'\"", ""));
    assert!(error.contains("JSONPath"), "{error}");
}

/// Write a new self-signed certificate and its key to files.
fn certificate_files() -> (NamedTempFile, NamedTempFile) {
    let certified = rcgen::generate_simple_self_signed(["localhost".to_string()]).unwrap();
    let mut cert = NamedTempFile::new().unwrap();
    cert.write_all(certified.cert.pem().as_bytes()).unwrap();
    let mut key = NamedTempFile::new().unwrap();
    key.write_all(certified.signing_key.serialize_pem().as_bytes())
        .unwrap();
    (cert, key)
}

#[test]
fn test_tls_files_are_loaded() {
    let (cert, key) = certificate_files();
    let (cert, key) = (cert.path().display(), key.path().display());
    let tls = |lines: String| config_with(&lines, "", "");

    let config = tls(format!("  cafile: '{cert}'")).expect("CA certificate");
    assert!(config.mqtt.uses_tls());
    // Without `cafile`, the server is checked with the system's CA certificates.
    let config = tls(format!("  certfile: '{cert}'\n  keyfile: '{key}'")).expect("client only");
    assert!(config.mqtt.uses_tls());
    tls(format!(
        "  cafile: '{cert}'\n  certfile: '{cert}'\n  keyfile: '{key}'"
    ))
    .expect("both");

    // The files exist, but do not hold what they should.
    let error = error_of(tls(format!("  cafile: '{key}'")));
    assert!(error.contains("no valid CA certificate"), "{error}");
    let error = error_of(tls(format!("  certfile: '{cert}'\n  keyfile: '{cert}'")));
    assert!(error.contains("private key"), "{error}");
}

// ============================================================================
// Numbers and reserved names
// ============================================================================

#[test]
fn test_numbers_setting() {
    let config = |numbers: &str| {
        let influxdb = format!("host: h, token: t, org: o, bucket: b{numbers}");
        load_yaml_config(&format!(
            "mqtt: {{host: h, port: 1883}}\ninfluxdb: {{{influxdb}}}\npoints:\n  - {{measurement: m, topic: t, fields: {{v: $.payload}}}}\n"
        ))
        .map(|config| config.influxdb.numbers)
    };
    assert_eq!(config("").expect("valid"), NumberType::Auto);
    assert_eq!(config(", numbers: auto").expect("valid"), NumberType::Auto);
    assert_eq!(
        config(", numbers: float").expect("valid"),
        NumberType::Float
    );
    let error = config(", numbers: decimal").expect_err("unknown value");
    assert!(error.to_string().contains("influxdb.numbers"), "{error}");
}

#[test]
fn test_names_that_influxdb_does_not_accept() {
    let config = |fields: &str, tags: &str| {
        load_yaml_config(&format!(
            "mqtt: {{host: h, port: 1883}}\ninfluxdb: {{host: h, token: t, org: o, bucket: b}}\npoints:\n  - {{measurement: m, topic: t, fields: {{{fields}}}, tags: {{{tags}}}}}\n"
        ))
        .map(|_| ())
        .map_err(|e| e.to_string())
    };
    let error = config("v: $.payload", "time: x").expect_err("never stored");
    assert!(error.contains("points[0] (m): InfluxDB does not accept a tag called 'time'"));
    let error = config("time: $.payload", "").expect_err("never stored");
    assert!(error.contains("InfluxDB does not accept a field called 'time'"));
    // InfluxDB 2 stores something for these, so they are only reported.
    assert_eq!(config("time: $.payload.t, v: $.payload.v", ""), Ok(()));
    assert_eq!(config("id: $.payload.id", "id: '$.topic[0]'"), Ok(()));
}
