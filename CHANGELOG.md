# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Docker images for `linux/amd64`, `linux/arm64` and `linux/arm/v7` at
  `ghcr.io/hardwario/sinqtt`, built from the release binaries, starting with 1.2.0.
- A Docker Compose example with Mosquitto and InfluxDB 3 Core in `examples/quickstart`.
- sinqtt is on [crates.io](https://crates.io/crates/sinqtt), from 1.2.0:
  `cargo install --locked sinqtt`. Each release is published there automatically.

## [1.2.0] - 2026-12-13

### Added

- [A benchmark against Telegraf](https://github.com/hardwario/sinqtt/blob/main/bench/telegraf/README.md)
  with the same pipeline in both. sinqtt now needs about half the CPU time of Telegraf per
  message, and 14 times less memory than its official binary.

### Changed

- **Less than half the CPU time per message**, and a quarter of the instructions.
  JSONPaths, expressions and schedules are parsed once when the bridge starts instead of
  for every message, and simple paths such as `$.payload.battery.voltage` or `$.topic[1]`
  are read directly from the message. Release builds use `opt-level = "s"` instead of
  `"z"`, which makes the binary 0.8 MB larger and the processing faster.

### Fixed

- Writes to InfluxDB 2 with its web interface enabled were lost without any error.
  That server answers `/api/v3/write_lp` with HTTP 200 and the page of the interface,
  which sinqtt took for a stored write. It now switches to `/api/v2/write` there too.
  ([#3](https://github.com/hardwario/sinqtt/pull/3), thanks to Josef Schlehofer)

## [1.1.0] - 2026-12-12

### Changed

- **Writes to InfluxDB are batched and no longer block MQTT.** Points are queued and sent
  together, up to 5000 lines per request. Previously each point was a separate request.
  InfluxDB 3 confirms a write only after flushing its write-ahead log (about one second by
  default), so earlier versions stored only about one point per second. Messages arriving
  faster were delayed, and then dropped by the broker.
- InfluxDB 3 is written through its native API (`/api/v3/write_lp`). When one point of a
  batch is rejected (for example a field type conflict), the others are still stored and the
  rejected lines are logged. Servers without this API (InfluxDB 2.x, InfluxDB Cloud) are
  detected automatically and written through `/api/v2/write`.
- Failed writes are retried with a back-off of up to 30 seconds when InfluxDB cannot be
  reached or answers with HTTP 429 or 5xx. Up to 100 000 points are held in the meantime.
- Points get the time the message was received, and messages received within the clock's
  resolution get distinct timestamps. Before, they could share a timestamp and overwrite each
  other in InfluxDB.
- **Schedules use standard cron weekdays** (0 or 7 is Sunday, 1 is Monday). Earlier versions
  counted from 1 = Sunday, so `1-5` meant Sunday to Thursday.
- **Schedules use the local time zone** (or the one set in `TZ`) instead of UTC.
- **Expressions use floating-point arithmetic**: `5 / 2` is `2.5` (it was `2`). `^` is
  right-associative and binds tighter than unary minus (`-2 ^ 2` is `-4`). New functions,
  such as `round`, `sqrt`, `min` and `max`, and the constants `PI` and `E`.
- The configuration is checked more thoroughly, by `--test` and at start-up: topic filters,
  JSONPaths, expressions, field types, the HTTP destination and action, and TLS files.
  Errors name the point and field concerned.
- An invalid HTTP `action` is now a configuration error (it used to fall back to POST).
- HTTP forwarding no longer depends on the InfluxDB write succeeding.
- Ports and booleans in the configuration can come from environment variables
  (`port: ${MQTT_PORT:1883}`, `enable_gzip: ${GZIP:false}`). An empty optional value, such as
  `cafile: ${CAFILE:}`, counts as not set.
- Logs go to standard error, and `RUST_LOG` overrides the log level.
- On shutdown, sinqtt disconnects cleanly from the broker and writes the points it holds.
- TLS support is always included; the `tls` Cargo feature is no longer needed.
- MQTT messages up to 1 MiB are accepted (the limit was 10 KiB).
- The MQTT client ID is random. It was derived from the process ID, so instances in
  containers (all PID 1) disconnected each other.
- Requires Rust 1.100 or newer to build from source.
- All dependencies are updated to their latest versions. The YAML parser, cron parser,
  date/time library and expression evaluator were replaced with maintained crates or with
  built-in code, and the expression evaluator's AGPL licence no longer applies.

### Fixed

- Tag values containing newlines, and other special characters, are escaped correctly in line
  protocol. Before, a newline in a tag value could inject extra points.
- `${VAR}` substitutions are no longer expanded again when the value of one variable contains
  `${...}`.
- `int` conversion keeps large unsigned integers exact, and skips values out of range instead
  of saturating them.
- After the MQTT connection drops, reconnection waits longer after each failure (up to
  30 seconds) instead of retrying every second. Subscriptions refused by the broker are
  reported.

### Security

- Updated dependencies resolve known vulnerabilities in earlier versions.
- The release workflow, CI and Dependabot configuration are updated; CI runs `cargo audit`.

## [1.0.1] - 2025-12-30

### Added

- MIT license.

## [1.0.0] - 2025-12-30

Initial release: an MQTT to InfluxDB v3 bridge, compatible with the configuration of the
Python `mqtt2influxdb`.

[1.2.0]: https://github.com/hardwario/sinqtt/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/hardwario/sinqtt/compare/v1.0.1...v1.1.0
[1.0.1]: https://github.com/hardwario/sinqtt/releases/tag/v1.0.1
[1.0.0]: https://github.com/hardwario/sinqtt/commit/df768e8
