#!/usr/bin/env python3
"""Drive the native CP/M OS in QEMU over the serial console and assert
the expected behaviour. Used by test.sh (two-drive) and
test-install.sh (single-drive, usb).

Modes (--mode):
  two-drive     boot.img as IDE index 0 + cpm.img as IDE index 1
                (the classic setup). Default; this is what test.sh runs.
  single-drive  only the install image (disk/install.img) as IDE
                index 0. The kernel must find the CP/M filesystem at
                the fixed install offset on drive 0 and use it
                persistently: the session saves a file, and a second
                boot of the same image must still list it.
  usb           the install image as a QEMU USB storage device, no IDE
                drives. The kernel must come up on the embedded RAM
                disk (it has no USB driver) and DIR/TYPE/HELLO work.

In single-drive and usb modes the image is copied to a scratch file
first, so the pristine disk/install.img is never mutated.

Each session drives the CCP over serial and asserts the expected
strings appear and the kernel did not panic. Sessions cover DIR,
TYPE HELLO.TXT, HELLO, the DRIVES listing, B: drive switching
(with a SAVE on B: read back via DIR B: from A:), an absent-drive
Z: check, and BYE; single-drive also proves A: persistence across
a reboot. Exits 0 on success, 1 on failure.
"""

import argparse
import os
import re
import shutil
import subprocess
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BOOT_IMG = os.path.join(ROOT, "disk", "boot.img")
CPM_IMG = os.path.join(ROOT, "disk", "cpm.img")
INSTALL_IMG = os.path.join(ROOT, "disk", "install.img")
OVMF_CODE = "/usr/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS = "/usr/share/OVMF/OVMF_VARS_4M.fd"

BASE_EXPECTED = [
    ("banner", "CP/M 64 v0.2.0"),
    ("prompt", "A>"),
    ("dir hello.txt", "HELLO.TXT"),
    ("dir readme.txt", "README.TXT"),
    ("dir hello program", "HELLO"),
    ("type hello.txt", "Hello from drive A!"),
    ("hello program", "Hello from native CP/M!"),
]

FORBIDDEN = [
    "KERNEL PANIC",
    "panicked",
]

# (mode, boot-message substring, extra per-session expectations)
MODE_DISK_MSG = {
    "two-drive": "Disk: ATA CP/M filesystem found (drive A:)",
    "single-drive": "Disk: ATA CP/M filesystem found on install image, ATA drive 0 (drive A:)",
    "usb": "Disk: no CP/M filesystem on ATA; using embedded RAM disk (changes lost on reboot)",
}


def run_session(label, qemu_args, commands, expected, prompt_timeout=60):
    """Boot QEMU once, run `commands` at the CCP, expect BYE to exit.
    Returns (output_text, failures)."""
    vars_copy = f"/tmp/cpm64-test-ovmf-vars-{label}.fd"
    shutil.copyfile(OVMF_VARS, vars_copy)

    cmd = [
        "qemu-system-x86_64",
        "-m", "128",
        "-drive", f"if=pflash,format=raw,unit=0,readonly=on,file={OVMF_CODE}",
        "-drive", f"if=pflash,format=raw,unit=1,file={vars_copy}",
    ] + qemu_args + [
        "-serial", "stdio",
        "-display", "none",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
    ]
    print(f"[{label}] starting QEMU:", " ".join(cmd))
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        cwd=ROOT,
    )

    output = []
    output_lock = threading.Lock()

    def reader():
        try:
            while True:
                chunk = proc.stdout.read(1)
                if not chunk:
                    break
                with output_lock:
                    output.append(chunk)
        except Exception:
            pass

    threading.Thread(target=reader, daemon=True).start()

    def text():
        with output_lock:
            return b"".join(output).decode("utf-8", "replace")

    def wait_for(needle, timeout=20):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if needle in text():
                return True
            if proc.poll() is not None:
                return False
            time.sleep(0.1)
        return False

    def send(line):
        print(f"[{label}] >>> {line}")
        try:
            proc.stdin.write((line + "\r").encode())
            proc.stdin.flush()
        except BrokenPipeError:
            pass
        time.sleep(0.5)

    failures = []

    if not wait_for("A>", prompt_timeout):
        print(f"[{label}] FAIL: timed out waiting for the A> prompt")
        print(f"---- [{label}] serial output so far ----")
        print(text())
        proc.kill()
        return text(), ["no A> prompt"]

    print(f"[{label}] OK: A> prompt")
    for line in commands:
        send(line)
        time.sleep(1.0)

    try:
        rc = proc.wait(timeout=15)
        print(f"[{label}] QEMU exited with code {rc}")
    except subprocess.TimeoutExpired:
        print(f"[{label}] FAIL: QEMU did not exit after BYE")
        proc.kill()
        failures.append("qemu did not exit after BYE")

    out = text()
    print(f"---- [{label}] full serial output ----")
    print(out)
    print(f"---- end of [{label}] serial output ----")

    for name, needle in expected:
        if needle in out:
            print(f"[{label}] OK: {name} ({needle!r} found)")
        else:
            print(f"[{label}] FAIL: {name} ({needle!r} missing)")
            failures.append(name)

    for bad in FORBIDDEN:
        if bad in out:
            print(f"[{label}] FAIL: forbidden string present: {bad!r}")
            failures.append(f"forbidden: {bad}")

    # One prompt per command that returns to the CCP (BYE exits).
    # Prompts carry the current drive letter (A>, B>, ...).
    prompts = len(re.findall(r"[A-Z]>", out))
    if prompts >= len(commands):
        print(f"[{label}] OK: saw {prompts} prompts (CCP returned after each command)")
    else:
        print(f"[{label}] FAIL: only {prompts} prompts (expected >= {len(commands)})")
        failures.append("too few prompts")

    return out, failures


