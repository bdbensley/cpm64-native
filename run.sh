#!/bin/bash
# Boot the native 64-bit CP/M OS in QEMU, interactively.
# Serial console on stdio (type at the A> prompt). BYE shuts down.
# Ctrl-A X quits the QEMU monitor if you get stuck.
set -e
cd "$(dirname "$0")"
./build.sh
exec ./target/debug/runner
