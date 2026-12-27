//! Batched, non-blocking writes to `InfluxDB`.
//!
//! Message processing pushes line protocol into a [`WriteBuffer`] and never waits for
//! `InfluxDB`. The [`BatchWriter`] runs one task for each bucket, which sends everything
//! buffered for it in one request, so points arriving while a write is in flight go out
//! together in the next one. A bucket whose writes fail does not hold up the others.

use super::influxdb::{InfluxDBWriter, REQUEST_TIMEOUT, WriteApi, WriteError};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Most lines sent in one write request.
pub const MAX_BATCH_LINES: usize = 5_000;
/// Most bytes of line protocol sent in one write request, unless a single line is longer.
/// `InfluxDB` 3 accepts 10 MB by default.
pub const MAX_BATCH_BYTES: usize = 5_000_000;
/// Most lines held while `InfluxDB` is slow or unavailable. Beyond this, the
/// oldest lines are dropped so that MQTT processing never stalls.
pub const MAX_BUFFERED_LINES: usize = 100_000;
/// Most memory for the lines held, in bytes. A message can be as large as 1 MiB, so a
/// limit on lines alone would allow gigabytes.
pub const MAX_BUFFERED_BYTES: usize = 50_000_000;

/// Memory a buffered line takes in addition to its text.
const LINE_OVERHEAD: usize = 64;

const RETRY_INITIAL_DELAY: Duration = Duration::from_secs(1);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
/// How often to log an error that has not changed.
const REPEAT_LOG_AFTER: Duration = Duration::from_secs(10 * 60);
/// How long to try again at shutdown while `InfluxDB` is unavailable, for example because
/// it restarts too. Docker kills a container 10 seconds after asking it to stop.
const SHUTDOWN_RETRY: Duration = Duration::from_secs(8);
/// Most rejected halves of one batch to split again in the search for the wrong lines.
const MAX_SPLITS: usize = 100;

/// A line of line protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    /// Position in the order in which the lines of all buckets were pushed.
    number: u64,
    text: String,
}

impl Line {
    fn size(&self) -> usize {
        self.text.len() + LINE_OVERHEAD
    }
}

impl AsRef<str> for Line {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

#[derive(Debug, Default)]
struct BucketQueue {
    lines: VecDeque<Line>,
    /// Wakes the task that writes the bucket.
    notify: Arc<Notify>,
}

#[derive(Debug, Default)]
struct BufferState {
    buckets: BTreeMap<String, BucketQueue>,
    pushed: u64,
    lines: usize,
    bytes: usize,
    dropped: u64,
    closed: bool,
}

impl BufferState {
    /// Drop the oldest lines of all buckets until the buffer is within its limits.
    fn enforce_limits(&mut self, max_lines: usize, max_bytes: usize) {
        while self.lines > max_lines || (self.bytes > max_bytes && self.lines > 1) {
            let oldest = self
                .buckets
                .values_mut()
                .filter(|queue| !queue.lines.is_empty())
                .min_by_key(|queue| queue.lines.front().map(|line| line.number));
            let Some(line) = oldest.and_then(|queue| queue.lines.pop_front()) else {
                break;
            };
            self.lines -= 1;
            self.bytes -= line.size();
            self.dropped += 1;
        }
    }
}

/// Bounded queues of line protocol waiting to be written, one for each bucket.
#[derive(Debug)]
pub struct WriteBuffer {
    state: Mutex<BufferState>,
    /// Wakes the [`BatchWriter`] when there is a new bucket, and when the buffer is closed.
    notify: Notify,
    max_lines: usize,
    max_bytes: usize,
}

impl WriteBuffer {
    /// Create a buffer holding at most `max_lines` lines (at least one) that take at most
    /// `max_bytes` of memory (unless a single line takes more).
    #[must_use]
    pub fn new(max_lines: usize, max_bytes: usize) -> Self {
        Self {
            state: Mutex::new(BufferState::default()),
            notify: Notify::new(),
            max_lines: max_lines.max(1),
            max_bytes,
        }
    }

