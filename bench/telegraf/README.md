# sinqtt and Telegraf compared

The same MQTT to InfluxDB 3 pipeline, set up in sinqtt and in Telegraf, and measured on the
same load.

## Summary

| | sinqtt, after 1.1.0 | sinqtt 1.1.0 | Telegraf 1.40.4 (official binary) | Telegraf, custom build |
|---|---|---|---|---|
| Configuration | 28 lines, 496 characters | same | 44 lines, 1047 characters | same as official |
| Binary size | 4.8 MB | 4.0 MB | 315 MB | 33 MB |
| CPU time per message | 53 µs | 130 µs | 97 µs | 96 µs |
| Instructions per message | 123 000 | 475 000 | 208 000 | 199 000 |
| CPU time for a 100 000-message burst | 0.5 s | 2.6 s | 3.0 s | 3.6 s |
| Memory when idle | 10 MiB | 6.5 MiB | 137 MiB | 25 MiB |
| Peak memory at 1000 messages/s | 11 MiB | 9.4 MiB | 163 MiB | 33 MiB |
| Peak memory in a 100 000-message burst | 32 MiB | 31 MiB | 157 MiB (168 MiB tuned) | 34 MiB |
| Time to store a 100 000-message burst | 22 s | 21 s | 100 s (20 s tuned) | 100 s |

"After 1.1.0" is the version with the CPU improvements described below, measured before its
release. Medians of two to five runs on an Apple M5 Pro (macOS). All results are in
[results/](results/).

