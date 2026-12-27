//! sinqtt - MQTT to `InfluxDB` v3 bridge with flexible JSONPath transformation.

use clap::Parser;
use sinqtt::bridge::{
    BatchWriter, CompiledPoint, ForwardQueue, HttpForwarder, InfluxDBWriter, MAX_BUFFERED_BYTES,
    MAX_BUFFERED_LINES, MessageProcessor, MqttHandler, MqttMessage, ParsedMessage, ReceiveClock,
    SubscriptionPlan, WriteBuffer, forward_queue,
};
use sinqtt::cli::Args;
use sinqtt::error::{SinqttError, error_chain};
use sinqtt::{Config, load_config};
use std::cell::Cell;
use std::io::IsTerminal;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

/// Delay between attempts in `--daemon` mode.
const DAEMON_RETRY_DELAY: Duration = Duration::from_secs(30);
/// How long to keep processing and writing queued data after the MQTT
/// connection has ended.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Number of received MQTT messages queued for processing. Processing keeps up with MQTT, so
/// this is only for bursts. Each message can take 1 MiB of memory.
const QUEUE_CAPACITY: usize = 64;
/// Number and total size of HTTP forwards queued while the destination is slow.
const HTTP_QUEUE_CAPACITY: usize = 10_000;
const HTTP_QUEUE_BYTES: usize = 10_000_000;

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    init_logging(args.debug);

    info!("Loading configuration from: {}", args.config.display());
    let config = match load_config(&args.config) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("Error: {}", error_chain(&SinqttError::from(e)));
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
        config.mqtt.uses_tls()
    );
    info!("InfluxDB: {}", config.influxdb.address());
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
                eprintln!("Error: {}", error_chain(&e));
                return ExitCode::FAILURE;
            }
            Err(e) => {
                error!("Error: {}", error_chain(&e));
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
    let plan = SubscriptionPlan::new(config.points.iter().map(|p| (p.topic.as_str(), p.qos)));
    if plan.connections().len() > 1 {
        info!(
            "Some topic filters overlap: using {} MQTT connections, so that no message is stored twice",
            plan.connections().len()
        );
    }
    let clock = ReceiveClock::default();
    let mqtt = (0..plan.connections().len())
        .map(|connection| MqttHandler::new(&config.mqtt, &plan, connection, clock.clone()))
        .collect::<Result<Vec<_>, _>>()?;

    let buffer = Arc::new(WriteBuffer::new(MAX_BUFFERED_LINES, MAX_BUFFERED_BYTES));
    let writer = BatchWriter::new(InfluxDBWriter::new(&config.influxdb)?, Arc::clone(&buffer));
    let forwarder = config.http.as_ref().map(HttpForwarder::new).transpose()?;
    if forwarder.is_some() {
        info!("HTTP forwarding enabled");
    }
    let format = config
        .http
        .as_ref()
        .map(|http| http.format)
        .unwrap_or_default();
    let (forwards, forward_rx) = forward_queue(format, HTTP_QUEUE_CAPACITY, HTTP_QUEUE_BYTES);
    let forwards = forwarder.is_some().then_some(forwards);
    let pipeline = Pipeline::new(config, &plan, Arc::clone(&buffer), forwards);

    let (tx, mut rx) = mpsc::channel::<MqttMessage>(QUEUE_CAPACITY);
    let processing = tokio::spawn(async move {
        // Runs until all MQTT handlers drop the sender, then drains the queue.
        while let Some(msg) = rx.recv().await {
            pipeline.process_message(&msg);
        }
    });
    let writing = tokio::spawn(writer.run(cancel.clone()));
    let forwarding = tokio::spawn(async move {
        // Runs until the pipeline drops the sender, then drains the queue.
        if let Some(forwarder) = forwarder {
            forwarder.run(forward_rx).await;
        }
    });
    let abort_processing = processing.abort_handle();
    let abort_writing = writing.abort_handle();
    let abort_forwarding = forwarding.abort_handle();

    info!("Bridge started, waiting for messages...");
    let result = run_connections(mqtt, tx, &cancel).await;

    let drain = async {
        if let Err(e) = processing.await {
            error!("Message processor failed: {e}");
        }
        buffer.close();
        let (writing, forwarding) = tokio::join!(writing, forwarding);
        if let Err(e) = writing {
            error!("InfluxDB writer failed: {e}");
        }
        if let Err(e) = forwarding {
            error!("HTTP forwarder failed: {e}");
        }
    };
    if tokio::time::timeout(DRAIN_TIMEOUT, drain).await.is_err() {
        let seconds = DRAIN_TIMEOUT.as_secs();
        if !abort_writing.is_finished() {
            warn!(
                "Timed out after {seconds} s; the batch being written and {} queued points may be lost",
                buffer.len()
            );
        }
        if !abort_forwarding.is_finished() {
            warn!("Timed out after {seconds} s; the remaining HTTP forwards were not sent");
        }
        abort_processing.abort();
        abort_writing.abort();
        abort_forwarding.abort();
    }

    result
}

