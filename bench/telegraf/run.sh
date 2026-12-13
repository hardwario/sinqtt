#!/usr/bin/env bash
# Measures sinqtt and Telegraf on the same load, one after the other, each with
# a fresh Mosquitto and InfluxDB 3 Core:
#   idle    memory after start, with no messages
#   steady  RATE messages per second per stream for STEADY_SECONDS
#   burst   BURST messages per stream, sent as fast as possible
# There are 2 * STREAMS streams (topics). Results are appended to $WORK/results.tsv.
set -euo pipefail
source "$(dirname "$0")/lib.sh"

RUNS=${RUNS:-1}
IDLE_SECONDS=${IDLE_SECONDS:-20}
RATE=${RATE:-100}
STEADY_SECONDS=${STEADY_SECONDS:-60}
BURST=${BURST:-10000}
# sinqtt; telegraf (defaults); telegraf-tuned (batching like sinqtt);
# telegraf-custom (TELEGRAF_CUSTOM, a build with only the plugins it uses)
TOOLS=${TOOLS:-"sinqtt telegraf telegraf-tuned"}

# Resident memory (KiB) and CPU time (seconds) of process $1.
usage() {
    ps -o rss=,time= -p "$1" | awk '{
        n = split($2, p, ":"); s = 0
        for (i = 1; i <= n; i++) s = s * 60 + p[i]
        printf "%d %.2f\n", $1, s }'
}

# Peak RSS in MiB between times $2 and $3 in sample file $1.
peak_rss() { awk -v a="$2" -v b="$3" '$1 >= a && $1 <= b && $2 > m { m = $2 } END { printf "%.1f", m / 1024 }' "$1"; }

run_tool() {
    local tool=$1 run=$2 db=telegraf pid tpid samples log cmd
    samples=$WORK/$tool-$run-samples.txt
    log=$WORK/$tool-$run.log
    case $tool in
        sinqtt) db=sinqtt cmd=("$SINQTT" -c "$HERE/sinqtt.yml") ;;
        telegraf) cmd=("$TELEGRAF" --config "$HERE/telegraf.conf") ;;
        telegraf-tuned) cmd=("$TELEGRAF" --config "$HERE/telegraf-tuned.conf") ;;
        telegraf-custom) cmd=("${TELEGRAF_CUSTOM:?set TELEGRAF_CUSTOM}" --config "$HERE/telegraf.conf") ;;
        *) echo "unknown tool $tool" >&2; return 1 ;;
    esac
    start_services
    /usr/bin/time -l -o "$WORK/$tool-$run-time.txt" "${cmd[@]}" >"$log" 2>&1 &
    tpid=$!
    sleep 1
    pid=$(pgrep -P "$tpid")
    (while kill -0 "$pid" 2>/dev/null; do echo "$(now) $(usage "$pid")"; sleep 0.5; done) >"$samples" 2>/dev/null &
    local sampler=$!

    sleep "$IDLE_SECONDS"
    local idle_rss cpu0 cpu1 cpu2 t0 t1 t2 r
    read -r idle_rss cpu0 < <(usage "$pid")

    # Steady load
    local steady_n=$((RATE * STEADY_SECONDS)) steady_want steady_got
    steady_want=$((2 * STREAMS * steady_n))
    t0=$(now)
    publish 1 "$steady_n" "$RATE"
    wait_publishers
    local steady_delivered
    steady_delivered=$(broker_received)
    read -r steady_got t1 < <(wait_for_points "$db" "$steady_want" 30)
    read -r _ cpu1 < <(usage "$pid")

    # Burst
    local burst_want burst_got
    burst_want=$((2 * STREAMS * BURST))
    t2=$(now)
    publish 1000 "$BURST" 0
    wait_publishers
    local burst_delivered
    burst_delivered=$(($(broker_received) - steady_delivered))
    read -r burst_got t3 < <(wait_for_points "$db" $((steady_got + burst_want)) 30)
    read -r _ cpu2 < <(usage "$pid")
    burst_got=$((burst_got - steady_got))

    kill -TERM "$pid"
    wait "$tpid" || true
    kill "$sampler" 2>/dev/null || true
    stop_services

    local max_rss
    max_rss=$(awk '/maximum resident set size/ { printf "%.1f", $1 / 1048576 }' "$WORK/$tool-$run-time.txt")
    if ((steady_delivered != steady_want || burst_delivered != burst_want)); then
        echo "WARNING: the broker received $steady_delivered of $steady_want steady" \
            "and $burst_delivered of $burst_want burst messages" >&2
    fi
    r=$(printf '%s\t%s\t%.1f\t%d\t%d\t%.2f\t%s\t%d\t%d\t%.1f\t%.2f\t%s\t%s' \
        "$tool" "$run" "$(echo "$idle_rss / 1024" | bc -l)" \
        "$steady_delivered" "$steady_got" "$(echo "$cpu1 - $cpu0" | bc -l)" "$(peak_rss "$samples" "$t0" "$t1")" \
        "$burst_delivered" "$burst_got" "$(echo "$t3 - $t2" | bc -l)" \
        "$(echo "$cpu2 - $cpu1" | bc -l)" "$(peak_rss "$samples" "$t2" "$t3")" "$max_rss")
    echo "$r" >>"$WORK/results.tsv"
    echo "$r"
}

HEADER=$'tool\trun\tidle_mib\tsteady_msgs\tsteady_stored\tsteady_cpu_s\tsteady_peak_mib\tburst_msgs\tburst_stored\tburst_done_s\tburst_cpu_s\tburst_peak_mib\tmax_rss_mib'
[[ -s $WORK/results.tsv ]] || echo "$HEADER" >"$WORK/results.tsv"
echo "$HEADER"
for run in $(seq "$RUNS"); do
    for tool in $TOOLS; do run_tool "$tool" "$run"; done
done
echo "Results: $WORK/results.tsv"
