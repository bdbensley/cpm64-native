CP/M-64 native disk image
=======================

This disk was built by mkdisk for the bare-metal 64-bit CP/M
operating system written in Rust. It is not an emulator image:
the kernel runs natively on x86-64 hardware and reads this
filesystem (CPM64FS) directly from drive A:.

Files on this disk:
  HELLO.TXT  - sample text file; try TYPE HELLO.TXT
  README.TXT - this file
  HELLO      - sample flat binary program (when built with one)

Format: 512-byte sectors, 2048-byte blocks, 128-byte records,
8 MiB disk, 64 directory entries. See crates/cpmfs for the
filesystem implementation.
