# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.5.0] - 2026-12-27

### Upgrading

- A tag called `time`, or a point whose only field is `time`, is now an error. InfluxDB has
  always rejected such points. `--test` and the start warn about other names that only
  InfluxDB 3 rejects.
- HTTP forwarding with `action: post` now fails if the destination has moved, for example from
  HTTP to HTTPS. Before, the values were lost without a warning. Set `http.destination` to the
  new address.

### Added

- `influxdb.numbers: float` stores all JSON numbers in fields without a `type` as floats. With
  the default, `auto`, a field that gets `21` first refuses `21.5` later.

### Changed

- The Windows program no longer needs the Visual C++ Redistributable.
- At shutdown, sinqtt tries again for several seconds if InfluxDB is not available. Before, it
  gave up its points at the first refused connection.
- The Docker image is built only from binaries whose attestation shows that the release workflow
  made them.

### Fixed

- With `client_id` and `qos: 2`, a restart or a broken connection could stop the bridge for good:
  "Received unsolicited ack" was logged at each connection, and no message arrived.
- With `client_id`, messages were stored twice after adding a topic that overlaps an earlier one,
  for example `node/#` to `node/+/temperature`. sinqtt now removes the earlier subscription.
- With `client_id`, the broker kept sending topics that were removed from the configuration, and
  messages for both an earlier and a changed topic were stored twice. sinqtt now removes such a
  subscription at the first message that shows it.
- With `client_id`, messages could be stored twice after a broken connection, and after a restart
  of sinqtt or the broker under load.
- With `client_id`, the bridge could stay connected without subscriptions if the broker lost the
  session and the next connection broke at once.
- Messages that arrived just before a connection ended were stored with the time of the next
  connection, or lost if sinqtt was stopped before that.
- The Docker Compose example and the examples in the README lost values with decimals if the first
  value was a whole number.

## [1.4.0] - 2026-12-27

### Upgrading

- **The time of a point can come from the payload.** If your messages are JSON objects with a
  number called `timestamp`, their points now get this time, as in mqtt2influxdb. Set
  `timestamp: received` for a point to keep the time of receipt.
- `--test` and the start now refuse some configurations that never worked: `mqtt.host` with a
  scheme or a port, TLS files without a usable certificate or key, schedules that never match,
  and malformed JSONPaths that start with `$[`.

### Added

- `mqtt.client_id`: a fixed client ID with a persistent session. The broker then keeps the
  messages sent while sinqtt is not connected, for example during an update.
- `mqtt.skip_retained` ignores retained messages, which were stored as new readings after each
  start and reconnection. `$.retain` tells whether a message is a retained one.
- `qos` for each point (0, 1 or 2; the default is still 1).
- `timestamp` for each point: `payload` (default) or `received`.
- `http.format: form` sends form data like mqtt2influxdb. The default is still JSON.
  `http.action` can also be `get`, `delete` or `head`.
- `$.payload_binary` (`raw`, `hex` and `size`) for payloads that are not text.
- Names with hyphens need no quotes in JSONPaths: `$.payload.co2-level`.
- TLS with only a client certificate: without `cafile`, the certificate of the broker is checked
  with the operating system's trust store.
- `influxdb.host` can include a port and a path, for servers behind a reverse proxy.
- The release binaries have attestations: `gh attestation verify` checks that a binary was built
  by the release workflow of this repository.

### Changed

- **Points are dropped only if their data is wrong.** Before, an expired token (HTTP 401), a
  missing bucket (404), the limit of InfluxDB 3 Core on the number of databases, a slow request
  (408) and other unexpected answers dropped the batch. The points are now kept and tried again,
  so the problem can be corrected while sinqtt runs.
- Only HTTP 204 counts as a successful write, which is what InfluxDB answers. A web page with
  HTTP 200, such as the login page of a proxy, is now an error.
- Each bucket is written on its own, so a problem with one no longer holds up the others.
- The points waiting for InfluxDB are limited to 50 MB, besides 100 000 points, and the HTTP
  forwards to 10 MB, besides 10 000 requests.
- Messages with a payload over 1 MiB are skipped with a warning.
- Errors in the configuration say where they are, for example `points[2].fields.temperature`.
- The log no longer shows the address of the HTTP destination, only its host.
- The image of the newest release is built again each month with an updated base image.
  Publishing the image of an older release does not move `latest` and the other tags back.
