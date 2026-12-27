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
| `src/tls.rs` | TLS configuration of the MQTT connection |
| `src/bridge/mqtt.rs` | MQTT connection, reconnection, sessions, unique receive timestamps |
| `src/bridge/leftovers.rs` | Removing subscriptions that a persistent session has from an earlier configuration |
| `src/bridge/topics.rs` | Matching topics, and dividing overlapping filters among connections |
| `src/bridge/payload.rs` | Parsing payloads as JSON, tolerating `NaN` and similar values |
| `src/bridge/processor.rs` | Messages, type conversion, schedule matching, `CompiledPoint` (building points) |
| `src/bridge/spec.rs` | Value specs (literal, JSONPath, expression) parsed once; simple JSONPaths read directly |
| `src/bridge/influxdb.rs` | Points, line protocol escaping, v3/v2 write API, error classification |
| `src/bridge/batch.rs` | Write buffer, a writer for each bucket, batch size, retries, splitting rejected v2 batches |
| `src/bridge/http.rs` | HTTP forwarding, in its own task, and its queue |
| `src/expr/` | Expression language (`parser.rs`, `evaluator.rs`) |
| `src/error.rs` | Error types (`SinqttError`, `ConfigError`, `ExpressionError`) and `error_chain` |
| `tests/` | Integration tests, fixtures and `stress_test.sh`; `broker_tests.rs` runs the binary with Mosquitto |
| `bench/telegraf/` | Benchmark against Telegraf: same pipeline, memory, CPU and burst throughput |
| `examples/quickstart/` | Docker Compose example with Mosquitto and InfluxDB 3 Core, shown in README.md |
| `Dockerfile`, `.github/workflows/docker.yml` | Docker image packaging the Linux release binaries |
| `.github/actions/build-linux/`, `.github/scripts/` | Building the Linux binaries for an old glibc; checking the Linux and Windows binaries; choosing image tags |

## Commands

```bash
cargo build
cargo test
cargo test --test broker_tests -- --ignored   # needs mosquitto and mosquitto_pub
cargo clippy --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
cargo audit
cargo run -- -c tests/fixtures/sample-config.yml --test
```

CI runs formatting, Clippy, tests on Linux, macOS and Windows, the tests with a broker on Linux,
`cargo audit`, and builds the three Linux binaries with `cargo zigbuild` for glibc 2.28. All of
them must pass before merging.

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

- Every MQTT message gets a distinct, increasing time of receipt (`ReceiveClock`, shared by all
  connections). InfluxDB keeps only one point per series and timestamp, so equal timestamps
  overwrite data. A valid `timestamp` in the payload takes precedence, unless the point has
  `timestamp: received`.
- Each point is written once for a message, even if topic filters overlap. Brokers may deliver a
  copy for each matching subscription, so `SubscriptionPlan` leaves out covered filters and puts
  partly overlapping ones on separate connections. Each point uses the messages of one connection.
- A message over `MAX_PAYLOAD_SIZE` is skipped, but the connection must survive it: rumqttc ends
  the connection at a packet over its limit, and a retained one would end it again each time.
- Subscribe again after a reconnection only if the broker did not resume the session, because it
  sends all retained messages for each new subscription. A session the broker lost once has no
  subscriptions, even if the next connection resumes it.
- The first subscription in a resumed session also unsubscribes from the other filters of the
  configuration. A subscription from an earlier configuration that overlaps a new one would
  deliver each message twice. `Leftovers` finds the others: a message on an unused topic, or two
  equal ones in a row, removes all filters that match the topic, except the current ones. It gives
  up if the connection ends twice before the broker confirms this.
- rumqttc forgets the packet ids of QoS 2 messages with each connection and takes a repeated PUBREL
  for an error. Without `accept_releases`, a resumed session fails again at each connection.
- A message that the broker repeats is skipped only if it has DUP set and the same packet id and
  content as an earlier one whose acknowledgement may be lost (`Unconfirmed`). DUP alone also
  marks messages that never arrived.
- After an error, rumqttc still holds events that it has read. They are handled at once
  (`handle_remaining`), not after the next connection.
- After DISCONNECT, wait until the broker closes the connection. Closing it with unread data resets
  it, and the broker loses the last acknowledgements.
