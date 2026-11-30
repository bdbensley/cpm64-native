//! Dual console: output goes to both the framebuffer and the serial
//! port; input comes from the PS/2 keyboard or the serial port,
//! whichever has data. The serial side is what makes automated QEMU
//! testing possible.

use bdos::Console;
use bios::{FramebufferConsole, KeyEvent, KeyboardState, Ps2Keyboard, Serial};

pub struct DualConsole {
    serial: Serial,
    fb: FramebufferConsole,
    keyboard: Ps2Keyboard,
    kb_state: KeyboardState,
}

impl DualConsole {
    pub fn new(fb: FramebufferConsole) -> Self {
        Self {
            serial: Serial::new(),
            fb,
            keyboard: Ps2Keyboard::new(),
            kb_state: KeyboardState::new(),
        }
    }

    /// Write a string directly (early boot, before the BDOS exists).
    pub fn write_str(&mut self, s: &str) {
        for b in s.bytes() {
            self.write_char(b);
        }
    }
}

impl Console for DualConsole {
    /// Blocking read. Polls serial first, then the PS/2 keyboard.
    /// Translates key events to bytes (Enter -> CR, Backspace -> 0x08).
    fn read_char(&mut self) -> u8 {
        loop {
            if self.serial.data_ready() {
                return self.serial.read_byte();
            }
            if self.keyboard.data_ready() {
                let scancode = self.keyboard.read_scancode();
                if let Some(event) = self.kb_state.translate(scancode) {
                    match event {
                        KeyEvent::Char(c) => {
                            // Only ASCII chars fit in a byte.
                            if (c as u32) < 0x80 {
                                return c as u8;
                            }
                        }
                        KeyEvent::Enter => return b'\r',
                        KeyEvent::Backspace => return 0x08,
                        KeyEvent::Tab => return b'\t',
                        KeyEvent::Escape => return 0x1B,
                        KeyEvent::Ignore => {}
                    }
                }
            }
            core::hint::spin_loop();
        }
    }

    /// Write one byte to both the framebuffer and the serial port.
    fn write_char(&mut self, ch: u8) {
        self.serial.write_byte(ch);
        // The framebuffer console handles \r, \n, \t and backspace.
        self.fb.write_char(ch as char);
    }

    fn char_ready(&mut self) -> bool {
        self.serial.data_ready() || self.keyboard.data_ready()
    }

    /// Printer output: routed to the serial port in v1.
    fn list_out(&mut self, ch: u8) {
        self.serial.write_byte(ch);
    }
}
