#!/bin/bash
# QEMU verification for the install path (disk/install.img).
# Builds everything, then proves, in QEMU:
#   (b) single-drive boot: only install.img as IDE index 0 — the
#       kernel finds the CP/M filesystem at the fixed install offset
#       on drive 0, uses it persistently (SAVE a file, reboot, it is
#       still there), and DIR/TYPE/HELLO work.
#   (c) USB boot: install.img as a QEMU USB storage device, no IDE
#       drives — the kernel comes up on the embedded RAM disk and
#       DIR/TYPE/HELLO work.
# The classic two-drive setup is covered by test.sh (a).
# Exits 0 on success, non-zero on failure.
set -e
cd "$(dirname "$0")"
./build.sh
python3 tests/drive_test.py --mode single-drive
python3 tests/drive_test.py --mode usb
echo "RESULT: test-install.sh PASS (single-drive + usb)"
