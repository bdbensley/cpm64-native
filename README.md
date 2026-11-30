# CP/M 64 — a native 64-bit CP/M in Rust

A bootable x86-64 operating system that **is** CP/M, rewritten for
64-bit. No emulation: the CCP (command processor), BDOS (file and
console API, CP/M 2.2 functions 0–37) and BIOS (hardware drivers) are
all native Rust running on the bare metal. Programs are native 64-bit
flat binaries that call the BDOS the CP/M way.

```
                       +------------------+
                       |  native program  |  flat binary, linked at 0x400100
                       |  (e.g. HELLO)    |  RBX = BDOS entry, RSP = fresh stack
                       +--------+---------+
                                | BDOS entry (RBX)  /  `ret` or function 0
                       +--------v---------+
                       |  CCP             |  prompt A>, DIR ERA REN TYPE SAVE
                       |  (crates/ccp)    |  USER, B:, BYE; runs programs
                       +--------+---------+
                                | BDOS functions 0-37
                       +--------v---------+
                       |  BDOS            |  FCB file ops, console I/O, DMA
                       |  (crates/bdos)   |  works on a `Disk` trait object
                       +--------+---------+
                       |  cpmfs           |  CP/M filesystem: 32-byte dir
                       |  (crates/cpmfs)  |  entries, extents, 128-byte records
                       +--------+---------+
                       |  BIOS            |  serial COM1, framebuffer console,
                       |  (crates/bios)   |  PS/2 keyboard, ATA PIO disk
                       +--------+---------+
                       |  kernel          |  bootloader entry, frame allocator,
                       |  (crates/kernel) |  heap, page-table mapping, program
                       |                  |  loader + context switch
                       +------------------+
```

## What each crate does

| Crate | Description |
|---|---|
| `crates/kernel` | The bootable kernel (`no_std`, `no_main`, `x86_64-unknown-none`). Entry via the `bootloader` crate, panic handler, frame allocator + heap, dual console, ATA/RAM disk selection, global BDOS, BDOS entry, program loader and context switch, CCP loop. |
| `crates/cpmfs` | CP/M filesystem (`no_std` + `alloc`, host-testable). `Disk` trait, `RamDisk`, `CpmFs` (format/mount/list/create/read/write/delete/rename), 32-byte directory entries, extents, 128-byte records. |
| `crates/bios` | Hardware drivers (`no_std` + `alloc`). Serial COM1 (`uart_16550`), framebuffer text console (`font8x8`, host-testable `TextGrid`), PS/2 keyboard (set-1 scancodes, shift/caps), ATA PIO LBA28 disk. |
| `crates/bdos` | CP/M 2.2 BDOS functions 0–37 (`no_std` + `alloc`, host-testable). FCB handling, console I/O, file open/close/search/read/write/make/delete/rename, random access, DMA, user number, disk select. Works on any `Disk` via the `cpmfs` trait. |
| `crates/ccp` | Console Command Processor (`no_std` + `alloc`, host-testable). Prompt `A>`, built-ins DIR/ERA/REN/TYPE/SAVE/USER, drive switching, BYE, and program running. Generic over a `System` trait the kernel implements on top of the BDOS. |
| `crates/cpm64-sys` | User library for native programs (`no_std`). `_start` (captures RBX), `bdos()` call wrapper, `print_str`/`print_char`/`read_char`/`read_line`, FCB file helpers, `exit`. |
| `crates/hello` | Demo native program. Prints `Hello from native CP/M!` via BDOS function 9 and exits via function 0. Built as a flat binary. |
| `crates/runner` | Host tool. Builds the UEFI disk image from the kernel (bootloader crate) and launches QEMU. |
| `tools/mkdisk` | Host tool. Builds an 8 MiB CP/M disk image (`disk/cpm.img`) with the seed files (HELLO.TXT, README.TXT, HELLO). |
| `tools/mkinstall` | Host tool. Builds the single install image (`disk/install.img`): the UEFI boot image plus the CP/M filesystem at a fixed LBA offset, with the GPT extended and the backup GPT relocated. |

## On-disk format (CP/M filesystem)

Documented in `crates/cpmfs/src/lib.rs`; summary:

* 512-byte sectors, 128-byte records, 2048-byte blocks, 8 MiB disk (16384 sectors).
* Sector 0: superblock, magic `CPM64FS\0` (total sectors 16384, block size 2048, 64 directory entries, data starts at sector 5).
* Sectors 1–4: directory, 64 entries × 32 bytes (classic CP/M layout: user, 8-char name, 3-char ext, extent, record count, 8 × 2-byte block numbers).
* Block N lives at sector 5 + N·4. Extent = 8 blocks = 16 KiB = 128 records.
* `file_size` is record-rounded (total records × 128); reads past the written bytes in the last record return zeros.
* Deviation: the superblock stores `total_blocks = 4095`, but only blocks 1–4093 are usable — block 0 is the "unused" sentinel in directory entries, and block 4094 would need sector 16384, past the end of the disk. `free_blocks()` on a fresh disk reports 4093.

## Build

Prerequisites (installed by `apt` on Debian/Ubuntu; Rust via rustup):

```sh
apt-get install -y qemu-system-x86 ovmf
rustup toolchain install nightly
rustup component add --toolchain nightly llvm-tools-preview rust-src
rustup target add --toolchain nightly x86_64-unknown-none
```

Build everything (hello program → disk image → kernel → UEFI image):

```sh
./build.sh
```