    fn lock(&self) -> MutexGuard<'_, BufferState> {
        // The state stays consistent even if a holder panicked.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue a line for `bucket`. If the buffer is full, the oldest lines are dropped.
    pub fn push(&self, bucket: &str, text: String) {
        let mut state = self.lock();
        let line = Line {
            number: state.pushed,
            text,
        };
        state.pushed += 1;
        state.lines += 1;
        state.bytes += line.size();
        if let Some(queue) = state.buckets.get_mut(bucket) {
            queue.lines.push_back(line);
            queue.notify.notify_one();
        } else {
            let queue = BucketQueue {
                lines: VecDeque::from([line]),
                notify: Arc::default(),
            };
            state.buckets.insert(bucket.to_string(), queue);
            self.notify.notify_one();
        }
        state.enforce_limits(self.max_lines, self.max_bytes);
    }

    /// Mark the buffer closed: the writer sends what is left and stops.
    pub fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        for queue in state.buckets.values() {
            queue.notify.notify_one();
        }
        self.notify.notify_one();
    }

    /// Number of lines waiting to be written.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().lines
    }

    /// Whether no lines are waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The buckets used so far and how to wait for their lines, and whether the buffer is
    /// closed.
    fn buckets(&self) -> (Vec<(String, Arc<Notify>)>, bool) {
        let state = self.lock();
        let buckets = state
            .buckets
            .iter()
            .map(|(bucket, queue)| (bucket.clone(), Arc::clone(&queue.notify)))
            .collect();
        (buckets, state.closed)
    }

    /// Take the oldest lines of a bucket: at most `max_lines` with at most `max_bytes` of
    /// text, but always one if there is any. Also returns whether the buffer is closed.
    fn take(&self, bucket: &str, max_lines: usize, max_bytes: usize) -> (Vec<Line>, bool) {
        let mut guard = self.lock();
        let state = &mut *guard;
        let mut taken = Vec::new();
        if let Some(queue) = state.buckets.get_mut(bucket) {
            let mut bytes = 0;
            let count = queue
                .lines
                .iter()
                .take(max_lines)
                .take_while(|line| {
                    bytes += line.text.len() + 1;
                    bytes <= max_bytes
                })
                .count()
                .max(1)
                .min(queue.lines.len());
            taken = queue.lines.drain(..count).collect();
        }
        state.lines -= taken.len();
        state.bytes -= taken.iter().map(Line::size).sum::<usize>();
        (taken, state.closed)
    }

    /// Return lines that could not be written to the front of their bucket's queue.
    fn put_back(&self, bucket: &str, lines: VecDeque<Line>) {
        let mut guard = self.lock();
        let state = &mut *guard;
        let queue = state.buckets.entry(bucket.to_string()).or_default();
        for line in lines.into_iter().rev() {
            state.lines += 1;
            state.bytes += line.size();
            queue.lines.push_front(line);
        }
        state.enforce_limits(self.max_lines, self.max_bytes);
    }

    /// Return a line that could not be written to the end of its bucket's queue.
    fn put_last(&self, bucket: &str, line: Line) {
        let mut guard = self.lock();
        let state = &mut *guard;
        state.lines += 1;
        state.bytes += line.size();
        let queue = state.buckets.entry(bucket.to_string()).or_default();
        queue.lines.push_back(line);
        state.enforce_limits(self.max_lines, self.max_bytes);
    }

    /// Number of lines dropped since the last call because the buffer was full.
    fn take_dropped(&self) -> u64 {
        std::mem::take(&mut self.lock().dropped)
    }
}

/// Sends buffered lines to `InfluxDB`.
pub struct BatchWriter {
    writer: Arc<InfluxDBWriter>,
    buffer: Arc<WriteBuffer>,
    shutdown_retry: Duration,
}

impl BatchWriter {
    /// Create a writer for `buffer`.
    #[must_use]
    pub fn new(writer: InfluxDBWriter, buffer: Arc<WriteBuffer>) -> Self {
        Self {
            writer: Arc::new(writer),
            buffer,
            shutdown_retry: SHUTDOWN_RETRY,
        }
    }

    /// Set how long to try again at shutdown while `InfluxDB` is unavailable.
    #[must_use]
    pub const fn shutdown_retry(mut self, time: Duration) -> Self {
        self.shutdown_retry = time;
        self
    }

