# AGENTS.md

Guidance for AI coding agents and contributors working on sinqtt. User documentation is in
[README.md](README.md), and the release history is in [CHANGELOG.md](CHANGELOG.md).

## Project

sinqtt is an MQTT to InfluxDB bridge written in Rust: a binary (`src/main.rs`) on top of a
library crate (`src/lib.rs`). Its configuration format follows the Python
[mqtt2influxdb](https://github.com/hardwario/bch-mqtt2influxdb). Keep configurations
compatible; any deliberate behaviour change must be listed in CHANGELOG.md.

Data flow: MQTT event loop (`bridge/mqtt.rs`) → channel → processing task (`main.rs`,
`bridge/processor.rs`) → `WriteBuffer` → `BatchWriter` (`bridge/batch.rs`) → InfluxDB
(`bridge/influxdb.rs`). HTTP forwarding (`bridge/http.rs`) runs in its own task, fed by a
bounded queue from the processing task.

## Layout

| Path | Contents |
|------|----------|
| `src/main.rs` | CLI entry point, logging, signals, daemon retry, wiring of the pipeline |
| `src/cli.rs` | Command-line arguments (clap) |
| `src/config/types.rs` | Configuration structs and lenient deserializers (ports and booleans from strings) |
| `src/config/loader.rs` | YAML loading and `${VAR}` / `${VAR:default}` expansion |
| `src/config/validation.rs` | All configuration checks (also run by `--test`), cron parsing |
| `src/bridge/mqtt.rs` | MQTT connection, TLS, reconnection, unique receive timestamps |
| `src/bridge/processor.rs` | Payload parsing, type conversion, topic and schedule matching, `CompiledPoint` (building points) |
| `src/bridge/spec.rs` | Value specs (literal, JSONPath, expression) parsed once; simple JSONPaths read directly |
| `src/bridge/influxdb.rs` | Points, line protocol escaping, v3/v2 write API, error classification |
| `src/bridge/batch.rs` | Write buffer, batching, retries, splitting rejected v2 batches |
| `src/bridge/http.rs` | HTTP forwarding, in its own task |
| `src/expr/` | Expression language (`parser.rs`, `evaluator.rs`) |
| `src/error.rs` | Error types (`SinqttError`, `ConfigError`, `ExpressionError`) and `error_chain` |
| `tests/` | Integration tests, fixtures and `stress_test.sh` |
| `bench/telegraf/` | Benchmark against Telegraf: same pipeline, memory, CPU and burst throughput |
| `examples/quickstart/` | Docker Compose example with Mosquitto and InfluxDB 3 Core, shown in README.md |
| `Dockerfile`, `.github/workflows/docker.yml` | Docker image packaging the Linux release binaries |

## Commands

```bash
cargo build
cargo test
cargo clippy --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
cargo audit
cargo run -- -c tests/fixtures/sample-config.yml --test
```

CI runs formatting, Clippy, tests on Linux, macOS and Windows, `cargo audit`, and cross
builds for `aarch64-unknown-linux-gnu` and `armv7-unknown-linux-gnueabihf`
(`cross build --release --target <target>`). All of them must pass before merging.

## Code rules

- Never call `unwrap()` outside tests; Clippy denies it. Propagate errors with `?`. Use
  `expect("why this cannot fail")` only for real invariants, such as a constant regex. In
  tests, prefer `expect` with a message as well.
- Handle every error: return it as `SinqttError` or `ConfigError` (defined with `thiserror`),
  or log it with context. Do not ignore errors silently; if a `let _ =` is really intended,
  add a comment saying why.
- `unsafe` code is forbidden by a lint.
- Log with `tracing`. Logs go to stderr. Format errors that have sources with
  `error_chain(&e)`, so that the root cause, such as "Connection refused", is included.
- Never parse a JSONPath, an expression or a schedule for each message: `CompiledPoint`
  parses them once when the bridge starts. Parsing per message tripled the CPU time.
- Never make the MQTT event loop or the processing task wait for InfluxDB or the HTTP
  destination. Processing pushes lines into `WriteBuffer`, and `BatchWriter` writes them in
  the background; HTTP forwards go through `ForwardQueue` to the forwarder's task.
- New configuration options need validation in `config/validation.rs`, tests in
  `tests/config_tests.rs`, and documentation in README.md.
- Keep `cargo fmt` and `cargo clippy -- -D warnings` clean. Comments explain why, not what.

## Behaviour that must not regress

Each of these is covered by tests and fixed a real bug:

- Every MQTT message gets a distinct, increasing timestamp (`UniqueClock`). InfluxDB keeps only
  one point per series and timestamp, so equal timestamps overwrite data.
- Line protocol escaping includes `\n`, `\r` and `\t`, which prevents injecting points
  through tag values. Trailing backslashes are removed and backslashes before an escaped
  character are doubled; otherwise a value such as `x\` swallows the next tag.
- Writes use `/api/v3/write_lp` and switch to `/api/v2/write` on HTTP 404 or 405, and on
  HTTP 200, which InfluxDB 2 sends with the page of its web interface.
  Connection errors, 429 and 5xx are retried (`InfluxDbUnavailable`). Responses 400 and 422
  mean rejected data (`InfluxDbRejected`); with the v2 API, the batch is split to isolate
  the bad lines. Response 413 (`InfluxDbTooLarge`) splits the batch with either API. Other
  errors drop the batch and are logged. The buffer holds at most `MAX_BUFFERED_LINES` and
  drops the oldest lines beyond that.
- The InfluxDB client follows only redirects 307 and 308. The others turn the write into a
  GET, and the page that answers it would pass for a stored write.
- A token that cannot be sent in an HTTP header is a configuration error, not an outage to
  retry.
- Cron schedules use standard weekdays (0 and 7 are Sunday), local time, and require both
  the day of month and the weekday to match when both are restricted.
- Expressions use `f64` arithmetic: `/` is true division, `^` is right-associative, and
  `-2 ^ 2` is `-4`. `log(x)` is the natural logarithm, as in mqtt2influxdb.
- `${VAR}` is expanded in values only, never in keys, and expanded values are not expanded
  again.

## Dependencies

- Keep everything on the latest stable versions: `rust-version` in Cargo.toml is the current
  stable Rust, crates are at their latest releases (`cargo update`, `cargo outdated`), and
  GitHub Actions use their latest major versions. Dependabot opens weekly update PRs.
- `cargo audit` must pass. An advisory may be ignored only in `.cargo/audit.toml`, with a
  comment explaining why it does not affect sinqtt.
- The project is MIT-licensed: use maintained crates with permissive licences (MIT,
  Apache-2.0, BSD). Do not add copyleft dependencies such as GPL or AGPL.
- Before using a library API, check the documentation for the version in Cargo.lock (docs.rs,
  or a documentation tool such as the Context7 MCP server) rather than relying on memory.

## Testing

- Unit tests live next to the code in `#[cfg(test)]` modules; integration tests are in
  `tests/`. Add tests for new behaviour, and a regression test for every bug fix.
- `tests/influxdb_writer_tests.rs` runs a small mock HTTP server for testing the InfluxDB
  writer (API selection, partial writes, retries, batching) without a real InfluxDB.
- After changes to message processing, compare the CPU per message with
  `bench/telegraf/cpu.sh` (instructions retired, before and after, in the same session); see
  `bench/telegraf/README.md`. It needs macOS, Mosquitto, InfluxDB 3 Core and Telegraf.
- For end-to-end checks, run Mosquitto and InfluxDB 3 Core locally, start sinqtt with
  `tests/fixtures/stress-test-config.yml` (settings come from environment variables such as
  `INFLUXDB_TOKEN`), and run `tests/stress_test.sh`. InfluxDB 3 Core allows at most five
  databases, and each write takes about a second because of its write-ahead log.

## Commits, pull requests and releases

- Use Conventional Commits (`feat:`, `fix:`, `docs:`, `test:`, `refactor:`, `build:`, `ci:`,
  `chore:`). Work on a branch and open a pull request to `main`.
- Document user-visible changes in README.md and in CHANGELOG.md
  ([Keep a Changelog](https://keepachangelog.com/en/1.1.0/) format).
- To release: set the version in Cargo.toml (Cargo.lock follows), add a
  `## [x.y.z] - YYYY-MM-DD` section to CHANGELOG.md, merge, then push the tag `vx.y.z`. The
  release workflow checks that the tag matches Cargo.toml and that the changelog section
  exists, builds the binaries for six platforms, publishes the release with the
  changelog section as its notes, and then publishes the Docker image
  `ghcr.io/hardwario/sinqtt` and the crate on crates.io (trusted publishing, no token). Run
  `docker.yml` by hand to publish the image of an earlier tag.
- Never commit secrets. Configuration files and fixtures take tokens and passwords from
  environment variables (`${INFLUXDB_TOKEN}`).
- Do not commit tool-specific agent files (for example `CLAUDE.md`, `.claude/`, `.cursor/`).
  This file is the shared instructions for all agents.
