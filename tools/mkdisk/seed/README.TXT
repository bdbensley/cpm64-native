CP/M-64 native disk image (v0.2.0)
==================================

This disk was built by mkdisk for the bare-metal 64-bit CP/M
operating system written in Rust. It is not an emulator image:
the kernel runs natively on x86-64 hardware and reads this
filesystem (CPM64FS) directly.

Drives: the BDOS drive table covers A: through Z:. A: is the
primary ATA disk (or this image in RAM when no ATA filesystem is
found); B: is a second ATA filesystem when one is present,
otherwise a RAM disk. Type DRIVES to see what is installed,
B: to switch drives, DIR B: to list another drive.

Files on this disk:
  HELLO.TXT  - sample text file; try TYPE HELLO.TXT
  README.TXT - this file
  HELLO      - sample flat binary program (when built with one)

Format: 512-byte sectors, 2048-byte blocks, 128-byte records,
8 MiB disk, 64 directory entries. See crates/cpmfs for the
filesystem implementation.