    /// Write batches until the buffer is closed and empty.
    ///
    /// Lines that could not be written stay in the buffer and are sent again with a
    /// back-off until `shutdown` is cancelled. After that, a bucket has a few seconds, and
    /// its lines are given up at once if `InfluxDB` refuses them, for example because of a
    /// wrong token.
    pub async fn run(self, shutdown: CancellationToken) {
        // Dropping this, when the caller gives up waiting, stops the tasks.
        let mut tasks = JoinSet::new();
        let mut started = BTreeSet::new();
        loop {
            let (buckets, closed) = self.buffer.buckets();
            for (bucket, notify) in buckets {
                if started.insert(bucket.clone()) {
                    let writer = BucketWriter {
                        bucket,
                        notify,
                        writer: Arc::clone(&self.writer),
                        buffer: Arc::clone(&self.buffer),
                        shutdown: shutdown.clone(),
                        shutdown_retry: self.shutdown_retry,
                        give_up_at: None,
                        max_lines: MAX_BATCH_LINES,
                        max_bytes: MAX_BATCH_BYTES,
                        delay: RETRY_INITIAL_DELAY,
                        outage: None,
                    };
                    tasks.spawn(writer.run());
                }
            }
            if closed {
                break;
            }
            // A new bucket between `buckets` and here leaves a permit, so it is not missed.
            self.buffer.notify.notified().await;
        }
        while let Some(result) = tasks.join_next().await {
            if let Err(e) = result {
                error!("Writing to a bucket failed: {e}");
            }
        }
        debug!("InfluxDB writer stopped");
    }
}

/// The error that currently keeps a bucket from being written.
struct Outage {
    message: String,
    logged_at: Instant,
}

/// Writes the lines of one bucket.
struct BucketWriter {
    bucket: String,
    notify: Arc<Notify>,
    writer: Arc<InfluxDBWriter>,
    buffer: Arc<WriteBuffer>,
    shutdown: CancellationToken,
    shutdown_retry: Duration,
    /// Set at the first failure during shutdown.
    give_up_at: Option<Instant>,
    /// Most lines to send in the next request. Halved when a request fails that could
    /// have been too large to finish in time, and raised again when writes are quick.
    max_lines: usize,
    /// Most bytes to send in the next request, lowered when the server refuses the size.
    max_bytes: usize,
    /// How long to wait after the next failure.
    delay: Duration,
    outage: Option<Outage>,
}

impl BucketWriter {
    async fn run(mut self) {
        loop {
            let (lines, closed) = self
                .buffer
                .take(&self.bucket, self.max_lines, self.max_bytes);
            let dropped = self.buffer.take_dropped();
            if dropped > 0 {
                warn!("Write buffer full: dropped the {dropped} oldest points");
            }
            if lines.is_empty() {
                if closed {
                    break;
                }
                // A push between `take` and here leaves a permit, so it is not missed.
                self.notify.notified().await;
                continue;
            }
            self.write(lines).await;
        }
    }

    /// Write a batch. Only lines that `InfluxDB` calls wrong are dropped. If it cannot be
    /// written now, the lines go back to the buffer.
    ///
    /// `InfluxDB` 2 stores nothing if it cannot parse a line. The lines it names are left
    /// out. If it names none, the batch is split in halves until the wrong ones are
    /// isolated. With either API, a batch too large for one request is split until it fits.
    async fn write(&mut self, lines: Vec<Line>) {
        let total = lines.len();
        let mut rejected = 0;
        let mut reason = None;
        let mut splits = 0;
        let mut chunks = vec![lines];
        while let Some(mut chunk) = chunks.pop() {
            let started = Instant::now();
            let error = match self.writer.send_lines(&self.bucket, &chunk).await {
                Ok(()) => {
                    self.succeeded(chunk.len(), started.elapsed());
                    continue;
                }
                Err(error) => error,
            };
            match error {
                WriteError::TooLarge(message) if chunk.len() > 1 => {
                    debug!("{message}; splitting {} points", chunk.len());
                    // The server's limit does not change, so the next batches keep to it.
                    self.max_bytes =
                        chunk.iter().map(|line| line.text.len() + 1).sum::<usize>() / 2;
                    split(chunk, &mut chunks);
                }
                WriteError::Rejected { message, named, .. } if !named.is_empty() => {
                    rejected += named.len();
                    reason.get_or_insert(message);
                    let mut named = named.into_iter().peekable();
                    let mut index = 0;
                    chunk.retain(|line| {
                        let wrong = named.next_if_eq(&index).is_some();
                        index += 1;
                        if wrong {
                            debug!("Dropped line: {}", line.text);
                        }
                        !wrong
                    });
                    if !chunk.is_empty() {
                        chunks.push(chunk);
                    }
                }
                // The v3 API stores the valid lines of a batch itself.
                WriteError::Rejected {
                    message,
                    api: WriteApi::V2,
                    ..
                } if chunk.len() > 1 && splits < MAX_SPLITS => {
                    debug!("{message}; splitting {} points", chunk.len());
                    splits += 1;
                    split(chunk, &mut chunks);
                }
                WriteError::Rejected { message, .. } | WriteError::TooLarge(message) => {
                    rejected += chunk.len();
                    reason.get_or_insert(message);
                    for line in &chunk {
                        debug!("Dropped line: {}", line.text);
                    }
                }
                WriteError::Unavailable {
                    message,
                    try_smaller,
                } => {
                    let failed = chunk.len();
                    chunks.push(chunk);
                    self.put_back(chunks, try_smaller && failed == 1);
                    if try_smaller {
                        self.max_lines = (failed / 2).max(1);
                    }
                    self.back_off(message, false, try_smaller && failed > 1)
                        .await;
                    break;
                }
                WriteError::Refused(message) => {
                    chunks.push(chunk);
                    self.put_back(chunks, false);
                    self.back_off(message, true, false).await;
                    break;
                }
            }
        }
        if let Some(reason) = reason {
            error!("Dropped {rejected} of {total} points: {reason}");
        }
    }

