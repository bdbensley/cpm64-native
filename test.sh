#!/bin/bash
# Automated QEMU test for the native 64-bit CP/M OS.
# Builds everything, boots QEMU headless, drives the OS over the
# serial console (DIR, TYPE HELLO.TXT, HELLO, DRIVES, B: switching
# with a SAVE on B:, DIR B:, absent-drive Z:, BYE), and asserts the
# expected output. Exits 0 on success, non-zero on failure.
set -e
cd "$(dirname "$0")"
./build.sh
exec python3 tests/drive_test.py