- Line protocol escaping includes `\n`, `\r` and `\t`, which prevents injecting points
  through tag values. Trailing backslashes are removed and backslashes before an escaped
  character are doubled; otherwise a value such as `x\` swallows the next tag.
- Only HTTP 204 is a successful write. Writes use `/api/v3/write_lp` and switch to
  `/api/v2/write` on HTTP 404 or 405, and on HTTP 200, which InfluxDB 2 sends with the page of its
  web interface. After the first success the API does not change any more.
- Points are dropped only if InfluxDB says that their data is wrong (400 and 422) or a single one
  is too large (413). With any other failure they go back to the buffer: a wrong token, a missing
  bucket or an unknown answer says nothing about the data. Nor does a 400 or 422 of the v3 API
  that does not mention the line protocol: it is about the database, such as their number.
- InfluxDB 2 answers 422 with "partial write" after storing the valid points, and 400 with the
  lines it cannot parse. Otherwise a rejected v2 batch is split, at most `MAX_SPLITS` times.
- A batch that times out or gives a server error is sent again in smaller parts, and a single
  line that keeps failing goes to the end of the queue. Buckets do not wait for each other.
- The buffer holds at most `MAX_BUFFERED_LINES` and `MAX_BUFFERED_BYTES`, and drops the oldest
  lines beyond that.
- HTTP forwarding does not follow a redirect that shows that the destination has moved, if the
  next request would have no body. The values would be lost, and the page that answers would pass
  for a success.
- The InfluxDB client follows only redirects 307 and 308. The others turn the write into a
  GET, and the page that answers it would pass for a stored write.
- A token that cannot be sent in an HTTP header is a configuration error, not an outage to
  retry.
- Cron schedules use standard weekdays (0 and 7 are Sunday), local time, and require both
  the day of month and the weekday to match when both are restricted.
- Expressions use `f64` arithmetic: `/` is true division, `^` is right-associative, and
  `-2 ^ 2` is `-4`. `log(x)` is the natural logarithm, as in mqtt2influxdb.
- The address of the HTTP destination and the passwords in URLs are never logged or shown in
  errors: a webhook address is often the only secret that protects it.
- `NaN`, infinite numbers and broken surrogate pairs in a JSON payload cost only their own value.
- A measurement starting with `#` is refused, because InfluxDB confirms the line but skips it.
- `${VAR}` is expanded in values only, never in keys, and expanded values are not expanded
  again.

## Dependencies

- Keep everything on the latest stable versions: `rust-version` in Cargo.toml is the current
  stable Rust, crates are at their latest releases (`cargo update`, `cargo outdated`), and
  GitHub Actions use their latest major versions. Dependabot opens weekly update PRs.
- Actions are pinned by commit with the version in a comment, and the tools that build the Linux
  binaries by hash in `.github/build-requirements.txt`. Dependabot updates both.
- `cargo audit` must pass. An advisory may be ignored only in `.cargo/audit.toml`, with a
  comment explaining why it does not affect sinqtt.
- The project is MIT-licensed: use maintained crates with permissive licences (MIT,
  Apache-2.0, BSD). Do not add copyleft dependencies such as GPL or AGPL.
- Before using a library API, check the documentation for the version in Cargo.lock (docs.rs,
  or a documentation tool such as the Context7 MCP server) rather than relying on memory.

## Testing

- Unit tests live next to the code in `#[cfg(test)]` modules; integration tests are in
  `tests/`. Add tests for new behaviour, and a regression test for every bug fix.
- `tests/mqtt_tests.rs` has a scripted MQTT broker, which can end the connection at a given packet.
  Use it for everything about sessions and reconnections.
- `tests/common/mod.rs` is a small mock HTTP server. `tests/influxdb_writer_tests.rs` uses it to
  test the InfluxDB writer (API selection, partial writes, retries, batching) without a real
  InfluxDB, and `tests/broker_tests.rs` to test the whole binary with a real Mosquitto.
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
  `## [x.y.z] - YYYY-MM-DD` section to CHANGELOG.md, merge, then push the tag `vx.y.z` for the
  merged commit. The release workflow checks that the tag matches Cargo.toml, that the changelog
  section exists, that the commit is on `main` and that CI passed for it, and builds the binaries
  for six platforms. After an approval (environment `release`), it publishes the release with the
  changelog section as its notes, the Docker image `ghcr.io/hardwario/sinqtt`, and the crate on
  crates.io (trusted publishing, no token).
- Jobs with a token for publishing must not compile anything: build scripts of dependencies
  could read or request it.
- Run `docker.yml` by hand to publish the image of an earlier tag, from 1.4.0. It verifies the
  attestation of the binaries, which older releases do not have. `latest`, the major and the minor
  tag move only to newer releases.
- Releases are immutable: their files and tag cannot be changed any more. `gh release create`
  uploads all files to a draft before it publishes the release. To correct a release, make a new
  version.
- Never commit secrets. Configuration files and fixtures take tokens and passwords from
  environment variables (`${INFLUXDB_TOKEN}`).
- Do not commit tool-specific agent files (for example `CLAUDE.md`, `.claude/`, `.cursor/`).
  This file is the shared instructions for all agents.