    /// Return the chunks of a batch that were not written to the buffer.
    ///
    /// A single line that the server failed on goes to the end of the queue, in case the
    /// line itself is the problem.
    fn put_back(&self, chunks: Vec<Vec<Line>>, single_line_failed: bool) {
        let mut lines: VecDeque<Line> = chunks.into_iter().rev().flatten().collect();
        if single_line_failed && let Some(line) = lines.pop_front() {
            self.buffer.put_back(&self.bucket, lines);
            self.buffer.put_last(&self.bucket, line);
        } else {
            self.buffer.put_back(&self.bucket, lines);
        }
    }

    fn succeeded(&mut self, count: usize, took: Duration) {
        debug!(
            "Wrote {count} points to bucket '{}' in {} ms",
            self.bucket,
            took.as_millis()
        );
        if self.outage.take().is_some() {
            info!(
                "InfluxDB accepts writes to bucket '{}' again, {} points are waiting",
                self.bucket,
                self.buffer.len()
            );
        }
        self.delay = RETRY_INITIAL_DELAY;
        // Twice as much would come close to the timeout after a slow request.
        if count >= self.max_lines && took < REQUEST_TIMEOUT / 3 {
            self.max_lines = (self.max_lines * 2).min(MAX_BATCH_LINES);
        }
    }

    /// Log why the last request did not succeed, and wait before the next attempt.
    ///
    /// During shutdown, the next attempt comes soon, or at once if it is `smaller`. The
    /// lines of the bucket are given up if they are `refused` or the time is over.
    async fn back_off(&mut self, message: String, refused: bool, smaller: bool) {
        if self.shutdown.is_cancelled() {
            let now = Instant::now();
            let first = self.give_up_at.is_none();
            let give_up_at = *self.give_up_at.get_or_insert(now + self.shutdown_retry);
            if refused || now + RETRY_INITIAL_DELAY > give_up_at {
                let (lost, _) = self.buffer.take(&self.bucket, usize::MAX, usize::MAX);
                error!(
                    "Lost {} points of bucket '{}' at shutdown: {message}",
                    lost.len(),
                    self.bucket
                );
                return;
            }
            if first {
                warn!(
                    "InfluxDB unavailable at shutdown: {message}; trying again for up to {} s",
                    self.shutdown_retry.as_secs()
                );
            }
            if !smaller {
                tokio::time::sleep(RETRY_INITIAL_DELAY).await;
            }
            return;
        }

        // Logged once and not for every attempt, except as a reminder.
        let news = self.outage.as_ref().is_none_or(|outage| {
            outage.message != message || outage.logged_at.elapsed() >= REPEAT_LOG_AFTER
        });
        if news {
            let waiting = self.buffer.len();
            if refused {
                error!("InfluxDB error: {message}; keeping {waiting} points and trying again");
            } else {
                warn!("InfluxDB unavailable: {message}; keeping {waiting} points and trying again");
            }
            self.outage = Some(Outage {
                message,
                logged_at: Instant::now(),
            });
        } else {
            debug!("{message}; trying again in {} s", self.delay.as_secs());
        }

        tokio::select! {
            () = tokio::time::sleep(self.delay) => {}
            () = self.shutdown.cancelled() => {}
        }
        self.delay = (self.delay * 2).min(RETRY_MAX_DELAY);
    }
}

