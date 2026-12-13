#!/usr/bin/env bash
# Runs sinqtt and Telegraf side by side on the same messages and checks that
# they write the same points (apart from timestamps).
set -euo pipefail
source "$(dirname "$0")/lib.sh"

start_services
"$SINQTT" -c "$HERE/sinqtt.yml" >"$WORK/check-sinqtt.log" 2>&1 &
PIDS+=($!)
"$TELEGRAF" --config "$HERE/telegraf.conf" >"$WORK/check-telegraf.log" 2>&1 &
PIDS+=($!)
sleep 5

COUNT=20
publish 1 "$COUNT" 50
wait_publishers
want=$((2 * STREAMS * COUNT))
echo "sinqtt:   $(wait_for_points sinqtt "$want" 15 | cut -d" " -f1) of $want points"
echo "telegraf: $(wait_for_points telegraf "$want" 15 | cut -d" " -f1) of $want points"

for db in sinqtt telegraf; do
    for m in temperature chester; do
        influxdb3 query -H "$INFLUX_URL" -d "$db" --format jsonl "SELECT * FROM $m" |
            python3 -c '
import json, sys
for line in filter(str.strip, sys.stdin):
    row = json.loads(line)
    row.pop("time", None)
    print(json.dumps(row, sort_keys=True))' | sort
    done >"$WORK/rows-$db.txt"
done

if diff -u "$WORK/rows-sinqtt.txt" "$WORK/rows-telegraf.txt" >"$WORK/rows.diff"; then
    echo "OK: both wrote the same $(wc -l <"$WORK/rows-sinqtt.txt" | tr -d ' ') rows"
    head -n 2 "$WORK/rows-sinqtt.txt"
    grep -m 1 temperature "$WORK/rows-sinqtt.txt" || true
else
    echo "DIFFERENT: see $WORK/rows.diff"
    head -n 20 "$WORK/rows.diff"
    exit 1
fi
