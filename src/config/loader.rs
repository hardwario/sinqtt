//! Configuration loader with environment variable expansion.

use super::types::Config;
use super::validation::validate_config;
use crate::error::ConfigError;
use regex::Regex;
use serde_json::Value;
use std::path::Path;
use std::sync::LazyLock;

/// Matches `${VAR}` and `${VAR:default}`.
static ENV_VAR_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    // The pattern is a constant covered by unit tests, so this cannot fail.
    Regex::new(r"\$\{([^}:]+)(?::([^}]*))?\}").expect("ENV_VAR_REGEX is a valid pattern")
});

/// Load and validate configuration from a YAML file.
///
/// `${VAR}` and `${VAR:default}` in string values are replaced with
/// environment variables.
///
/// # Errors
///
/// Returns an error if the file cannot be read, is not valid YAML, references
/// an unset environment variable without a default, or fails validation.
pub fn load_config(path: &Path) -> Result<Config, ConfigError> {
    let content = std::fs::read_to_string(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ConfigError::FileNotFound(path.display().to_string()),
        _ => ConfigError::Io(e),
    })?;
    parse_config(&content)
}

/// Parse and validate configuration from YAML text, expanding environment
/// variables from the process environment.
///
/// # Errors
///
/// See [`load_config`].
pub fn parse_config(yaml: &str) -> Result<Config, ConfigError> {
    parse_config_with_env(yaml, |name| std::env::var(name).ok())
}

/// Parse and validate configuration from YAML text, resolving `${VAR}`
/// references with `lookup` instead of the process environment.
///
/// # Errors
///
/// See [`load_config`].
pub fn parse_config_with_env<F>(yaml: &str, lookup: F) -> Result<Config, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    if yaml.trim().is_empty() {
        return Err(ConfigError::Validation("Empty configuration file".into()));
    }

    let value: Value = serde_saphyr::from_str(yaml)?;
    let expanded = expand_env_vars_recursive(value, &lookup)?;
    let config: Config = serde_path_to_error::deserialize(expanded).map_err(|e| {
        // The path says where the mistake is, such as `points[2].fields.temperature`.
        let message = match e.path().to_string() {
            path if path == "." => e.inner().to_string(),
            path => format!("{path}: {}", e.inner()),
        };
        <serde_json::Error as serde::de::Error>::custom(message)
    })?;

    validate_config(&config)?;

    Ok(config)
}

/// Recursively expand environment variables in all string values (not keys).
fn expand_env_vars_recursive<F>(value: Value, lookup: &F) -> Result<Value, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    match value {
        Value::String(s) => Ok(Value::String(expand_env_vars(&s, lookup)?)),
        Value::Object(map) => map
            .into_iter()
            .map(|(k, v)| Ok((k, expand_env_vars_recursive(v, lookup)?)))
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map(Value::Object),
        Value::Array(items) => items
            .into_iter()
            .map(|v| expand_env_vars_recursive(v, lookup))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        other => Ok(other),
    }
}

/// Expand `${VAR}` and `${VAR:default}` references in a string.
///
/// Substituted values are inserted verbatim and never expanded again.
fn expand_env_vars<F>(input: &str, lookup: &F) -> Result<String, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut result = String::with_capacity(input.len());
    let mut last_end = 0;

    for cap in ENV_VAR_REGEX.captures_iter(input) {
        // Groups 0 and 1 always exist for a successful match.
        let (Some(full_match), Some(name)) = (cap.get(0), cap.get(1)) else {
            continue;
        };
        let name = name.as_str().trim();

        let value = match (lookup(name), cap.get(2)) {
            (Some(value), _) => value,
            (None, Some(default)) => default.as_str().to_string(),
            (None, None) => return Err(ConfigError::MissingEnvVar(name.to_string())),
        };

        result.push_str(&input[last_end..full_match.start()]);
        result.push_str(&value);
        last_end = full_match.end();
    }

    result.push_str(&input[last_end..]);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn test_expand_env_vars_simple() {
        let result = expand_env_vars("${TEST_VAR}", &env(&[("TEST_VAR", "test_value")]));
        assert_eq!(result.ok().as_deref(), Some("test_value"));
    }

    #[test]
    fn test_expand_env_vars_with_default() {
        let result = expand_env_vars("${NONEXISTENT_VAR:default_value}", &env(&[]));
        assert_eq!(result.ok().as_deref(), Some("default_value"));
    }

    #[test]
    fn test_expand_env_vars_empty_default() {
        let result = expand_env_vars("${NONEXISTENT_VAR:}", &env(&[]));
        assert_eq!(result.ok().as_deref(), Some(""));
    }

    #[test]
    fn test_expand_env_vars_missing() {
        let result = expand_env_vars("${MISSING_VAR}", &env(&[]));
        assert!(matches!(result, Err(ConfigError::MissingEnvVar(name)) if name == "MISSING_VAR"));
    }

    #[test]
    fn test_expand_env_vars_multiple_and_surrounding_text() {
        let lookup = env(&[("HOST", "example.com"), ("PORT", "443")]);
        let result = expand_env_vars("https://${HOST}:${PORT}/api", &lookup);
        assert_eq!(result.ok().as_deref(), Some("https://example.com:443/api"));
    }

    #[test]
    fn test_expand_env_vars_value_is_not_expanded_again() {
        // A value that itself looks like a reference must be inserted verbatim.
        let lookup = env(&[("A", "${B}"), ("B", "secret")]);
        let result = expand_env_vars("${A}-${B}", &lookup);
        assert_eq!(result.ok().as_deref(), Some("${B}-secret"));
    }

    #[test]
    fn test_expand_env_vars_without_references() {
        let result = expand_env_vars("plain $.payload text", &env(&[]));
        assert_eq!(result.ok().as_deref(), Some("plain $.payload text"));
    }
}
