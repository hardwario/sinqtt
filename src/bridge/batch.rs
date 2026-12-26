//! Batched, non-blocking writes to `InfluxDB`.
//!
//! Message processing pushes line protocol into a [`WriteBuffer`] and never
//! waits for `InfluxDB`. A single [`BatchWriter`] task sends everything buffered
//! in one request per bucket, so points arriving while a write is in flight
//! go out together in the next one.

use super::influxdb::{InfluxDBWriter, WriteApi};
use crate::error::SinqttError;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Most lines sent in one write request.
pub const MAX_BATCH_LINES: usize = 5_000;
/// Most lines held while `InfluxDB` is slow or unavailable. Beyond this, the
/// oldest lines are dropped so that MQTT processing never stalls.
pub const MAX_BUFFERED_LINES: usize = 100_000;

const RETRY_INITIAL_DELAY: Duration = Duration::from_secs(1);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(30);

/// A line of line protocol and the bucket it goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BufferedLine {
    bucket: String,
    line: String,
}

#[derive(Debug, Default)]
struct BufferState {
    lines: VecDeque<BufferedLine>,
    dropped: u64,
    closed: bool,
}

/// A batch taken from the buffer.
#[derive(Debug, Default)]
struct Batch {
    lines: Vec<BufferedLine>,
    /// Lines dropped because the buffer was full since the last batch.
    dropped: u64,
    /// The buffer is closed and nothing more will be pushed.
    closed: bool,
}

/// Bounded queue of line protocol waiting to be written.
#[derive(Debug)]
pub struct WriteBuffer {
    state: Mutex<BufferState>,
    notify: Notify,
    capacity: usize,
}

impl WriteBuffer {
    /// Create a buffer holding at most `capacity` lines (at least one).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(BufferState::default()),
            notify: Notify::new(),
            capacity: capacity.max(1),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BufferState> {
        // The state stays consistent even if a holder panicked.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue a line for `bucket`. If the buffer is full, the oldest line is dropped.
    pub fn push(&self, bucket: &str, line: String) {
        {
            let mut state = self.lock();
            if state.lines.len() >= self.capacity {
                state.lines.pop_front();
                state.dropped += 1;
            }
            state.lines.push_back(BufferedLine {
                bucket: bucket.to_string(),
                line,
            });
        }
        self.notify.notify_one();
    }

    /// Mark the buffer closed: the writer sends what is left and stops.
    pub fn close(&self) {
        self.lock().closed = true;
        self.notify.notify_one();
    }

    /// Number of lines waiting to be written.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().lines.len()
    }

    /// Whether no lines are waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().lines.is_empty()
    }

    fn take_batch(&self, max: usize) -> Batch {
        let mut state = self.lock();
        let count = state.lines.len().min(max);
        Batch {
            lines: state.lines.drain(..count).collect(),
            dropped: std::mem::take(&mut state.dropped),
            closed: state.closed,
        }
    }
}

/// Sends buffered lines to `InfluxDB`.
pub struct BatchWriter {
    writer: InfluxDBWriter,
    buffer: Arc<WriteBuffer>,
}

impl BatchWriter {
    /// Create a writer for `buffer`.
    #[must_use]
    pub fn new(writer: InfluxDBWriter, buffer: Arc<WriteBuffer>) -> Self {
        Self { writer, buffer }
    }

    /// Write batches until the buffer is closed and empty.
    ///
    /// Retryable failures are retried with backoff until `shutdown` is
    /// cancelled; after that, each batch gets one more attempt.
    pub async fn run(self, shutdown: CancellationToken) {
        let mut first_write = true;
        loop {
            let batch = self.buffer.take_batch(MAX_BATCH_LINES);
            if batch.dropped > 0 {
                warn!(
                    "Write buffer full ({MAX_BUFFERED_LINES} points): dropped the {} oldest",
                    batch.dropped
                );
            }
            if batch.lines.is_empty() {
                if batch.closed {
                    break;
                }
                // A push between take_batch and here leaves a permit, so it is not missed.
                self.buffer.notify.notified().await;
                continue;
            }

            for (bucket, lines) in group_by_bucket(batch.lines) {
                let written = self.write_bucket(&bucket, lines, &shutdown).await;
                if first_write && written > 0 {
                    first_write = false;
                    let api = match self.writer.api() {
                        WriteApi::V3 => "/api/v3/write_lp",
                        WriteApi::V2 => "/api/v2/write",
                    };
                    info!("Writing to InfluxDB using {api}");
                }
            }
        }
        debug!("InfluxDB writer stopped");
    }