- The library interface of the crate is declared as not stable, and it changed in many places.

### Fixed

- **The Linux binaries did not start on Debian 12, Ubuntu 22.04, RHEL 9 or Raspberry Pi OS
  Bookworm** (`version 'GLIBC_2.38' not found`). This affected versions 1.1.0 to 1.3.0. They now
  need only glibc 2.28, and each release checks this by starting them on such a system.
- One retained message over 1 MiB ended the connection to the broker again and again, so no other
  messages arrived either.
- Points were stored twice or more when the topic filters of several points overlapped.
- A batch that always failed, for example because a proxy or a slow connection timed out, was
  sent again at the same size forever and held up all writes. Batches now get smaller until
  they pass.
- A `NaN` or `Infinity` in a JSON payload discarded all values of the message. Now only this value
  is missing. The warning about a message without values says if the payload is not valid JSON.
- Messages of shared subscriptions (`$share/...`) were received and then discarded.
- With InfluxDB 2, a field type conflict was logged as if the whole batch had been lost, although
  the other points were stored. Lines that cannot be parsed are now left out at once, instead of
  searching for each with two more requests.
- The log names the subscriptions that the broker refused, and says so clearly if it refused all.
- A path in `influxdb.host` sent the writes to the wrong port.
- A measurement starting with `#` was lost without an error, because InfluxDB takes the line for a
  comment. sinqtt now logs a warning.
- Errors at the start name their cause. For example, `HTTP error: builder error` on a system
  without the `ca-certificates` package now says that there are no CA certificates.
- A schedule that matches rarely took milliseconds to check for each message.

## [1.3.0] - 2026-12-26

### Added

- Docker images for `linux/amd64`, `linux/arm64` and `linux/arm/v7` at
  `ghcr.io/hardwario/sinqtt`, built from the release binaries, starting with 1.2.0.
- A Docker Compose example with Mosquitto and InfluxDB 3 Core in `examples/quickstart`.
- sinqtt is on [crates.io](https://crates.io/crates/sinqtt), from 1.2.0:
  `cargo install --locked sinqtt`. Each release is published there automatically.

### Changed

- **A slow HTTP destination no longer holds up InfluxDB writes.** HTTP forwarding runs in the
  background, one request at a time and in order. Before, every message waited for its HTTP
  request, for up to 30 seconds, and a destination that did not answer stopped the bridge.
  Up to 10 000 requests are queued; beyond that new ones are dropped, with a warning.
- An InfluxDB host and port that do not form a valid URL are reported by `--test`, and not
  only when the bridge starts.
- Requires Rust 1.101 or newer to build from source.
- All dependencies are updated to their latest versions.

### Fixed

- Batches larger than InfluxDB accepts (HTTP 413) were dropped as a whole, up to 5000 points
  at a time. They are now split into smaller requests. InfluxDB 3 accepts 10 MB per request
  by default, but nginx in front of it only 1 MB, which the points collected during an outage
  can exceed.
- Writes to a server that redirects them, for example from HTTP to HTTPS or to the login page
  of a proxy, could be lost while the log reported them as written. The redirect is now
  logged as an error with its target. Only redirects that repeat the write (HTTP 307 and 308)
  are followed.
- A tag value ending with a backslash merged with the next tag, or made InfluxDB reject the
  point. Backslashes at the end of measurements, tag values, and tag and field names are now
  left out, because line protocol cannot express them. A backslash before a comma, a space
  or an equals sign is escaped, which InfluxDB 3 requires (InfluxDB 2 stores two backslashes
  for it).
- An InfluxDB token containing a line break, typically read from a file, was treated as an
  outage and retried forever. It is now a configuration error.
- The README said that `log(x)` is the base 10 logarithm. It is the natural logarithm, as in
  mqtt2influxdb; use `log10(x)` for base 10.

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

[1.5.0]: https://github.com/hardwario/sinqtt/compare/v1.4.0...v1.5.0
[1.4.0]: https://github.com/hardwario/sinqtt/compare/v1.3.0...v1.4.0
[1.3.0]: https://github.com/hardwario/sinqtt/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/hardwario/sinqtt/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/hardwario/sinqtt/compare/v1.0.1...v1.1.0
[1.0.1]: https://github.com/hardwario/sinqtt/releases/tag/v1.0.1
[1.0.0]: https://github.com/hardwario/sinqtt/commit/df768e8
