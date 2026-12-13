#!/usr/bin/env bash
# Measures the CPU work of each bridge for the same messages: instructions
# retired, cycles and CPU time over the whole life of the process, from
# /usr/bin/time -l (macOS). Instructions do not depend on whether the process
# ran on a performance or an efficiency core, or at which clock speed, so they
# vary much less between runs than CPU time does.
#
# Each measurement starts the bridge with a fresh Mosquitto and InfluxDB, sends
# RATE messages per second per stream for SECONDS_LOAD, waits until every point
# is stored, and stops the bridge. MODE=idle runs it for as long without
# messages, which gives the cost of starting and idling to subtract.
# Results are appended to $WORK/cpu.tsv.
set -euo pipefail
source "$(dirname "$0")/lib.sh"

RUNS=${RUNS:-5}
RATE=${RATE:-100}
SECONDS_LOAD=${SECONDS_LOAD:-30}
# sinqtt; sinqtt-2t (TOKIO_WORKER_THREADS=2); telegraf; telegraf-custom
# (TELEGRAF_CUSTOM); and NAME=/path/to/sinqtt for any other sinqtt build.
TOOLS=${TOOLS:-"sinqtt telegraf"}
MODE=${MODE:-load}

measure() {
    local tool=$1 run=$2 db=telegraf cmd env=() timefile tpid count want stored
    if [[ $tool == *=* ]]; then
        db=sinqtt cmd=("${tool#*=}" -c "$HERE/sinqtt.yml")
        tool=${tool%%=*}
    else
        case $tool in
            sinqtt) db=sinqtt cmd=("$SINQTT" -c "$HERE/sinqtt.yml") ;;
            sinqtt-2t) db=sinqtt env=(TOKIO_WORKER_THREADS=2) cmd=("$SINQTT" -c "$HERE/sinqtt.yml") ;;
            telegraf) cmd=("$TELEGRAF" --config "$HERE/telegraf.conf") ;;
            telegraf-custom) cmd=("${TELEGRAF_CUSTOM:?set TELEGRAF_CUSTOM}" --config "$HERE/telegraf.conf") ;;
            *) echo "unknown tool $tool" >&2; return 1 ;;
        esac
    fi
    timefile=$WORK/cpu-$tool-$MODE-$run-time.txt
    start_services
    env ${env[@]+"${env[@]}"} /usr/bin/time -l -o "$timefile" "${cmd[@]}" >"$WORK/cpu-$tool-$MODE-$run.log" 2>&1 &
    tpid=$!
    sleep 3

    local delivered=0
    stored=0
    if [[ $MODE == idle ]]; then
        sleep $((SECONDS_LOAD + 8))
    else
        count=$((RATE * SECONDS_LOAD))
        want=$((2 * STREAMS * count))
        publish 1 "$count" "$RATE"
        wait_publishers
        delivered=$(broker_received)
        read -r stored _ < <(wait_for_points "$db" "$want" 30)
        ((delivered == want)) || echo "WARNING: the broker received $delivered of $want messages" >&2
    fi

    kill -TERM "$(pgrep -P "$tpid")"
    wait "$tpid" || true
    stop_services

    awk -v tool="$tool" -v mode="$MODE" -v run="$run" -v msgs="$delivered" -v stored="$stored" '
        / real / { real = $1; user = $3; sys = $5 }
        /instructions retired/ { instr = $1 }
        /cycles elapsed/ { cycles = $1 }
        END {
            printf "%s\t%s\t%s\t%d\t%d\t%.1f\t%.3f\t%.3f\t%.2f\t%.2f\n",
                tool, mode, run, msgs, stored, real, instr / 1e9, cycles / 1e9, user, sys
        }' "$timefile" | tee -a "$WORK/cpu.tsv"
}

HEADER=$'tool\tmode\trun\tmessages\tstored\treal_s\tinstructions_g\tcycles_g\tuser_s\tsys_s'
[[ -s $WORK/cpu.tsv ]] || echo "$HEADER" >"$WORK/cpu.tsv"
echo "$HEADER"
for run in $(seq "$RUNS"); do
    for tool in $TOOLS; do measure "$tool" "$run"; done
done
echo "Results: $WORK/cpu.tsv"
