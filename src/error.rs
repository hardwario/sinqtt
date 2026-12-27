//! Error types for sinqtt.

use thiserror::Error;

/// Format an error followed by its sources, such as
/// `error sending request: client error (Connect): Connection refused`.
///
/// A source whose text the message already contains is skipped.
#[must_use]
pub fn error_chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

/// Top-level error type for sinqtt.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum SinqttError {
    #[error("Configuration error: {0}")]
    Config(#[from] ConfigError),

    #[error("MQTT error: {0}")]
    Mqtt(#[from] rumqttc::ClientError),

    #[error("MQTT connection error: {0}")]
    Connection(Box<rumqttc::ConnectionError>),

    #[error("TLS error: {0}")]
    Tls(String),

    /// The server did not answer like an `InfluxDB` that accepts the write, for example
    /// because of a wrong token or address. The data itself can be right.
    #[error("InfluxDB error: {0}")]
    InfluxDb(String),

    /// `InfluxDB` could not be reached or is temporarily unavailable; worth retrying.
    #[error("InfluxDB unavailable: {0}")]
    InfluxDbUnavailable(String),

    /// `InfluxDB` rejected the data itself (HTTP 400 or 422), for example a
    /// field type conflict.
    #[error("InfluxDB rejected data: {0}")]
    InfluxDbRejected(String),

    /// The write request was larger than `InfluxDB`, or a proxy in front of
    /// it, accepts (HTTP 413). Smaller requests can succeed.
    #[error("InfluxDB write request too large: {0}")]
    InfluxDbTooLarge(String),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("HTTP forward error: {0}")]
    HttpForward(String),

    #[error("Expression error: {0}")]
    Expression(#[from] ExpressionError),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<rumqttc::ConnectionError> for SinqttError {
    fn from(err: rumqttc::ConnectionError) -> Self {
        SinqttError::Connection(Box::new(err))
    }
}

/// Configuration parsing and validation errors.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum ConfigError {
    #[error("YAML parse error: {0}")]
    YamlParse(String),

    #[error("Invalid configuration: {0}")]
    Schema(#[from] serde_json::Error),

    #[error("Environment variable '{0}' is not set")]
    MissingEnvVar(String),

    #[error("Invalid cron format: {0}")]
    InvalidCron(String),

    #[error("Invalid JSONPath: {0}")]
    InvalidJsonPath(String),

    #[error("Invalid expression: {0}")]
    InvalidExpression(String),

    #[error("Validation error: {0}")]
    Validation(String),

    #[error("File not found: {0}")]
    FileNotFound(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<serde_saphyr::Error> for ConfigError {
    fn from(err: serde_saphyr::Error) -> Self {
        ConfigError::YamlParse(err.to_string())
    }
}

/// Expression parsing and evaluation errors.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum ExpressionError {
    #[error("Invalid expression: {0}")]
    Parse(String),

    #[error("Evaluation error: {0}")]
    Evaluation(String),

    #[error("Missing variable: {0}")]
    MissingVariable(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Error)]
    #[error("outer")]
    struct Outer(#[source] Inner);

    #[derive(Debug, Error)]
    #[error("inner")]
    struct Inner;

    #[test]
    fn test_error_chain_appends_sources() {
        assert_eq!(error_chain(&Outer(Inner)), "outer: inner");
    }

    #[test]
    fn test_error_chain_skips_repeated_text() {
        let error = SinqttError::Expression(ExpressionError::Evaluation("division".into()));
        let text = error_chain(&error);
        assert_eq!(text, error.to_string());
    }
}
