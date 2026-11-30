# bios — CP/M-64 BIOS / hardware drivers

Bare-metal hardware drivers for the 64-bit CP/M OS (`cpm64-native`).
Library crate, edition 2021, `no_std` + `alloc`. Standalone crate —
there is deliberately no workspace root yet; do not add one here.

## Modules

| Module | Contents |
|---|---|
| `serial` | COM1 (0x3F8) UART via `uart_16550`: 9600 8N1, FIFO on, polling |
| `framebuffer` | Pixel-framebuffer text console (8x8 `font8x8` glyphs) + pure `TextGrid` |
| `keyboard` | PS/2 keyboard, set-1 scancodes, polling; pure `KeyboardState::translate` |
| `ata` | ATA PIO disk, LBA28, primary channel (0x1F0–0x1F7) |

## Building / testing

```sh
cargo test            # host: exercises TextGrid, keyboard translate, framebuffer pixels
cargo build --target x86_64-unknown-none   # nightly Rust; bare-metal target
```

The hardware modules (`Serial`, `Ps2Keyboard`, `AtaDisk`) only
*compile* on the host — running them needs real x86 hardware or
QEMU with port-I/O permission. Do not call them in host tests.

## Notes / deliberate deviations from the original spec sketch

- **`uart_16550` 0.3's `SerialPort::init()` hard-codes 38400 baud**,
  so `Serial::new()` programs the UART directly (via `x86_64` ports)
  for 9600 8N1, FIFO enabled, interrupts disabled, then uses
  `SerialPort` only for send/receive. See `src/serial.rs`.
- **`SerialPort::send()` rewrites backspace (0x08/0x7F)** into a
  terminal erase sequence; `Serial::write_byte` uses `send_raw()`
  instead so bytes move verbatim.
- **`SerialPort` keeps its line-status accessor private**, so
  `Serial::data_ready()` reads the line-status register (0x3FD)
  directly via an `x86_64` port.
- **ATA out-of-range LBA** returns a dedicated `AtaError::OutOfRange`
  variant (instead of reusing `Error`).
- **`KeyboardState` tracks left/right Shift separately** internally,
  so releasing one Shift while the other is held keeps `shift == true`.
  The public fields are exactly `shift`, `caps_lock`, `extended`.
- **`FramebufferConsole::new` takes `stride` in pixels per scanline**
  (as in `bootloader_api`); 0 means `width`. `U8`/`Unknown` formats
  write a grayscale luminance byte (best effort, documented in
  `src/framebuffer.rs`). A null framebuffer address makes drawing a
  no-op instead of faulting.
- `font8x8` is used with `default-features = false, features =
  ["unicode"]` so the crate stays `no_std`.
