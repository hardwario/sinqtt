# shellcheck shell=bash
# Shared helpers for check.sh and run.sh. Source it; do not run it.

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SINQTT=${SINQTT:-$HERE/../../target/release/sinqtt}
TELEGRAF=${TELEGRAF:?set TELEGRAF to the path of the telegraf binary}
WORK=${WORK:-$(mktemp -d)}
STREAMS=${STREAMS:-5}   # devices per message kind

export MQTT_PORT=18830 INFLUX_PORT=18181 INFLUX_TOKEN=bench
INFLUX_URL=http://127.0.0.1:$INFLUX_PORT
PIDS=()

now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }

cleanup() {
    ((${#PIDS[@]})) || return 0
    kill "${PIDS[@]}" 2>/dev/null || true
    wait "${PIDS[@]}" 2>/dev/null || true
}
trap cleanup EXIT

# Keep the Mac from sleeping while the script runs: sleep stops the clock-based
# waits from working and stretches wall-clock times. caffeinate exits with the
# script, so it is not in PIDS.
if command -v caffeinate >/dev/null; then
    caffeinate -i -w $$ &
fi

start_services() {
    mosquitto -c "$HERE/mosquitto.conf" >"$WORK/mosquitto.log" 2>&1 &
    PIDS+=($!)
    influxdb3 serve --node-id bench --object-store memory --without-auth \
        --http-bind "127.0.0.1:$INFLUX_PORT" >"$WORK/influxdb.log" 2>&1 &
    PIDS+=($!)
    for _ in $(seq 100); do
        curl -fs "$INFLUX_URL/health" >/dev/null 2>&1 && return 0
        sleep 0.2
    done
    echo "InfluxDB did not start; see $WORK/influxdb.log" >&2
    return 1
}

stop_services() {
    cleanup
    PIDS=()
}

# Points stored in database $1, over both measurements.
count_points() {
    local total=0 n m
    for m in temperature chester; do
        n=$(influxdb3 query -H "$INFLUX_URL" -d "$1" --format csv \
            "SELECT count(*) AS n FROM $m" 2>/dev/null | sed -n 2p)
        [[ $n =~ ^[0-9]+$ ]] || n=0
        total=$((total + n))
    done
    echo "$total"
}

# Waits until database $1 holds $2 points, or until the count has not grown
# for $3 seconds. Prints the count and the time it last grew.
wait_for_points() {
    local db=$1 want=$2 idle_limit=$3 n last=-1 changed
    changed=$(now)
    while :; do
        n=$(count_points "$db")
        if ((n != last)); then last=$n; changed=$(now); fi
        if ((n >= want)); then break; fi
        if perl -e "exit !($(now) - $changed > $idle_limit)"; then break; fi
        sleep 0.25
    done
    echo "$n $changed"
}

# Publishes $2 messages per stream at $3 messages per second (0 = no limit),
# with seed offset $1, in the background. wait_publishers waits for them.
# mosquitto_pub -l exits at the end of its input without sending the QoS 1
# messages it still has queued, so the input stays open for a few more seconds.
publish() {
    local seed=$1 count=$2 rate=$3 i
    PUB_PIDS=()
    for i in $(seq "$STREAMS"); do
        { python3 "$HERE/loadgen.py" temperature --count "$count" --rate "$rate" --seed $((seed + i)); sleep 3; } |
            mosquitto_pub -h 127.0.0.1 -p "$MQTT_PORT" -q 1 -l -t "node/dev$i/thermometer/0/temperature" &
        PUB_PIDS+=($!)
        { python3 "$HERE/loadgen.py" chester --count "$count" --rate "$rate" --seed $((seed + 100 + i)); sleep 3; } |
            mosquitto_pub -h 127.0.0.1 -p "$MQTT_PORT" -q 1 -l -t "chester/dev$i/data" &
        PUB_PIDS+=($!)
    done
}

wait_publishers() { wait "${PUB_PIDS[@]}"; }

# PUBLISH packets the broker has received since it started ($SYS topics are
# updated every second, see mosquitto.conf).
broker_received() {
    sleep 2
    mosquitto_sub -h 127.0.0.1 -p "$MQTT_PORT" -C 1 -W 5 -t "\$SYS/broker/publish/messages/received"
}