- **CPU**: sinqtt needs about half the CPU time of Telegraf per message (53 µs against
  97 µs, or 96 µs for the custom build) and 40% fewer instructions. In a burst, when
  messages arrive back to back, it needs about a sixth. sinqtt 1.1.0 needed more than Telegraf;
  see [CPU](#cpu) for what changed.
- **Memory and size**: compared with the official Telegraf binary, which is what the
  packages and Docker images contain, sinqtt uses about 14 times less memory when idle or
  under steady load, and 5 times less in a burst. A Telegraf built with only the plugins
  it needs (`custom_builder`) closes much of the gap: sinqtt then uses 40% of its memory
  when idle, a third under steady load, and about the same in a burst.
- **Throughput** is limited by InfluxDB, not by the bridge. InfluxDB 3 Core takes about a
  second per write, so the batch size decides: sinqtt (5000 points per write) and Telegraf
  tuned to the same batching both store 100 000 points in about 20 s. Telegraf's defaults
  (1000 points per write, 10 s flush interval) take about 100 s.
- **Correctness**: both write identical points. Every run stored every message, except one
  Telegraf run with default settings that stored 99 999 of 100 000 burst messages. A further
  200 000-message burst through Telegraf, with every point also written to a file, lost
  nothing and had no duplicate timestamps, so the cause is unknown.
- **Configuration**: the sinqtt configuration is half the size and is one mapping per
  topic. Telegraf needs an input per payload format, two parsers, topic parsing, a Starlark
  script for the computed field, and two settings to drop the `host` and `topic` tags it adds
  by default.

Not measured: Linux, a Raspberry Pi or another small gateway, MQTT over TLS, InfluxDB with a
file or object store, and run times longer than a few minutes.

## CPU

[cpu.sh](cpu.sh) measures the CPU work over the whole life of the bridge process with
`/usr/bin/time -l`: 30 000 messages at 1000 per second (10 topics, QoS 1), until every
point is stored. The cost of starting and idling for as long, measured without messages, is
subtracted: 0.05 billion instructions and no measurable CPU time for sinqtt, 0.18 billion
and 0.03 s for the custom Telegraf, and 1.0 billion and 0.14 s for the official one. These
are the medians of the idle runs in
[results/2026-12-13-cpu-1.1.0-night.tsv](results/2026-12-13-cpu-1.1.0-night.tsv). The
variants of each table ran in turns in the same session.

Instructions retired is the steadier measure: unlike CPU time, it does not depend on whether
a process ran on a performance or an efficiency core or at which clock speed. CPU time also
varies between sessions: the same Telegraf took 97 µs per message in one session and 116 µs
in another. Compare figures within one table only.

Final comparison, three runs each (medians, with the range):

| Variant | Instructions per message | CPU time per message |
|---------|-------------------------:|---------------------:|
| sinqtt, after 1.1.0 | 123 000 (118 000–156 000) | 53 µs (49–72) |
| Telegraf 1.40.4, official binary | 208 000 (204 000–210 000) | 97 µs (95–102) |
| Telegraf 1.40.4, custom build | 199 000 (199 000–203 000) | 96 µs (95–97) |

sinqtt 1.1.0 needed 475 000 instructions and 130 µs per message, against 119 000 and
51 µs after the changes (three runs each, same session). Two changes made the difference:

- **Specs parsed once.** sinqtt 1.1.0 parsed every JSONPath and expression of a point
  again for every message, and its profile was dominated by the JSONPath parser. They are
  now parsed when the bridge starts, and simple paths (names and indices only, such as
  `$.payload.battery.voltage` or `$.topic[1]`) are read directly from the message.
- **`opt-level = "s"`** instead of `"z"` for release builds: the binary is 0.8 MB larger.

Optimization levels and threads, with specs parsed once (four runs each, same session):

| Variant | Binary | Instructions per message | CPU time per message |
|---------|-------:|-------------------------:|---------------------:|
| `opt-level = "z"` | 4.0 MB | 152 000 | 70 µs |
| `opt-level = "s"` | 4.8 MB | 128 000 | 56 µs |
| `opt-level = 2` | 6.4 MB | 133 000 | 56 µs |
| `opt-level = 3` | 6.8 MB | 128 000 | 57 µs |
| `opt-level = "z"`, `TOKIO_WORKER_THREADS=2` | 4.0 MB | 135 000 | 62 µs |
| Telegraf 1.40.4, official binary | 315 MB | 246 000 | 116 µs |

Most of what remains is in the operating system: reading from the socket, sending the QoS 1
acknowledgement for each message, and waking threads. In a burst, sinqtt reads many
messages per system call, which is why it then needs only about 5 µs per message.

The scripts keep the Mac awake while they run. In one earlier run it went to sleep, which
does not change CPU figures but stopped the wait for the points of one Telegraf run early.

## The pipeline

Two kinds of messages, as sent by HARDWARIO devices:

| Topic | Payload | Point written |
|-------|---------|---------------|
| `node/<id>/thermometer/<channel>/temperature` | `21.37` | `temperature,channel=<channel>,id=<id> value=21.37` |
| `chester/<id>/data` | `{"battery": {"voltage": 3.61}, "thermometer": {"temperature": 21.37}, "rssi": -81}` | `chester,id=<id> voltage=3.61,temperature=21.37,rssi=-81i,fahrenheit=70.466` |

The pipeline takes tags from the topic, fields from nested JSON, and computes a field
(`fahrenheit`) from another.

- [sinqtt.yml](sinqtt.yml): the sinqtt configuration.
- [telegraf.conf](telegraf.conf): the Telegraf configuration. It uses two `mqtt_consumer`
  inputs (one per payload format), the `value` and `json_v2` parsers, `topic_parsing`, a
  Starlark processor for the computed field, and the `influxdb_v3` output.
  `omit_hostname` and `topic_tag = ""` remove the `host` and `topic` tags that Telegraf adds
  by default, so that both write the same series. Otherwise it uses Telegraf's defaults.
- [telegraf-tuned.conf](telegraf-tuned.conf): the same, with batching close to sinqtt's
  (5000 points per write, a buffer of 100 000 points, a flush every second, and 10 000
  messages per input that may wait for the output).

[check.sh](check.sh) runs sinqtt and Telegraf on the same messages and checks that they write
identical rows: tags, fields, values and field types. Only the timestamps differ.

## Method

[run.sh](run.sh) measures one bridge at a time, each with a fresh Mosquitto and InfluxDB 3
Core (memory object store, no authentication):

1. **Idle**: resident memory 20 s after start, with no messages.
2. **Steady**: 10 topics (5 of each kind) at 100 messages per second each, 1000 messages per
   second in total, for 60 s (60 000 messages, QoS 1). CPU time, peak memory, and the
   number of points stored in InfluxDB.
3. **Burst**: 10 000 messages per topic, 100 000 in total, sent as fast as `mosquitto_pub`
   can (the broker has them all within about a second). Time until the last point is
   stored, CPU time, peak memory, and points stored.

Memory is the resident set size from `ps`, sampled every 0.5 s. [loadgen.py](loadgen.py)
generates the payloads from a fixed seed, so every bridge gets the same messages. The
number of messages the broker received is read from `$SYS` after each phase, and a run
warns if any are missing. Mosquitto runs with defaults except `max_queued_messages 0`, so
that the broker never drops queued messages.

Variants measured: `sinqtt`, `telegraf` (official binary, [telegraf.conf](telegraf.conf)),
`telegraf-tuned` (official binary, [telegraf-tuned.conf](telegraf-tuned.conf)) and
`telegraf-custom` (Telegraf built from the same release with
[`custom_builder`](https://github.com/influxdata/telegraf/tree/master/tools/custom_builder)
and `telegraf.conf`, so that it contains only the plugins used).

Versions: sinqtt 1.1.0 and the version after it, Telegraf 1.40.4, Mosquitto 2.1.4, InfluxDB 3
Core 3.12.3, macOS on an Apple M5 Pro with 48 GB of memory.

## Running it

```bash
cargo build --release
cd bench/telegraf
TELEGRAF=/path/to/telegraf ./check.sh
TELEGRAF=/path/to/telegraf RUNS=3 ./run.sh
```

For the CPU comparison (idle baseline first, then the load runs):

```bash
TELEGRAF=/path/to/telegraf TOOLS="sinqtt telegraf" MODE=idle RUNS=2 ./cpu.sh
TELEGRAF=/path/to/telegraf TOOLS="sinqtt telegraf" MODE=load RUNS=5 ./cpu.sh
```

`TOOLS` can also include `sinqtt-2t` (two Tokio worker threads), `telegraf-custom`
(`TELEGRAF_CUSTOM`), and `NAME=/path/to/sinqtt` for any other sinqtt build, such as a
release or another optimization level.

To include a custom Telegraf build:

```bash
git clone --depth 1 --branch v1.40.4 https://github.com/influxdata/telegraf.git telegraf-src
cd telegraf-src
make build_tools
./tools/custom_builder/custom_builder --config /path/to/sinqtt/bench/telegraf/telegraf.conf
# then, in bench/telegraf:
TELEGRAF=/path/to/telegraf TELEGRAF_CUSTOM=/path/to/telegraf-src/telegraf \
    TOOLS="sinqtt telegraf telegraf-tuned telegraf-custom" RUNS=3 ./run.sh
```

Requirements: macOS (for `/usr/bin/time -l`, `ps` and `caffeinate`), `mosquitto`,
`mosquitto_pub`, `mosquitto_sub`, `influxdb3`, `python3`, `perl` and `bc` on the `PATH`, and the
ports 18830 and 18181 free. Results are appended to
`$WORK/results.tsv` (a temporary directory by default). One run of all four variants takes
about 10 minutes.
