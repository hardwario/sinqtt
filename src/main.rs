//! sinqtt - MQTT to `InfluxDB` v3 bridge with flexible JSONPath transformation.

use clap::Parser;
use sinqtt::bridge::{
    BatchWriter, CompiledPoint, HttpForwarder, InfluxDBWriter, MAX_BUFFERED_LINES,
    MessageProcessor, MqttHandler, MqttMessage, ParsedMessage, WriteBuffer,
};
use sinqtt::cli::Args;
use sinqtt::error::{SinqttError, error_chain};
use sinqtt::{Config, load_config};
use std::collections::BTreeSet;
use std::io::IsTerminal;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

/// Delay between attempts in `--daemon` mode.
const DAEMON_RETRY_DELAY: Duration = Duration::from_secs(30);
/// How long to keep processing and writing queued data after the MQTT
/// connection has ended.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Number of received MQTT messages queued for processing.
const QUEUE_CAPACITY: usize = 1_000;

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    init_logging(args.debug);

    info!("Loading configuration from: {}", args.config.display());
    let config = match load_config(&args.config) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("Error: {}", SinqttError::from(e));
            return ExitCode::FAILURE;
        }
    };

    if args.test {
        println!("Configuration file is valid.");
        return ExitCode::SUCCESS;
    }

    info!("Configuration loaded successfully");
    info!(
        "MQTT broker: {}:{} (TLS: {})",
        config.mqtt.host,
        config.mqtt.port,
        config.mqtt.cafile.is_some()
    );
    info!(
        "InfluxDB: {}:{}",
        config.influxdb.host, config.influxdb.port
    );
    info!("Points configured: {}", config.points.len());

    let cancel = CancellationToken::new();
    tokio::spawn({
        let cancel = cancel.clone();
        async move {
            shutdown_signal().await;
            info!("Shutdown signal received, stopping...");
            cancel.cancel();
        }
    });

    loop {
        match run_bridge(&config, cancel.clone()).await {
            Ok(()) => return ExitCode::SUCCESS,
            Err(_) if cancel.is_cancelled() => return ExitCode::SUCCESS,
            Err(e) if !args.daemon => {
                eprintln!("Error: {e}");
                return ExitCode::FAILURE;
            }
            Err(e) => {
                error!("Error: {e}");
                info!("Retrying in {} seconds...", DAEMON_RETRY_DELAY.as_secs());
                tokio::select! {
                    () = tokio::time::sleep(DAEMON_RETRY_DELAY) => {}
                    () = cancel.cancelled() => return ExitCode::SUCCESS,
                }
            }
        }
    }
}

/// Configure logging to stderr.
///
/// `RUST_LOG` takes precedence; otherwise the level is `info`, or `debug` for
/// sinqtt itself with `--debug`.
fn init_logging(debug: bool) {
    let default_filter = if debug { "info,sinqtt=debug" } else { "info" };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
}