def main():
    ap = argparse.ArgumentParser(description="Drive CP/M 64 in QEMU over serial")
    ap.add_argument("--mode", choices=["two-drive", "single-drive", "usb"],
                    default="two-drive")
    ap.add_argument("--image", default=INSTALL_IMG,
                    help="install image for single-drive/usb modes (default: disk/install.img)")
    args = ap.parse_args()

    for path in (BOOT_IMG, CPM_IMG, OVMF_CODE, OVMF_VARS):
        if not os.path.exists(path):
            print(f"FAIL: missing {path} (run build.sh first)")
            return 1
    if args.mode in ("single-drive", "usb") and not os.path.exists(args.image):
        print(f"FAIL: missing {args.image} (run build.sh first)")
        return 1

    disk_msg = MODE_DISK_MSG[args.mode]
    failures = []

    if args.mode == "two-drive":
        qemu_args = [
            "-drive", f"file={BOOT_IMG},format=raw,if=ide,index=0",
            "-drive", f"file={CPM_IMG},format=raw,if=ide,index=1",
        ]
        _, f = run_session(
            "two-drive", qemu_args,
            ["DIR", "SAVE 1 EARLY.BIN", "TYPE HELLO.TXT", "HELLO", "DRIVES", "B:", "DIR",
             "SAVE 1 BTEST.BIN", "DIR", "A:", "DIR B:", "Z:", "BYE"],
            BASE_EXPECTED + [
                ("disk source", disk_msg),
                ("early save fails cleanly", "Save failed"),
                ("drive B boot line", "Drive B: embedded RAM disk"),
                ("drives A line", "A: ATA disk (ATA drive 1) [logged in] (current)"),
                ("drives B line", "B: RAM disk (embedded RAM disk)"),
                ("B prompt", "B>"),
                ("saved on B", "BTEST.BIN"),
                ("absent drive Z", "No drive Z:"),
            ],
        )
        failures += f

    elif args.mode == "single-drive":
        # Work on a scratch copy: the session writes to the disk, and
        # the pristine install image must stay untouched.
        work = "/tmp/cpm64-single-drive-test.img"
        shutil.copyfile(args.image, work)
        print(f"single-drive: testing on scratch copy {work}")
        qemu_args = [
            "-drive", f"file={work},format=raw,if=ide,index=0",
        ]
        expected = BASE_EXPECTED + [
            ("disk source", disk_msg),
            ("drive B boot line", "Drive B: embedded RAM disk"),
            ("saved file listed", "TEST.BIN"),
            ("saved on B listed", "BTEST.BIN"),
        ]
        _, f = run_session(
            "single-drive", qemu_args,
            ["DIR", "TYPE HELLO.TXT", "HELLO", "SAVE 1 TEST.BIN", "DIR",
             "B:", "SAVE 1 BTEST.BIN", "A:", "DIR B:", "BYE"],
            expected,
        )
        failures += f
        # Second boot of the SAME image: the saved file must survive
        # (proves the ATA disk at the install offset is persistent).
        if not failures:
            _, f2 = run_session(
                "single-drive-reboot", qemu_args,
                ["DIR", "BYE"],
                [("disk source", disk_msg),
                 ("saved file survived reboot", "TEST.BIN")],
            )
            failures += f2

    elif args.mode == "usb":
        work = "/tmp/cpm64-usb-test.img"
        shutil.copyfile(args.image, work)
        print(f"usb: testing on scratch copy {work}")
        qemu_args = [
            "-usb",
            "-drive", f"id=usbstick,file={work},format=raw,if=none",
            "-device", "usb-storage,drive=usbstick",
        ]
        _, f = run_session(
            "usb", qemu_args,
            ["DIR", "TYPE HELLO.TXT", "HELLO", "B:", "TYPE BDRIVE.TXT", "A:", "BYE"],
            BASE_EXPECTED + [
                ("disk source", disk_msg),
                ("drive B boot line", "Drive B: blank RAM disk"),
                ("B prompt", "B>"),
                ("B drive seed file", "Drive B: is a RAM disk."),
            ],
            prompt_timeout=90,
        )
        failures += f

    if failures:
        print(f"RESULT: FAIL ({len(failures)} failure(s))")
        return 1
    print("RESULT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
