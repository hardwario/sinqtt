#!/usr/bin/env python3
"""Print MQTT payloads, one per line, for `mosquitto_pub -l`.

The same seed gives the same payloads, so both bridges get identical input.
"""

import argparse
import json
import random
import sys
import time

parser = argparse.ArgumentParser()
parser.add_argument("kind", choices=["temperature", "chester"])
parser.add_argument("--count", type=int, required=True)
parser.add_argument("--rate", type=float, default=0, help="messages per second; 0 sends as fast as possible")
parser.add_argument("--seed", type=int, default=1)
args = parser.parse_args()

rnd = random.Random(args.seed)
start = time.monotonic()
for i in range(args.count):
    temperature = round(rnd.uniform(15, 30), 2)
    if args.kind == "temperature":
        line = f"{temperature:.2f}"
    else:
        line = json.dumps({
            "battery": {"voltage": round(rnd.uniform(3.0, 3.7), 2)},
            "thermometer": {"temperature": temperature},
            "rssi": rnd.randint(-110, -50),
        })
    sys.stdout.write(line + "\n")
    if args.rate:
        sys.stdout.flush()
        delay = start + (i + 1) / args.rate - time.monotonic()
        if delay > 0:
            time.sleep(delay)
sys.stdout.flush()
