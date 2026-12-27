//! sinqtt - MQTT to `InfluxDB` v3 bridge with flexible JSONPath transformation.
//!
//! sinqtt is a program. This library holds its parts so that they can be tested, and its
//! interface is not stable: **it can change in any release**, including minor ones. Semantic
//! versioning of the crate applies to the program and its configuration. To use the library,
//! depend on an exact version (`sinqtt = "=1.4.0"`).

pub mod bridge;
pub mod cli;
pub mod config;
pub mod error;
pub mod expr;
mod tls;

pub use config::{Config, load_config};
pub use error::{ConfigError, ExpressionError, SinqttError};
