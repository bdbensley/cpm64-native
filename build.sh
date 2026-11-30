#!/bin/bash
# Build everything for the native 64-bit CP/M OS.
# Order matters: the hello binary must exist before the kernel builds
# (the kernel embeds it for the RAM disk), and the disk image must
# exist before the runner builds the UEFI image.
set -e
cd "$(dirname "$0")"
source ~/.cargo/env

OBJCOPY="$HOME/.rustup/toolchains/nightly-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-objcopy"

echo "== hello program (flat binary) =="
# relocation-model=static: programs are flat binaries with no dynamic
# linker, so they must not use GOT/PIE indirection (a PIE binary would
# load function addresses from an all-zero GOT and jump to 0).
RUSTFLAGS="-C link-arg=-Tcrates/hello/link.ld -C relocation-model=static" cargo +nightly build --target x86_64-unknown-none -p hello
"$OBJCOPY" -O binary target/x86_64-unknown-none/debug/hello disk/hello.bin
echo "   disk/hello.bin ($(stat -c%s disk/hello.bin) bytes)"

echo "== CP/M disk image =="
cargo run -q -p mkdisk -- disk/cpm.img disk/hello.bin

echo "== kernel + UEFI boot image =="
cargo +nightly build -p runner
./target/debug/runner --image-only

echo "== single install image (boot + CP/M disk in one GPT image) =="
cargo run -q -p mkinstall -- disk/boot.img disk/cpm.img disk/install.img

echo "Build complete: disk/boot.img, disk/cpm.img, disk/install.img"
