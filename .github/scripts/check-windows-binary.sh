#!/usr/bin/env bash
# Check that a Windows program includes the C runtime (see .cargo/config.toml).
# Usage: check-windows-binary.sh <program>
set -euo pipefail

if [ ! -s "$1" ]; then
  echo "::error::$1 does not exist"
  exit 1
fi
# The names of the libraries that a program loads are plain text in it.
if grep -qai 'VCRUNTIME[0-9_]*\.dll' "$1"; then
  echo "::error::$1 needs the Visual C++ Redistributable"
  exit 1
fi
echo "$1 needs no Visual C++ Redistributable"
