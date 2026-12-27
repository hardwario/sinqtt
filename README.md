# sinqtt

[![CI](https://img.shields.io/github/actions/workflow/status/hardwario/sinqtt/ci.yml)](https://github.com/hardwario/sinqtt/actions)
[![GitHub Release](https://img.shields.io/github/v/release/hardwario/sinqtt?sort=semver)](https://github.com/hardwario/sinqtt/releases)
[![crates.io](https://img.shields.io/crates/v/sinqtt)](https://crates.io/crates/sinqtt)
[![GitHub License](https://img.shields.io/github/license/hardwario/sinqtt)](https://github.com/hardwario/sinqtt/blob/main/LICENSE)

A fast, lightweight MQTT to InfluxDB bridge for IoT applications, written in Rust. It subscribes to MQTT topics, extracts values from the topics and the messages with JSONPath and expressions, and writes them to InfluxDB 3 (or InfluxDB 2.x). One binary of about 5 MB and one YAML file.

```yaml
points:
  - measurement: chester
    topic: chester/+/data
    fields:
      voltage: $.payload.battery.voltage
      temperature: $.payload.thermometer.temperature
      fahrenheit: = 32 + $.payload.thermometer.temperature * 9 / 5
    tags:
      id: $.topic[1]
```

With this configuration, the message `{"battery": {"voltage": 3.61}, "thermometer": {"temperature": 4.25}}` on the topic `chester/garage/data` becomes the point:

```
chester,id=garage fahrenheit=39.65,temperature=4.25,voltage=3.61
```

> The name `sinqtt` is derived from a combination of "Sink" and "MQTT".

---

## Why sinqtt

- **One YAML file.** Each point maps a topic to a measurement, with tags and fields taken from the topic and the message. There are no plugins to choose and combine, and computed fields need no scripting.
- **Light.** It suits gateways and small servers. In a [benchmark](bench/telegraf/README.md) with the same pipeline set up in Telegraf and the same load:

  | | sinqtt 1.2.0 | Telegraf 1.40.4 |
  |---|---:|---:|
  | CPU time per message | 53 µs | 97 µs |
  | Memory when idle | 10 MiB | 137 MiB |
  | Peak memory at 1000 messages/s | 11 MiB | 163 MiB |
  | Binary size | 4.8 MB | 315 MB |
  | Configuration | 28 lines | 44 lines, with a Starlark script |

  Measured on macOS (Apple M5 Pro) with the official Telegraf binary. A Telegraf built with only the plugins it needs uses less memory (25 MiB when idle); the benchmark has the details.
- **Careful with data.** Messages received at the same moment get distinct timestamps, so they do not overwrite each other in InfluxDB. Writes are batched in the background and retried while InfluxDB is unavailable, without holding up MQTT. Whatever is dropped is logged. See [what is kept and what is lost](#what-is-kept-and-what-is-lost).
- **Reads mqtt2influxdb configurations.** sinqtt uses the configuration format of the Python [mqtt2influxdb](https://github.com/hardwario/mqtt2influxdb), so existing setups can switch without rewriting their configuration. The [few differences](#differences-from-mqtt2influxdb) are listed below.

If you need inputs other than MQTT or outputs other than InfluxDB, Telegraf is the better choice.

---

## Try it with Docker Compose

[examples/quickstart](examples/quickstart) runs Mosquitto, InfluxDB 3 Core and sinqtt with [this configuration](examples/quickstart/sinqtt.yml):

```bash
git clone https://github.com/hardwario/sinqtt.git
cd sinqtt/examples/quickstart
docker compose up -d
```

Publish two messages:

```bash
docker compose exec mosquitto mosquitto_pub -t node/kitchen/thermometer/0/temperature -m 21.5
docker compose exec mosquitto mosquitto_pub -t chester/garage/data \
  -m '{"battery": {"voltage": 3.61}, "thermometer": {"temperature": 4.25}}'
```

Then query InfluxDB:

```console
$ docker compose exec influxdb3 influxdb3 query --database sensors "SELECT * FROM chester"
+------------+--------+-------------+-------------------------------+---------+
| fahrenheit | id     | temperature | time                          | voltage |
+------------+--------+-------------+-------------------------------+---------+
| 39.65      | garage | 4.25        | 2026-12-13T08:53:46.462966298 | 3.61    |
+------------+--------+-------------+-------------------------------+---------+
```

The broker listens on `localhost:1883` and InfluxDB on `localhost:8181` (without authentication), so you can also publish from your own devices and tools. `docker compose logs sinqtt` shows the bridge's log, and `docker compose down -v` removes everything.

---

## Features

- Subscribe to multiple MQTT topics with wildcards (`+`, `#`), shared subscriptions, and persistent sessions
- JSON, raw string and binary payloads
- JSONPath extraction from payloads and topic segments
- Mathematical expressions for computed fields
- Cron schedules to write only at certain times
- Batched, non-blocking writes with retries when InfluxDB is unavailable
- InfluxDB 3 native write API with partial writes; InfluxDB 2.x and Cloud through the v2 API
- HTTP forwarding of selected values
- Base64 decoding
- Environment variable substitution in the configuration
- TLS and client certificates (mutual TLS) for MQTT
- Gzip compression of InfluxDB writes
- Automatic MQTT reconnection, and a daemon mode that retries when the bridge fails

---

## Requirements

- An MQTT broker (MQTT 3.1.1), such as Mosquitto
- InfluxDB 3 Core or Enterprise, InfluxDB 2.x, or InfluxDB Cloud
- On Linux, glibc 2.28 or newer for the release binaries (Debian 10, Ubuntu 20.04, RHEL 8 or Raspberry Pi OS Buster, and anything newer). Alpine Linux has no glibc: use the Docker image or build from source.
- Rust 1.101 or newer, only for building from source

---

## Installation

### Docker

Images for `linux/amd64`, `linux/arm64` and `linux/arm/v7` are published on the GitHub Container Registry:

```bash
docker run -d --name sinqtt --restart unless-stopped \
  -v /path/to/config.yml:/etc/sinqtt/config.yml:ro \
  -e INFLUXDB_TOKEN=apiv3_... \
  ghcr.io/hardwario/sinqtt:1
```

The tags follow the releases: `1.5.0`, `1.5`, `1` and `latest`. The image of the newest release is built again each month to include fixes of its base image. The image runs `sinqtt --config /etc/sinqtt/config.yml --daemon` as a non-root user. In a container, `localhost` is the container itself: give the broker and InfluxDB by their host names or addresses (in Docker Compose, their service names).

### Release binaries

Download the binary for your platform from the [releases page](https://github.com/hardwario/sinqtt/releases), verify it, and put it on your `PATH`:

```bash
sha256sum -c sinqtt-linux-x86_64.sha256
chmod +x sinqtt-linux-x86_64
sudo mv sinqtt-linux-x86_64 /usr/local/bin/sinqtt
```

Binaries are available for Linux (x86_64, aarch64, armv7), macOS (x86_64, aarch64) and Windows (x86_64).

From version 1.4.0, the [GitHub CLI](https://cli.github.com) can also check that a binary was built by the release workflow of this repository:

```bash
gh attestation verify sinqtt-linux-x86_64 --repo hardwario/sinqtt
```

### From crates.io

```bash
cargo install --locked sinqtt
```

This builds sinqtt from source and needs Rust 1.101 or newer. The crate is published for its program. Its library interface is not stable and can change in any release.

### From source

```bash
cargo install --locked --git https://github.com/hardwario/sinqtt
```

or

```bash
git clone https://github.com/hardwario/sinqtt.git
cd sinqtt
cargo build --release
```

The binary is then `./target/release/sinqtt`. TLS support is always included; the former `tls` Cargo feature is accepted but no longer needed.

---

## Quick Start

1. Create a configuration file `config.yml`:

```yaml
mqtt:
  host: localhost
  port: 1883

influxdb:
  host: localhost
  port: 8181
  token: ${INFLUXDB_TOKEN}
  org: my-org
  bucket: sensors

points:
  - measurement: temperature
    topic: sensors/+/temperature
    fields:
      value:
        value: $.payload
        type: float
    tags:
      sensor_id: $.topic[1]
```

2. Check the configuration, then run the bridge:

```bash
export INFLUXDB_TOKEN=apiv3_...
sinqtt -c config.yml --test
sinqtt -c config.yml
```

3. Publish a message:

```bash
mosquitto_pub -t sensors/kitchen/temperature -m 21.5
```

This writes the point `temperature,sensor_id=kitchen value=21.5`.

---

## CLI Usage

```
sinqtt [OPTIONS] --config <CONFIG>

Options:
  -c, --config <CONFIG>  Path to configuration file (YAML format)
  -D, --debug            Enable debug logging
  -t, --test             Validate configuration without running
  -d, --daemon           Daemon mode: retry on error instead of exiting
  -h, --help             Print help
  -V, --version          Print version
```

- `--test` checks the whole configuration: required values, TLS certificates and keys, the InfluxDB address and token, topic filters, JSONPaths, expressions, field types, schedules and the HTTP destination. It does not connect to anything. It prints `Configuration file is valid.` or the first error and exits with status 1.
- Without `--daemon`, sinqtt exits with status 1 if it cannot connect to the MQTT broker. Once connected, it reconnects by itself (with a back-off of up to 30 seconds). With `--daemon`, it also retries the initial connection, every 30 seconds.
- On `SIGTERM` or Ctrl+C, sinqtt disconnects from the broker, writes the points and sends the HTTP forwards it holds (for up to 10 seconds) and exits with status 0. If InfluxDB is not available at that moment, sinqtt tries again for several seconds.

### Logging

Logs go to standard error. The default level is `info`; `--debug` adds debug messages from sinqtt, including every received message and every line written. The `RUST_LOG` environment variable takes precedence, for example `RUST_LOG=sinqtt=debug,rumqttc=info`.

---

## Configuration Reference

The configuration is a YAML file with the sections `mqtt`, `influxdb`, `points`, and optionally `http` and `base64decode`. Unknown keys are reported as errors.

### MQTT

```yaml
mqtt:
  host: localhost           # Broker hostname
  port: 1883                # Broker port (usually 1883, or 8883 for TLS)
  client_id: my-gateway     # Optional: fixed client ID with a persistent session
  username: user            # Optional authentication
  password: pass
  cafile: /path/to/ca.crt   # Optional: enables TLS
  certfile: /path/to/client.crt  # Optional: client certificate (mutual TLS)
  keyfile: /path/to/client.key
  skip_retained: false      # Optional: ignore retained messages
```

- Setting `cafile` or `certfile` enables TLS. With `cafile`, the server certificate is checked against the CA certificates in that PEM file only. For a broker with a publicly trusted certificate, use the system bundle, for example `/etc/ssl/certs/ca-certificates.crt`. With only `certfile`, the operating system's trust store is used.
- `certfile` and `keyfile` (PEM; PKCS#8, PKCS#1 or SEC1 keys) must be given together.
- Payloads up to 1 MiB are processed. Larger messages are skipped, with a warning that names the topic. They still have to be received, and one that takes more than about two minutes ends the connection. If your connection is slow, limit the size of messages in the broker (in Mosquitto, `max_packet_size`).

**Restarts.** Without `client_id`, sinqtt uses a random client ID, and messages sent while it is not connected are lost. With `client_id`, the broker keeps the session and delivers the messages with QoS 1 and 2 later. Four things to know:

- Each instance needs its own `client_id`. A broker disconnects a client when another one connects with the same ID.
- The broker decides how many messages it keeps and for how long. In Mosquitto, see `max_queued_messages` (default 1000), `persistence` and `persistent_client_expiration`.
- The broker also keeps the subscriptions, but does not list them. When you add topics, sinqtt removes the old subscriptions that they overlap. When you remove or change topics, sinqtt removes the old subscriptions as soon as a message shows that they exist: it is on a topic that no point uses, or arrives twice. Until then, messages that match both an old and a new topic are stored twice. To avoid this, use a new `client_id`; messages waiting for the old one are then lost.
- After a broken connection, the broker sends messages again if it did not get their acknowledgement. sinqtt recognizes them, unless it was started again in the meantime, for example after a crash. Such messages can be stored twice, unless their time comes from the [payload](#time-of-the-points).

**Retained messages.** The broker sends the retained message of each topic whenever sinqtt subscribes, which is after every start and, without `client_id`, after every reconnection. sinqtt writes it as a new point with the current time. If your devices publish retained values, set `skip_retained: true` to store only new messages, or write `$.retain` into a field or tag to tell them apart.

**Overlapping topics.** When the filters of several points overlap, such as `node/#` and `node/+/temperature`, sinqtt still writes each point once. If one filter covers the other, only the wider one is subscribed. For filters that overlap only in part, such as `node/+/temperature` and `node/kitchen/+`, sinqtt opens another connection, because some brokers deliver a message once for each matching filter. With `client_id: my-gateway`, the further connections are called `my-gateway-2` and so on. If the broker limits client IDs or their topics, allow these too.

**Shared subscriptions.** Several instances can divide the messages of a topic: use the filter `$share/<group>/<topic>`, for example `$share/bridges/node/+/temperature`. The broker has to support it, as Mosquitto does.

### InfluxDB

```yaml
influxdb:
  host: localhost           # Hostname, or a URL such as https://influxdb.example.com
  port: 8181                # Port (default 8181), unless host includes one
  token: your-api-token     # API token
  org: my-org               # Organization (used by the InfluxDB 2.x API)
  bucket: sensors           # Default bucket (database in InfluxDB 3)
  enable_gzip: false        # Optional gzip compression of writes
  numbers: auto             # Optional: auto (default) or float, see "Field types"
```

- `host` can include a port, which takes precedence over `port`, and a path, for a server behind a reverse proxy: `https://example.com:443/influxdb`.
- Without a scheme, `host` uses plain HTTP. For HTTPS, sinqtt checks the server certificate with the operating system's trust store, so on Linux the `ca-certificates` package (or equivalent) must be installed. Without it, sinqtt does not start, even if it uses only plain HTTP.
- sinqtt writes with the InfluxDB 3 API (`/api/v3/write_lp`). If the server does not provide it (HTTP 404 or 405, or the HTTP 200 with which InfluxDB 2 serves its web interface), it switches to the v2 API (`/api/v2/write`), which InfluxDB 2.x, InfluxDB Cloud and InfluxDB 3 provide. The first successful write decides, and the log shows which API is used.
- `host` must be the server's final address. Redirects are followed only if they repeat the write (HTTP 307 and 308). Any other redirect, for example from HTTP to HTTPS or to a login page, is an error, and the log shows where the server redirects to.

### Points

Each point maps messages from one topic filter to one measurement:

```yaml
points:
  - measurement: temperature
    topic: node/+/thermometer/+/temperature
    bucket: custom_bucket     # Optional: overrides the default bucket
    schedule: '*/5 * * * *'   # Optional: write only when the schedule matches
    qos: 1                    # Optional: QoS of the subscription, 0, 1 (default) or 2
    timestamp: payload        # Optional: payload (default) or received
    fields:
      value: $.payload
      converted:
        value: $.payload.raw
        type: float
      fahrenheit: = 32 + $.payload.celsius * 9 / 5
    tags:
      id: $.topic[1]
      channel: $.topic[3]
    httpcontent:              # Optional: values to forward over HTTP
      temp: $.payload.temperature
```

- `measurement`, field values and tag values can be a JSONPath (containing `$.` or starting with `$[`), an expression (starting with `=`), or a literal.
- A point needs at least one field with a value; tags and fields whose value is missing are left out.
- A message can match several points; each of them is written.
- If points with the same topic filter have a different `qos`, the highest one is used.
- A measurement must not start with `#`, because InfluxDB takes such a line for a comment.
- InfluxDB reserves the name `time`, so do not use it for a field or a tag. InfluxDB 3 also rejects points with a tag and a field of the same name.

#### Time of the points

With `timestamp: payload`, the default, a JSON object with a number called `timestamp` sets the time of its points: the Unix time in seconds, with or without decimals, such as `{"timestamp": 1798376214, "temperature": 21.5}`. This is how mqtt2influxdb works, and how devices can send stored readings later. Messages without a usable `timestamp` get the time when sinqtt received them. That includes text, times in milliseconds, and times before the year 2000, which come from a clock that is not set.

InfluxDB keeps one point for each time and set of tags. If a device sends several readings with the same `timestamp` and the same tags, only the last one remains. With `timestamp: received`, sinqtt ignores the time in the payload and gives each message a distinct time.

#### Field types

Without a `type`, JSON numbers become integer or float fields, strings become string fields and booleans become boolean fields. A `type` converts the value:

| Type | Result | Example |
|------|--------|---------|
| `float` | Float field | `"123"` → `123.0`, `true` → `1.0` |
| `int` | Integer field (floats are truncated) | `"42"` → `42`, `3.7` → `3` |
| `str` or `string` | String field | `123` → `"123"` |
| `bool` | Boolean field | `1`, `"on"`, `"yes"` → `true` |
| `booltoint` | Integer 0 or 1 | `"ON"` → `1`, `false` → `0` |

InfluxDB fixes a field's type when the field is first written and rejects values of another type. A sensor that sends `21` one time and `21.5` the next produces an integer and then a float, so the second value is rejected, together with the other fields of its point. There are two ways to avoid this:

- Set `type: float` for each field that can have decimals.
- Set `numbers: float` in the `influxdb` section. All JSON numbers in fields without a `type` are then stored as floats. Use it from the start: InfluxDB rejects floats in fields that it already has as integers. Fields with `type: int` or `booltoint` are still integers.

Expressions always give floats.

#### Payload formats

| Payload | Parsed as | `$.payload` value |
|---------|-----------|-------------------|
| `25.5` | JSON number | `25.5` |
| `{"temp": 25}` | JSON object | `{"temp": 25}` |
| `[1, 2, 3]` | JSON array | `[1, 2, 3]` |
| `"hello"` | JSON string | `"hello"` |
| `ON` | Raw string | `"ON"` |
| `Device ready` | Raw string | `"Device ready"` |

Raw strings are useful for simple messages such as Tasmota power states (`ON`/`OFF`). An empty payload is `null`.

InfluxDB cannot store `NaN` or infinite numbers. In a JSON payload, `NaN`, `Infinity`, `-Infinity` and numbers that are too large become `null`, so only their fields are left out.

For a payload that is not text (UTF-8), `$.payload_binary` has the bytes: `$.payload_binary.hex` (hexadecimal string), `$.payload_binary.raw` (array of numbers, for example `$.payload_binary.raw[0]`) and `$.payload_binary.size`.

#### JSONPath

- `$.payload`: the whole payload
- `$.payload.temperature`: a field of a JSON payload
- `$.payload.data[0]`: an array element
- `$.payload['pm2.5']`: a field whose name contains dots, spaces or other special characters (hyphens need no quotes: `$.payload.co2-level`)
- `$.topic[1]`: a topic level, counted from 0 (`sensors/kitchen/temperature` → `kitchen`)
- `$.qos`: the QoS of the message
- `$.retain`: `true` for a retained message, otherwise `false`

When a path matches several values, the first is used.

#### Expressions

Values starting with `=` are mathematical expressions over JSONPath variables:

```yaml
fields:
  fahrenheit: = 32 + $.payload * 9 / 5
  power: = $.payload.voltage * $.payload.current
  rounded: = round($.payload.value, 2)
  magnitude: = sqrt($.payload.x ^ 2 + $.payload.y ^ 2)
```

- Operators: `+`, `-`, `*`, `/` (always floating-point division), `%`, `^` (power, right-associative: `2 ^ 3 ^ 2` is `2 ^ 9`), unary `-` (`-2 ^ 2` is `-4`), and parentheses.
- Functions: `abs`, `ceil`, `floor`, `round(x)` and `round(x, digits)`, `trunc`, `sqrt`, `exp`, `ln`, `log(x)` (natural logarithm, like `ln`) and `log(x, base)`, `log10`, `log2`, `sin`, `cos`, `tan`, `asin`, `acos`, `atan`, `atan2(y, x)`, `pow(x, y)`, `min(...)`, `max(...)`.
- Constants: `PI`, `E`.
- Names with hyphens need quotes in expressions, where a hyphen is a minus: `= $.payload['co2-level'] / 10`.
- Variables can be numbers, numeric strings or booleans (1 or 0). If a variable is missing or the result is not a finite number (for example division by zero), the field is left out.

#### Schedules

`schedule` is a cron expression. A point is written only for messages received in a minute that matches it.

```yaml
schedule: '*/5 * * * *'     # Every fifth minute
schedule: '0 8-18 * * 1-5'  # On the hour, 8:00 to 18:00, Monday to Friday
schedule: '30 0 9 * * *'    # With seconds: at 9:00 (minute granularity)
```

- 5 fields (minute, hour, day of month, month, weekday), 6 (seconds first) or 7 (seconds first, year last).
- Weekdays are 0–6 starting on Sunday (7 is also Sunday), or `MON`–`SUN`.
- If both day of month and weekday are restricted, both must match.
- A schedule that can never match, such as 31 February, is an error.
- Schedules use the local time zone of the system; set the `TZ` environment variable to use another one.

### Environment variables

`${VAR}` and `${VAR:default}` are replaced in any value (not in keys):

```yaml
mqtt:
  host: ${SINQTT_MQTT_HOST:localhost}
  port: ${SINQTT_MQTT_PORT:1883}
  username: ${SINQTT_MQTT_USERNAME:}
  password: ${SINQTT_MQTT_PASSWORD:}

influxdb:
  host: ${SINQTT_INFLUXDB_HOST:localhost}
  port: ${SINQTT_INFLUXDB_PORT:8181}
  token: ${SINQTT_INFLUXDB_TOKEN}
  org: ${SINQTT_INFLUXDB_ORG:default}
  bucket: ${SINQTT_INFLUXDB_BUCKET:metrics}
  enable_gzip: ${SINQTT_INFLUXDB_GZIP:false}
```

- `${VAR}`: required; an error if the variable is not set
- `${VAR:default}`: the default if the variable is not set
- `${VAR:}`: empty if the variable is not set; an empty optional value (such as `username` or `cafile`) counts as not set

Ports and booleans can come from variables (`true`/`false`, `yes`/`no`, `on`/`off`, `1`/`0`). Values from variables are not expanded again.

### HTTP forwarding (optional)

```yaml
http:
  destination: https://example.com/api
  action: post    # post, put, patch, get, delete or head
  format: json    # Optional: json (default) or form
  username: user  # Optional basic authentication
  password: pass
```

For each written point with `httpcontent`, sinqtt sends the values as a JSON object of strings, for example `{"temp": "21.5"}`. With `format: form`, it sends them as a form, `temp=21.5` (`application/x-www-form-urlencoded`), as mqtt2influxdb does. The values are always in the body of the request.

Requests are sent one at a time, in order. Forwarding does not depend on the InfluxDB write, and a slow destination does not hold up messages or InfluxDB writes: up to 10 000 requests or 10 MB wait in a queue, and beyond that new ones are dropped, with a warning. Failed requests are logged and not retried. The log shows only the host of the destination, because the address of a webhook is often a secret.

`destination` must be the final address. If a `post` is answered with HTTP 301, or with HTTP 302 or 303 to the same path elsewhere, such as from HTTP to HTTPS, the destination has moved. The redirected request would not contain the values, so this is an error. Other redirects are followed: HTTP 307 and 308 repeat the request, and with HTTP 302 or 303 to another path, services such as Google Apps Script refer to their answer. The log mentions the first of these.

### Base64 decoding (optional)

```yaml
base64decode:
  source: $.payload.data
  target: data
```

decodes the Base64 value at `source`, which can then be used as `$.base64decoded.data.hex` (hexadecimal string) or `$.base64decoded.data.raw` (array of bytes, for example `$.base64decoded.data.raw[0]`).

---

## How points are written

- Each point gets the [time in its payload](#time-of-the-points) or the time the message was received, in nanoseconds. Messages received within the clock's resolution get distinct timestamps, so they do not overwrite each other in InfluxDB.
- Points are queued and written in batches of up to 5000 points or 5 MB per request and bucket. A slow or unavailable InfluxDB never blocks MQTT, and a problem with one bucket does not hold up the others.
- Backslashes at the end of measurements, tag values, and tag and field names are left out, because InfluxDB does not accept them.

### What is kept and what is lost

| Situation | What happens |
|---|---|
| InfluxDB cannot be reached, is overloaded (HTTP 429 or 5xx) or too slow | Points are kept and written later. After a timeout or a server error, sinqtt tries smaller batches. |
| InfluxDB refuses the write: expired token (401, 403), missing bucket (404), limit on the number of databases, or any other answer that does not confirm it | Points are kept and tried again, at least every 30 seconds, so you can correct the problem while sinqtt runs. |
| InfluxDB rejects points because of their data, for example a field type conflict | Only these points are dropped, with a warning. |
| A request is too large for InfluxDB or a proxy (HTTP 413) | Smaller requests are sent. A single point that is too large is dropped. |
| More than 100 000 points or 50 MB are waiting | The oldest are dropped, with a warning. |
| sinqtt stops | It has up to 10 seconds to write what it holds, and tries again if InfluxDB is not available. The rest is lost, with a warning. Points that InfluxDB refuses, for example because of an expired token, are given up at once. |
| sinqtt crashes, or the computer loses power | Points that were not written yet are lost. They are kept in memory only, and the broker already has the acknowledgement. |
| sinqtt is not connected to the broker | Messages are lost, unless [`client_id`](#mqtt) is set. |

---

## Complete Example

```yaml
mqtt:
  host: ${MQTT_HOST:localhost}
  port: ${MQTT_PORT:1883}
  username: ${MQTT_USER:}
  password: ${MQTT_PASS:}

influxdb:
  host: ${INFLUXDB_HOST:localhost}
  port: 8181
  token: ${INFLUXDB_TOKEN}
  org: my-org
  bucket: iot-data
  enable_gzip: true

http:
  destination: https://webhook.example.com/data
  action: post

points:
  # Simple numeric sensor
  - measurement: temperature
    topic: sensors/+/temperature
    fields:
      value:
        value: $.payload
        type: float
    tags:
      sensor_id: $.topic[1]

  # JSON telemetry with several fields, forwarded over HTTP
  - measurement: environment
    topic: devices/+/telemetry
    fields:
      temperature:
        value: $.payload.temperature
        type: float
      humidity:
        value: $.payload.humidity
        type: float
      pressure:
        value: $.payload.pressure
        type: float
    tags:
      device_id: $.topic[1]
    httpcontent:
      device: $.topic[1]
      temperature: $.payload.temperature

  # Computed field (Celsius to Fahrenheit)
  - measurement: temperature_fahrenheit
    topic: sensors/+/temperature
    fields:
      fahrenheit: = 32 + $.payload * 9 / 5
    tags:
      location: $.topic[1]

  # Tasmota power state (raw string)
  - measurement: power_state
    topic: stat/+/POWER
    fields:
      state: $.payload
      on:
        value: $.payload
        type: booltoint
    tags:
      device: $.topic[1]

  # Every fifth minute only
  - measurement: periodic_reading
    topic: meters/+/energy
    schedule: '*/5 * * * *'
    fields:
      value:
        value: $.payload
        type: float
```

---

## Differences from mqtt2influxdb

sinqtt reads the configuration of mqtt2influxdb 2.3. A few things work differently:

| | mqtt2influxdb | sinqtt |
|---|---|---|
| Default QoS of subscriptions | 0 | 1, so that messages are not lost on a bad connection |
| HTTP forwarding | Form data | JSON. Set `http.format: form` for form data. |
| Path in `influxdb.host` | Ignored | Used as a prefix of the API |

If you find another one, please [report it](https://github.com/hardwario/sinqtt/issues).

---

## Running as a service

A systemd unit, for example `/etc/systemd/system/sinqtt.service`:

```ini
[Unit]
Description=sinqtt MQTT to InfluxDB bridge
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/sinqtt -c /etc/sinqtt/config.yml --daemon
EnvironmentFile=-/etc/sinqtt/env
Restart=on-failure
User=sinqtt
Group=sinqtt

[Install]
WantedBy=multi-user.target
```

Create the user with `sudo useradd --system --no-create-home sinqtt`, make the configuration (and any TLS files) readable by it, and enable the service with `sudo systemctl enable --now sinqtt`. Put secrets such as `INFLUXDB_TOKEN=...` in `/etc/sinqtt/env` (readable by root only; systemd reads it before starting sinqtt) and refer to them as `${INFLUXDB_TOKEN}` in the configuration.

---

## Troubleshooting

- **Values are rejected with "invalid column type" or "field type conflict"**: the field was first written with another type. See [field types](#field-types). If the field is an integer in InfluxDB and your values have decimals, write to a new measurement or field with `type: float`.
- **Messages are stored twice after a change of topics**: the broker still has the old subscriptions. sinqtt 1.5.0 and newer remove them when they notice this. If it does not stop, use a new `client_id`. See [restarts](#mqtt).
- **"The destination has moved"**: set `http.destination` to the address it redirects to, usually with `https://`.
- **`version 'GLIBC_2.38' not found`**: the Linux binaries of versions 1.1.0 to 1.3.0 start only on recent distributions. Use 1.4.0 or newer, which needs glibc 2.28.
- **The same value is stored again after each restart**: it is a retained message. See [retained messages](#mqtt).
- **"The broker refused ... subscriptions"**: the user has no access to these topics. Check the access rules of the broker.
- **Messages are missing during bursts**: the broker may drop messages for clients whose queue is full. In Mosquitto, raise `max_queued_messages` (default 1000).
- **A point is not written**: run with `--debug` to see each received message, the values found for each field, and the line protocol written.

---

## Development

```bash
git clone https://github.com/hardwario/sinqtt.git
cd sinqtt
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
cargo run -- -c tests/fixtures/sample-config.yml --test
```

With Mosquitto installed, `cargo test --test broker_tests -- --ignored` runs the tests that need an MQTT broker.

`tests/stress_test.sh` publishes test messages (with `mosquitto_pub`) for the configuration in `tests/fixtures/stress-test-config.yml`, which takes the InfluxDB token and connection settings from environment variables:

```bash
INFLUXDB_TOKEN=apiv3_... cargo run --release -- -c tests/fixtures/stress-test-config.yml
./tests/stress_test.sh
```

See [CHANGELOG.md](CHANGELOG.md) for the release history.

---

## License

This project is licensed under the **MIT License** - see the [LICENSE](LICENSE) file for details.

---

Made with ❤ by [**HARDWARIO a.s.**](https://www.hardwario.com/) in the heart of Europe.