/// Run all MQTT connections until they are cancelled. If one of them cannot be established,
/// the others end too and the error is returned.
async fn run_connections(
    handlers: Vec<MqttHandler>,
    tx: mpsc::Sender<MqttMessage>,
    cancel: &CancellationToken,
) -> Result<(), SinqttError> {
    let stop = cancel.child_token();
    let mut connections = JoinSet::new();
    for handler in handlers {
        connections.spawn(handler.run(tx.clone(), stop.clone()));
    }
    drop(tx);

    let mut result = Ok(());
    while let Some(finished) = connections.join_next().await {
        stop.cancel();
        match finished {
            Ok(Err(e)) if result.is_ok() => result = Err(e),
            Ok(_) => {}
            Err(e) => error!("MQTT handler failed: {e}"),
        }
    }
    result
}

/// Turns MQTT messages into `InfluxDB` writes and HTTP forwards.
struct Pipeline {
    processor: MessageProcessor,
    buffer: Arc<WriteBuffer>,
    default_bucket: String,
    /// Set if HTTP forwarding is configured.
    http: Option<ForwardQueue>,
    /// The configured points, with their specs parsed once here rather than
    /// for every message, and the connection that receives their messages.
    points: Vec<(usize, CompiledPoint)>,
    /// Set until a message shows that a kept session has subscriptions which are not in
    /// the configuration.
    trusts_session: Cell<bool>,
}

impl Pipeline {
    fn new(
        config: &Config,
        plan: &SubscriptionPlan,
        buffer: Arc<WriteBuffer>,
        http: Option<ForwardQueue>,
    ) -> Self {
        Self {
            processor: MessageProcessor::new(config.base64decode.clone()),
            buffer,
            default_bucket: config.influxdb.bucket.clone(),
            http,
            points: config
                .points
                .iter()
                .filter_map(|point| {
                    // The plan was made from the same points, so none is left out.
                    let connection = plan.connection_for(&point.topic)?;
                    let compiled =
                        CompiledPoint::new(point.clone()).numbers(config.influxdb.numbers);
                    Some((connection, compiled))
                })
                .collect(),
            // Without a client id, every session is new.
            trusts_session: Cell::new(config.mqtt.client_id.is_some()),
        }
    }

    /// Queue the points and HTTP forwards of a message. Never waits for
    /// `InfluxDB` or the HTTP destination.
    fn process_message(&self, msg: &MqttMessage) {
        debug!("Processing message on topic: {}", msg.topic);

        let subscribed: Vec<&CompiledPoint> = self
            .points
            .iter()
            // If filters overlap, the other connection has its own copy of the message.
            .filter(|(connection, _)| *connection == msg.connection)
            .map(|(_, point)| point)
            .filter(|point| {
                self.processor
                    .topic_matches(&point.config().topic, &msg.topic)
            })
            .collect();
        if subscribed.is_empty() && self.trusts_session.replace(false) {
            warn!(
                "Ignoring messages on topic {}, which no point uses. The broker still has subscriptions from an earlier configuration, and could deliver messages twice because of them. Use a new client_id, or remove the session in the broker",
                msg.topic
            );
        }
        let matching: Vec<&CompiledPoint> = subscribed
            .into_iter()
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

        let parsed = self
            .processor
            .parse(&msg.topic, &msg.payload, msg.qos, msg.retain);
        for point in matching {
            self.process_point(point, &parsed, msg.received_at);
        }
    }

    fn process_point(
        &self,
        compiled: &CompiledPoint,
        parsed: &ParsedMessage,
        received_at: jiff::Timestamp,
    ) {
        let Some(point) = compiled.build(parsed) else {
            return;
        };
        let time = compiled.timestamp(parsed, received_at);
        let line = point.timestamp_from(time).to_line_protocol();
        debug!("Queued for InfluxDB: {line}");
        let bucket = compiled
            .config()
            .bucket
            .as_deref()
            .unwrap_or(&self.default_bucket);
        self.buffer.push(bucket, line);

        if let Some(http) = &self.http {
            let content = compiled.build_http_content(parsed);
            if !content.is_empty() {
                http.push(&content);
            }
        }
    }
}