/// Wait for a shutdown signal (Ctrl+C, or SIGTERM on Unix).
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            error!("Cannot listen for Ctrl+C: {e}");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(e) => {
                error!("Cannot listen for SIGTERM: {e}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

/// Connect to MQTT and process messages until cancelled or the connection fails.
async fn run_bridge(config: &Config, cancel: CancellationToken) -> Result<(), SinqttError> {
    // Unique topic filters, sorted for deterministic subscription order.
    let topics: Vec<String> = config
        .points
        .iter()
        .map(|p| p.topic.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    info!("Subscribing to {} unique topics", topics.len());

    let mqtt = MqttHandler::new(&config.mqtt, topics)?;
    let buffer = Arc::new(WriteBuffer::new(MAX_BUFFERED_LINES));
    let writer = BatchWriter::new(InfluxDBWriter::new(&config.influxdb)?, Arc::clone(&buffer));
    let pipeline = Pipeline::new(config, Arc::clone(&buffer))?;

    let (tx, mut rx) = mpsc::channel::<MqttMessage>(QUEUE_CAPACITY);
    let processing = tokio::spawn(async move {
        // Runs until the MQTT handler drops the sender, then drains the queue.
        while let Some(msg) = rx.recv().await {
            pipeline.process_message(&msg).await;
        }
    });
    let writing = tokio::spawn(writer.run(cancel.clone()));
    let abort_processing = processing.abort_handle();
    let abort_writing = writing.abort_handle();

    info!("Bridge started, waiting for messages...");
    let result = mqtt.run(tx, cancel).await;

    let drain = async {
        if let Err(e) = processing.await {
            error!("Message processor failed: {e}");
        }
        buffer.close();
        if let Err(e) = writing.await {
            error!("InfluxDB writer failed: {e}");
        }
    };
    if tokio::time::timeout(DRAIN_TIMEOUT, drain).await.is_err() {
        abort_processing.abort();
        abort_writing.abort();
        warn!(
            "Timed out after {} s; {} queued points were not written",
            DRAIN_TIMEOUT.as_secs(),
            buffer.len()
        );
    }

    result
}

/// Turns MQTT messages into `InfluxDB` writes and HTTP forwards.
struct Pipeline {
    processor: MessageProcessor,
    buffer: Arc<WriteBuffer>,
    default_bucket: String,
    http: Option<HttpForwarder>,
    /// The configured points, with their specs parsed once here rather than
    /// for every message.
    points: Vec<CompiledPoint>,
}

impl Pipeline {
    fn new(config: &Config, buffer: Arc<WriteBuffer>) -> Result<Self, SinqttError> {
        let http = config.http.as_ref().map(HttpForwarder::new).transpose()?;
        if http.is_some() {
            info!("HTTP forwarding enabled");
        }
        Ok(Self {
            processor: MessageProcessor::new(config.base64decode.clone()),
            buffer,
            default_bucket: config.influxdb.bucket.clone(),
            http,
            points: config
                .points
                .iter()
                .cloned()
                .map(CompiledPoint::new)
                .collect(),
        })
    }

    async fn process_message(&self, msg: &MqttMessage) {
        debug!("Processing message on topic: {}", msg.topic);

        let matching: Vec<&CompiledPoint> = self
            .points
            .iter()
            .filter(|point| {
                self.processor
                    .topic_matches(&point.config().topic, &msg.topic)
            })
            .filter(|point| {
                let matches = point.schedule_matches();
                if !matches {
                    debug!(
                        "Skipping {} due to schedule {}",
                        msg.topic,
                        point.config().schedule.as_deref().unwrap_or_default()
                    );
                }
                matches
            })
            .collect();
        if matching.is_empty() {
            return;
        }

        let parsed = match self
            .processor
            .parse_message(&msg.topic, &msg.payload, msg.qos)
        {
            Ok(parsed) => parsed,
            Err(e) => {
                warn!("Failed to parse message on {}: {}", msg.topic, e);
                return;
            }
        };

        for point in matching {
            self.process_point(point, &parsed, msg.received_at).await;
        }
    }

    async fn process_point(
        &self,
        compiled: &CompiledPoint,
        parsed: &ParsedMessage,
        received_at: jiff::Timestamp,
    ) {
        let Some(point) = compiled.build(parsed) else {
            return;
        };
        let line = point.timestamp_from(received_at).to_line_protocol();
        debug!("Queued for InfluxDB: {line}");
        let bucket = compiled
            .config()
            .bucket
            .as_deref()
            .unwrap_or(&self.default_bucket);
        self.buffer.push(bucket, line);

        // HTTP forwarding does not wait for, or depend on, the InfluxDB write.
        if let Some(forwarder) = &self.http
            && let Some(content) = compiled.build_http_content(parsed)
            && let Err(e) = forwarder.forward_json(&content).await
        {
            warn!("HTTP forward failed: {}", error_chain(&e));
        }
    }
}