/// Split a chunk in halves and put them on the stack, so that the first one is next.
fn split(mut chunk: Vec<Line>, chunks: &mut Vec<Vec<Line>>) {
    let second = chunk.split_off(chunk.len() / 2);
    chunks.push(second);
    chunks.push(chunk);
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_LIMIT: usize = usize::MAX;

    fn texts(lines: &[Line]) -> Vec<&str> {
        lines.iter().map(|line| line.text.as_str()).collect()
    }

    #[test]
    fn test_buffer_keeps_buckets_apart() {
        let buffer = WriteBuffer::new(10, NO_LIMIT);
        buffer.push("a", "m v=1".to_string());
        buffer.push("b", "m v=2".to_string());
        buffer.push("a", "m v=3".to_string());
        assert_eq!(buffer.len(), 3);

        let (lines, closed) = buffer.take("a", 5, NO_LIMIT);
        assert_eq!(texts(&lines), ["m v=1", "m v=3"]);
        assert!(!closed);
        assert_eq!(buffer.len(), 1);
        assert!(buffer.take("c", 5, NO_LIMIT).0.is_empty());
    }

    #[test]
    fn test_take_limits_lines_and_bytes() {
        let buffer = WriteBuffer::new(10, NO_LIMIT);
        for i in 1..=6 {
            buffer.push("a", format!("m v={i}"));
        }
        assert_eq!(buffer.take("a", 2, NO_LIMIT).0.len(), 2);
        // Each line has 5 bytes and a line break.
        assert_eq!(buffer.take("a", 5, 17).0.len(), 2);
        // A line over the limit is still sent, on its own.
        assert_eq!(buffer.take("a", 5, 1).0.len(), 1);
        assert_eq!(buffer.take("a", 5, 1).0.len(), 1);
        assert!(buffer.is_empty());
    }

    #[test]
    fn test_buffer_drops_oldest_lines_of_all_buckets() {
        let buffer = WriteBuffer::new(2, NO_LIMIT);
        buffer.push("b", "m v=1".to_string());
        buffer.push("a", "m v=2".to_string());
        buffer.push("a", "m v=3".to_string());
        buffer.push("a", "m v=4".to_string());
        assert!(buffer.take("b", 9, NO_LIMIT).0.is_empty());
        assert_eq!(texts(&buffer.take("a", 9, NO_LIMIT).0), ["m v=3", "m v=4"]);
        assert_eq!(buffer.take_dropped(), 2);
        // The drop count is reported once.
        assert_eq!(buffer.take_dropped(), 0);
    }

    #[test]
    fn test_buffer_limits_memory() {
        let line = "x".repeat(1000);
        let size = line.len() + LINE_OVERHEAD;
        let buffer = WriteBuffer::new(1000, 3 * size);
        for _ in 0..5 {
            buffer.push("a", line.clone());
        }
        assert_eq!(buffer.len(), 3);
        assert_eq!(buffer.take_dropped(), 2);
        // A single line is kept even if it is over the limit.
        buffer.push("a", "y".repeat(10 * size));
        assert_eq!(buffer.len(), 1);
        assert!(buffer.take("a", 9, NO_LIMIT).0[0].text.starts_with('y'));
        assert_eq!(buffer.lock().bytes, 0);
    }

    #[test]
    fn test_put_back_keeps_the_order_and_the_limits() {
        let buffer = WriteBuffer::new(4, NO_LIMIT);
        for i in 1..=4 {
            buffer.push("a", format!("m v={i}"));
        }
        let (lines, _) = buffer.take("a", 2, NO_LIMIT);
        buffer.push("a", "m v=5".to_string());
        buffer.put_back("a", lines.into());
        // Five lines for four places: the oldest one is dropped.
        assert_eq!(
            texts(&buffer.take("a", 9, NO_LIMIT).0),
            ["m v=2", "m v=3", "m v=4", "m v=5"]
        );
        assert_eq!(buffer.take_dropped(), 1);
    }

    #[test]
    fn test_buffer_close() {
        let buffer = WriteBuffer::new(10, NO_LIMIT);
        buffer.push("a", "m v=1".to_string());
        buffer.close();
        let (lines, closed) = buffer.take("a", 10, NO_LIMIT);
        assert_eq!(lines.len(), 1);
        assert!(closed);
        assert!(buffer.is_empty());
    }
}