    /// Write `lines` to `bucket`, returning how many were accepted.
    ///
    /// The v2 API rejects a whole request for one bad line, so on 400/422 the
    /// batch is split in halves until the bad lines are isolated. With either
    /// API, a batch too large for one request (413) is split until it fits.
    async fn write_bucket(
        &self,
        bucket: &str,
        lines: Vec<String>,
        shutdown: &CancellationToken,
    ) -> usize {
        let mut written = 0;
        let mut chunks = vec![lines];
        while let Some(mut chunk) = chunks.pop() {
            let started = Instant::now();
            match self.write_with_retry(bucket, &chunk, shutdown).await {
                Ok(()) => {
                    debug!(
                        "Wrote {} points to bucket '{bucket}' in {} ms",
                        chunk.len(),
                        started.elapsed().as_millis()
                    );
                    written += chunk.len();
                }
                Err(e) if chunk.len() > 1 && self.can_split(&e) => {
                    debug!("{e}; splitting {} points", chunk.len());
                    let second = chunk.split_off(chunk.len() / 2);
                    chunks.push(second);
                    chunks.push(chunk);
                }
                Err(e) => {
                    if chunk.len() == 1 {
                        error!("Dropped point: {e}");
                        debug!("Dropped line: {}", chunk.join(""));
                    } else {
                        error!("Dropped {} points: {e}", chunk.len());
                    }
                }
            }
        }
        written
    }

    /// Whether writing the two halves of a batch separately can succeed.
    fn can_split(&self, error: &SinqttError) -> bool {
        match error {
            SinqttError::InfluxDbTooLarge(_) => true,
            // The v3 API stores the valid lines of a batch itself.
            SinqttError::InfluxDbRejected(_) => self.writer.api() == WriteApi::V2,
            _ => false,
        }
    }

    async fn write_with_retry(
        &self,
        bucket: &str,
        lines: &[String],
        shutdown: &CancellationToken,
    ) -> Result<(), SinqttError> {
        let mut delay = RETRY_INITIAL_DELAY;
        loop {
            match self.writer.write_lines(bucket, lines).await {
                Err(SinqttError::InfluxDbUnavailable(e)) if !shutdown.is_cancelled() => {
                    warn!(
                        "{e}; retrying {} points in {} s ({} more waiting)",
                        lines.len(),
                        delay.as_secs(),
                        self.buffer.len()
                    );
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = shutdown.cancelled() => {}
                    }
                    delay = (delay * 2).min(RETRY_MAX_DELAY);
                }
                result => return result,
            }
        }
    }
}

/// Group lines by bucket, keeping their order within each bucket.
fn group_by_bucket(lines: Vec<BufferedLine>) -> BTreeMap<String, Vec<String>> {
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for BufferedLine { bucket, line } in lines {
        groups.entry(bucket).or_default().push(line);
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_buffer_push_and_take() {
        let buffer = WriteBuffer::new(10);
        buffer.push("a", "m v=1".to_string());
        buffer.push("b", "m v=2".to_string());
        buffer.push("a", "m v=3".to_string());
        assert_eq!(buffer.len(), 3);

        let batch = buffer.take_batch(2);
        assert_eq!(batch.lines.len(), 2);
        assert_eq!(batch.lines[0].line, "m v=1");
        assert_eq!(batch.dropped, 0);
        assert!(!batch.closed);
        assert_eq!(buffer.len(), 1);
    }

    #[test]
    fn test_buffer_drops_oldest_when_full() {
        let buffer = WriteBuffer::new(2);
        for i in 1..=5 {
            buffer.push("a", format!("m v={i}"));
        }
        let batch = buffer.take_batch(10);
        let lines: Vec<&str> = batch.lines.iter().map(|l| l.line.as_str()).collect();
        assert_eq!(lines, ["m v=4", "m v=5"]);
        assert_eq!(batch.dropped, 3);
        // The drop count is reported once.
        assert_eq!(buffer.take_batch(10).dropped, 0);
    }

    #[test]
    fn test_buffer_close() {
        let buffer = WriteBuffer::new(10);
        buffer.push("a", "m v=1".to_string());
        buffer.close();
        let batch = buffer.take_batch(10);
        assert_eq!(batch.lines.len(), 1);
        assert!(batch.closed);
        assert!(buffer.is_empty());
    }

    #[test]
    fn test_group_by_bucket_keeps_order() {
        let line = |bucket: &str, line: &str| BufferedLine {
            bucket: bucket.to_string(),
            line: line.to_string(),
        };
        let groups = group_by_bucket(vec![line("b", "1"), line("a", "2"), line("b", "3")]);
        assert_eq!(groups["a"], ["2"]);
        assert_eq!(groups["b"], ["1", "3"]);
    }
}