This produces `disk/hello.bin`, `disk/cpm.img` (8 MiB CP/M disk),
`disk/boot.img` (UEFI boot image) and `disk/install.img` (single
install image — boot image + CP/M disk in one GPT disk, see
[Install on real hardware](#install-on-real-hardware)).

## Run

```sh
./run.sh
```

Boots QEMU interactively (serial console on stdio, no graphical
display). Type at the `A>` prompt; `BYE` shuts QEMU down cleanly.
Ctrl-A X quits the QEMU monitor if you get stuck.

```
CP/M 64 -- native 64-bit CP/M
Booting...
Disk: ATA CP/M filesystem found (drive A:)

CP/M 64  --  native 64-bit CP/M
(C) 2026 Bensley Computers. Type DIR to list files, HELLO to run the demo.
A>DIR
HELLO  HELLO.TXT  README.TXT
A>TYPE HELLO.TXT
Hello from drive A!
This is a sample text file for TYPE.

A>HELLO
Hello from native CP/M!
A>BYE
```

## Install on real hardware

The OS runs on real UEFI hardware from a single USB stick (or an
internal SATA drive). One image carries everything: the bootloader +
kernel on the EFI system partition, and the CP/M filesystem at a
fixed offset on the same disk.

### Build the install image

```sh
./build.sh        # also produces disk/install.img (136 MiB)
```

### Write it to a USB stick

```sh
lsblk                          # find your stick, e.g. /dev/sdb
sudo ./install-usb.sh /dev/sdb
```

The script shows `lsblk` for the target, makes you type the device
name back to confirm (or pass `--yes`), then writes the image with
`dd bs=4M conv=fsync` and `sync`. For an internal SATA drive instead:

```sh
sudo ./install-disk.sh /dev/sda
```

**Safety warnings — read before running the installer:**

* The installer **destroys all data on the target device**. There is
  no default device: you must name it on the command line.
* It refuses to run on a partition (e.g. `/dev/sdb1`), on a device
  that is not a block device, and on the device holding the root
  filesystem or any system mountpoint (`/`, `/usr`, `/var`, `/home`,
  `/boot`, …). It unmounts other mounted partitions on the target
  (e.g. an auto-mounted USB) before writing.
* It cannot protect you from naming the *wrong* whole disk. Check
  `lsblk` (size, model, existing partitions) before confirming.
  If in doubt, unplug every USB stick except the target and re-run
  `lsblk`.

### Boot it

Plug the stick in, boot the machine, pick the stick in the UEFI boot
menu (or set it as the first boot device). **Secure Boot must be
off** — the kernel is not signed. You should see:

```
CP/M 64 -- native 64-bit CP/M
Booting...
Disk: no CP/M filesystem on ATA; using embedded RAM disk (changes lost on reboot)

CP/M 64  --  native 64-bit CP/M
(C) 2026 Bensley Computers. Type DIR to list files, HELLO to run the demo.
A>
```

On a machine with a SATA drive in IDE/legacy mode that also carries
a CP/M filesystem (e.g. the install image written to the internal
drive), the disk line instead says the ATA filesystem was found, and
files you save persist across reboots.

### The fixed offset — why the CP/M disk lives at LBA 262144

The kernel has **no USB driver**: it can only talk to ATA (IDE ports
`0x1F0`). So it cannot read a filesystem off the USB stick at
runtime. The install image solves this two ways:

1. **Embedded RAM disk.** The full 8 MiB CP/M image is compiled into
   the kernel (`include_bytes!`). The bootloader already loads the
   kernel into RAM, so this works on any UEFI machine regardless of
   boot device. Writes live in RAM only — **lost on reboot**.
2. **ATA probing at a fixed offset.** The same image also carries
   the CP/M filesystem at a fixed LBA, so a machine with an ATA/SATA
   disk in IDE/legacy mode can use it persistently (see
   [Disk selection at boot](#disk-selection-at-boot)).

The offset is **LBA 262144 (128 MiB)** — `INSTALL_CPM_LBA` in
`crates/cpmfs/src/lib.rs`, the single source of truth shared by
`tools/mkinstall` (builds the image) and the kernel (probes it).
128 MiB is far beyond the boot image size (the EFI system partition
is ~15 MiB once the kernel embeds the 8 MiB CP/M image), so the
offset stays stable as the kernel grows. `mkinstall` refuses to
build if the boot image ever outgrows it.

Install image layout (512-byte sectors, 278561 total = 136 MiB):

| LBA range | Contents |
|---|---|
| 0 | Protective MBR |
| 1 | Primary GPT header |
| 2–33 | Primary partition entries |
| 34–~30753 | Partition 1: EFI system partition (bootloader + kernel) |
| ~30754–262143 | Zero padding |
| 262144–278527 | Partition 2: CP/M filesystem (`CPM64FS`, 8 MiB) |
| 278528–278559 | Backup partition entries |
| 278560 | Backup GPT header |

The 33 sectors after the CP/M filesystem hold the relocated backup
GPT, so the backup GPT never overlaps the filesystem: the CP/M
partition's last LBA is exactly the last usable LBA.

### Remaining real-hardware caveats

* **UEFI only, Secure Boot off.** No legacy BIOS boot, no signed
  kernel.
* **USB sticks are boot-only.** The kernel has no USB driver, so a
  USB stick can boot the OS but the OS cannot read or write it at
  runtime. Files saved on a USB-only machine live in the embedded
  RAM disk and are lost on reboot.
* **ATA needs IDE/legacy mode.** The SATA controller must expose
  the drive on the classic IDE ports (primary channel, `0x1F0`).
  Most modern machines run SATA in AHCI mode by default — look for
  an "IDE" / "Legacy" / "Compatibility" mode in the firmware setup.
  Without it, the OS boots on the RAM disk.
* **Single disk only.** The kernel mounts one disk (the first
  candidate that has a CP/M filesystem); drive letters A:–P: all
  map to it.
* **No keyboard/mouse beyond PS/2 + serial.** The console is the
  framebuffer + PS/2 keyboard (or serial COM1). USB keyboards work
  only if the firmware emulates PS/2 for them (most do, in the
  boot environment — once the OS is running, USB HID is not driven).
* **QEMU is not real hardware.** The install path is verified in
  QEMU (single-drive IDE and USB-storage boots — see below); real
  machines vary, especially firmware USB boot and SATA modes.

## Test

Host unit tests (cpmfs, bdos, ccp, bios, mkdisk, mkinstall):

```sh
cargo test -p cpmfs -p bdos -p ccp -p mkdisk -p mkinstall
cargo +nightly test -p bios   # bios needs nightly (x86_64 crate uses #![feature])
```

Automated QEMU test (boots the OS, drives it over serial: DIR, TYPE
HELLO.TXT, HELLO, BYE; asserts the expected output and no panic):

```sh
./test.sh
```

Install-path QEMU tests (single-drive IDE boot with persistence
across a reboot, and USB-storage boot on the embedded RAM disk):

```sh
./test-install.sh
```

## How to write a native program

1. Create a `no_std`, `no_main` binary crate depending on `cpm64-sys`:

```rust
#![no_std]
#![no_main]
use cpm64_sys::*;

#[no_mangle]
pub extern "C" fn main() -> i32 {
    print_str("Hello from native CP/M!\r\n");
    0
}
```

2. Link it at `0x400100` with a linker script (see
   `crates/hello/link.ld`): `ENTRY(_start)`, `. = 0x400100;`, and put
   `.text._start` first (the kernel jumps to the load address).

3. Build it as a **static, non-PIE** flat binary — this is essential.
   A PIE binary loads function addresses from the GOT, which is all
   zeros in a flat binary (no dynamic linker), so it would jump to
   address 0 and triple-fault. Use:

```sh
RUSTFLAGS="-C link-arg=-Tlink.ld -C relocation-model=static" \
  cargo +nightly build --target x86_64-unknown-none -p <your-program>
llvm-objcopy -O binary target/x86_64-unknown-none/debug/<your-program> <your-program>.bin
```

4. Put the binary on the disk: add it to `tools/mkdisk` (or copy it
   into `disk/` and rebuild the image with `mkdisk`), then run it
   from the CCP by typing its name (`HELLO` — no extension, or
   `<name>.BIN`).

The `cpm64-sys` API: `print_str`, `print_char`, `read_char`,
`read_line`, `set_dma`, `get_version`, `get_current_disk`, and the
`Fcb` type (`open`/`close`/`make`/`delete`/`read_seq`/`write_seq`/
`read_random`/`write_random`/`set_random_record`), plus `exit`.

## BDOS-entry ABI (for programs)

The kernel jumps to the program entry (`0x400100`) with:

* **RBX** = address of the BDOS entry:
  `extern "C" fn bdos_entry(func: u64, arg1: u64, arg2: u64) -> u64`
* **RSP** = top of a fresh 64 KiB stack (mapped at `0x500000..0x510000`),
  with the kernel's exit stub address pushed (so a bare `ret` returns
  to the kernel).

`cpm64-sys` captures RBX in `_start` and uses it for every BDOS call.
`bdos(func, arg1, arg2)` returns a packed value: low byte = A,
bits 8–23 = HL (the CP/M 2.2 return registers).

Program memory layout:

| Address | Contents |
|---|---|
| `0x400000..0x400100` | Zero page (like CP/M page 0). Command tail at `0x400080`: `[len, chars...]` (the default DMA). |
| `0x400100` | Program entry (flat binary linked here). |
| `0x400080` | Default DMA (program base + `0x80`). |
| `0x500000..0x510000` | Program stack (64 KiB), RSP starts at `0x510000`. |

BDOS function 0 (system reset) returns to the CCP. A bare `ret`
from the program also returns to the CCP (via the exit stub).

## Boot path

**UEFI via the `bootloader` crate (0.11.17)** — the primary (and only)
path. The bootloader crate handles long mode, GDT, paging, the
framebuffer and the memory map; the `runner` builds a GPT disk image
with an EFI system partition (`disk/boot.img`) and QEMU boots it with
OVMF. The GRUB/multiboot2 fallback was not needed and is not
implemented.

QEMU command (see `crates/runner/src/main.rs` and `tests/drive_test.py`):

```
qemu-system-x86_64 -m 128 \
  -drive if=pflash,format=raw,unit=0,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
  -drive if=pflash,format=raw,unit=1,file=<copy of OVMF_VARS_4M.fd> \
  -drive file=disk/boot.img,format=raw,if=ide,index=0 \
  -drive file=disk/cpm.img,format=raw,if=ide,index=1 \
  -serial stdio -display none \
  -device isa-debug-exit,iobase=0xf4,iosize=0x04
```

The CP/M disk is the second IDE drive (primary slave, index 1); the
kernel's ATA driver reads it as drive 1. `BYE` writes to the
isa-debug-exit port (0xF4), which makes QEMU exit (code 1 = clean
shutdown; the runner maps it to success).

## Disk selection at boot

The kernel probes for a CP/M filesystem in this order, mounts the
first one it finds as drive A:, and prints which one it chose:

1. **ATA drive 1 (primary slave), sector 0** — the two-drive QEMU
   setup (`disk/boot.img` + `disk/cpm.img`).
   `Disk: ATA CP/M filesystem found (drive A:)`
2. **ATA drive 0 (primary master), sector 0** — a bare CP/M image
   attached as the only drive.
   `Disk: ATA CP/M filesystem found on ATA drive 0 (drive A:)`
3. **ATA drive 0 at LBA 262144** — the single install image
   (`disk/install.img`): GPT + ESP, then the CP/M filesystem at the
   fixed install offset. This is the real-hardware case.
   `Disk: ATA CP/M filesystem found on install image, ATA drive 0 (drive A:)`
4. **ATA drive 1 at LBA 262144** — same, on the slave.
   `Disk: ATA CP/M filesystem found on install image, ATA drive 1 (drive A:)`
5. **Embedded RAM disk** — the full CP/M image compiled into the
   kernel (`include_bytes!`), mounted from RAM. Works on any UEFI
   machine, including USB-only boot (the kernel has no USB driver).
   Volatile: writes are lost on reboot.
   `Disk: no CP/M filesystem on ATA; using embedded RAM disk (changes lost on reboot)`

A candidate counts only if the drive responds **and** the CP/M magic
(`CPM64FS\0`) is present at the probed sector — a GPT disk (sector 0
is the protective MBR) or a too-small drive simply fails the probe
and the kernel moves on. The RAM-disk fallback is seeded from the
full embedded image, so it carries the same files as the ATA disk
(HELLO.TXT, README.TXT, HELLO); if the embedded image ever fails to
mount, it formats a fresh RAM disk and seeds the three files
individually instead.

How to tell which mode is active: read the `Disk:` line on the boot
screen. ATA = persistent (files survive a reboot); embedded RAM
disk = volatile (files are lost on reboot).

## Known limitations (v1)

* **Ring 0 only.** Everything (kernel, CCP, programs) runs in ring 0
  with no privilege separation or memory protection — authentic to
  CP/M, and it keeps v1 tractable.
* **Polling keyboard, no IDT/interrupts.** The PS/2 keyboard and
  serial port are polled; there is no interrupt descriptor table. A
  CPU fault with no IDT triple-faults and resets the machine.
* **Single disk.** Drive letters A:–P: are accepted, but they all map
  to the one mounted disk (ATA or RAM). `B:` changes the prompt only.
* **No real clock.** There is no timer/RTC driver yet.
* **RAM disk volatility.** The fallback RAM disk loses all changes on
  reboot (the ATA disk image persists). On a USB-only machine this is
  the only disk mode — see [Install on real hardware](#install-on-real-hardware).
* **Program size limit.** Programs are limited to 64 KiB of code
  (16 pages); larger programs fail to load.
* **Program frames are leaked.** The bump frame allocator has no
  free; a program's frames are not returned when it exits (the
  *mappings* are removed so the addresses can be reused). With 128 MiB
  of RAM this is not a practical limit for v1.
* **File sizes are record-rounded.** `file_size` is total records ×
  128; `TYPE` strips trailing NUL/Ctrl-Z padding.
* **BDOS functions 38/40** are unimplemented (return 0); the
  allocation vector, disk parameter block and read-only vector return 0.
* **No FAT support.** The disk is CP/M filesystem only.

## Roadmap

* Ring 3 + real syscalls (user/supervisor separation).
* IDT and interrupts (timer, keyboard IRQ, ATA IRQ).
* FAT filesystem support (in addition to the CP/M filesystem).
* Real-time clock driver.
* Z80/8080 `.COM` compatibility layer (optional — an 8080 emulator
  as a *program*, not in the kernel).
* Booting on real hardware (USB stick / hard disk). — **Done for the
  install path**: `disk/install.img` + `install-usb.sh` /
  `install-disk.sh` boot in QEMU as a single IDE drive (persistent
  ATA disk at the fixed offset) and as a USB stick (embedded RAM
  disk). Real-machine testing (firmware USB boot, SATA IDE/legacy
  mode) still to be done by a human with hardware.
* Multi-drive support (ATA secondary channel, more than one disk).

## License

CP/M64-native is dual-licensed under the MIT License and the Apache
License, Version 2.0. You may use, modify, and distribute it under
the terms of either license — see `LICENSE-MIT` and `LICENSE-APACHE`.
Copyright (c) 2026 Brett Bensley.
