#!/usr/bin/env bash
# Checks that a Linux binary needs no newer glibc than intended, and starts with it.
#
#   check-linux-binary.sh target/aarch64-unknown-linux-gnu/release/sinqtt aarch64-unknown-linux-gnu
set -euo pipefail
# shellcheck source-path=SCRIPTDIR
source "$(dirname "$0")/glibc.sh"

binary=$1
target=$2
case $target in
    x86_64-*) platform=linux/amd64 ;;
    aarch64-*) platform=linux/arm64 ;;
    armv7-*) platform=linux/arm/v7 ;;
    *) echo "::error::Unknown target $target"; exit 1 ;;
esac

needed=$(readelf --version-info --wide "$binary" | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -n 1)
echo "$binary needs $needed"
if [[ $(printf '%s\n' "$needed" "GLIBC_$MIN_GLIBC" | sort -V | tail -n 1) != "GLIBC_$MIN_GLIBC" ]]; then
    echo "::error::$binary needs $needed, but it has to run with glibc $MIN_GLIBC"
    exit 1
fi

expected="sinqtt $(grep -m1 '^version = ' Cargo.toml | cut -d'"' -f2)"
version=$(docker run --rm --platform "$platform" --network none \
    -v "$(realpath "$binary"):/sinqtt:ro" "$MIN_GLIBC_IMAGE" /sinqtt --version)
echo "On $MIN_GLIBC_IMAGE ($platform): $version"
if [[ $version != "$expected" ]]; then
    echo "::error::Expected '$expected'"
    exit 1
fi
