//! sinqtt - MQTT to `InfluxDB` v3 bridge with flexible JSONPath transformation.

pub mod bridge;
pub mod cli;
pub mod config;
pub mod error;
pub mod expr;

pub use config::{Config, load_config};
pub use error::{ConfigError, ExpressionError, SinqttError};
