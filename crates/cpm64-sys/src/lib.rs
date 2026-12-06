//! cpm64-sys — user library for native 64-bit CP/M programs.
//!
//! Programs are `no_std` Rust binaries. The kernel jumps to `_start`
//! with:
//! * RBX = address of the kernel's BDOS entry
//!   (`extern "C" fn bdos_entry(func: u64, arg1: u64, arg2: u64) -> u64`)
//! * RSP = top of a fresh program stack
//!
//! `_start` (here) captures RBX, calls the program's `main`, then exits
//! via BDOS function 0. Every BDOS call goes through the entry in RBX.
//!
//! A program crate looks like:
//! ```ignore
//! #![no_std]
//! #![no_main]
//! use cpm64_sys::*;
//!
//! #[no_mangle]
//! pub extern "C" fn main() -> i32 {
//!     print_str("Hello from native CP/M!\r\n");
//!     0
//! }
//! ```
//!
//! The program's `main` is declared `extern "C"` here so `_start` can
//! call it; the linker resolves it from the program crate.

#![no_std]

use core::arch::asm;

/// The CP/M64-native OS version this library targets (e.g. "0.2.0").
/// BDOS function 12 reports the CP/M compatibility level (0x0022);
/// this constant is the native OS release version.
pub const CPM64_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Number of drives in the BDOS drive table: A: through Z:.
pub const MAX_DRIVES: u8 = 26;

/// The BDOS entry address, captured from RBX by `_start`.
static mut BDOS_ENTRY: u64 = 0;

extern "C" {
    /// The program's entry point, defined by the program crate.
    fn main() -> i32;
}

/// Program entry point. The kernel jumps here (the linker script sets
/// ENTRY(_start)). RBX holds the BDOS entry address.
/// Placed in its own section so the linker script can put it first
/// (at exactly 0x400000, the program load address).
#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn _start() -> ! {
    let entry: u64;
    unsafe {
        asm!("mov {}, rbx", out(reg) entry, options(nostack));
        BDOS_ENTRY = entry;
    }
    let code = unsafe { main() };
    exit(code);
}

/// Call the BDOS. `func` is the CP/M function number, `arg1`/`arg2`
/// are the arguments (DE / HL in 8080 terms, here 64-bit). Returns the
/// packed result: low byte = A, bits 8-39 = HL (32 bits wide so the
/// A:-Z: drive vectors fit; the low 16 bits keep their CP/M 2.2
/// meaning).
pub fn bdos(func: u64, arg1: u64, arg2: u64) -> u64 {
    let entry = unsafe { BDOS_ENTRY };
    let ret: u64;
    unsafe {
        asm!(
            "call {entry}",
            entry = in(reg) entry,
            in("rdi") func,
            in("rsi") arg1,
            in("rdx") arg2,
            lateout("rax") ret,
            clobber_abi("C"),
        );
    }
    ret
}

/// The A register of a BDOS result (low byte).
pub fn result_a(result: u64) -> u8 {
    (result & 0xFF) as u8
}

/// The HL register of a BDOS result, low 16 bits (bits 8-23).
pub fn result_hl(result: u64) -> u16 {
    ((result >> 8) & 0xFFFF) as u16
}

/// The full 32-bit HL of a BDOS result (bits 8-39). The drive
/// vectors (functions 24 and 29) use all 32 bits: bit 0 = A:,
/// ..., bit 25 = Z:.
pub fn result_hl32(result: u64) -> u32 {
    ((result >> 8) & 0xFFFF_FFFF) as u32
}

/// Exit the program (BDOS function 0). Returns to the CCP.
pub fn exit(_code: i32) -> ! {
    bdos(0, 0, 0);
    // Function 0 should never return; loop forever if it does.
    loop {
        unsafe { asm!("hlt", options(nomem, nostack)) };
    }
}

/// Print one character (BDOS function 2).
pub fn print_char(ch: u8) {
    bdos(2, ch as u64, 0);
}

/// Print a string (BDOS function 9). The string is copied to a
/// `$`-terminated stack buffer (max 254 chars; longer strings are cut).
pub fn print_str(s: &str) {
    let mut buf = [0u8; 256];
    let n = s.len().min(254);
    buf[..n].copy_from_slice(&s.as_bytes()[..n]);
    buf[n] = b'$';
    bdos(9, buf.as_ptr() as u64, 0);
}

/// Read one console character, echoed (BDOS function 1).
pub fn read_char() -> u8 {
    result_a(bdos(1, 0, 0))
}

/// Read a console line into `buf` (BDOS function 10). Returns the
/// number of bytes read (without the trailing CR).
pub fn read_line(buf: &mut [u8]) -> usize {
    let mut cpm_buf = [0u8; 256];
    cpm_buf[0] = 255; // max length
    bdos(10, cpm_buf.as_mut_ptr() as u64, 0);
    let len = cpm_buf[1] as usize;
    let n = len.min(buf.len());
    buf[..n].copy_from_slice(&cpm_buf[2..2 + n]);
    n
}

/// Get the CP/M compatibility version (BDOS function 12). Returns
/// HL (0x0022 = CP/M 2.2). For the native OS release version, see
/// [`CPM64_VERSION`].
pub fn get_version() -> u16 {
    result_hl(bdos(12, 0, 0))
}

/// Set the DMA address (BDOS function 26).
pub fn set_dma(addr: u64) {
    bdos(26, addr, 0);
}

/// Get the current disk (BDOS function 25). 0 = A, ..., 25 = Z.
pub fn get_current_disk() -> u8 {
    result_a(bdos(25, 0, 0))
}

/// Select a disk (BDOS function 14): 0 = A, ..., 25 = Z. Logs the
/// drive in. Returns false if the drive is not installed or cannot
/// be logged in (the current disk is unchanged then).
pub fn select_disk(disk: u8) -> bool {
    result_a(bdos(14, disk as u64, 0)) == 0
}

/// Reset the disk system (BDOS function 13): log every drive out,
/// clear read-only status, and reselect A: (logged in).
pub fn reset_disk_system() {
    bdos(13, 0, 0);
}

/// The login vector (BDOS function 24): bit i set means drive i
/// (A: = 0) is installed and logged in.
pub fn get_login_vector() -> u32 {
    result_hl32(bdos(24, 0, 0))
}

/// The read-only vector (BDOS function 29): bit i set means drive
/// i is write-protected.
pub fn get_readonly_vector() -> u32 {
    result_hl32(bdos(29, 0, 0))
}

/// Write-protect the current disk (BDOS function 28) until it is reset.
pub fn write_protect_current_disk() {
    bdos(28, 0, 0);
}

/// Reset drives (BDOS function 37): log out the drives named in
/// `mask` (bit 0 = A:, ..., bit 25 = Z:) and clear their read-only
/// status, so the next access re-mounts them and re-reads their
/// directories.
pub fn reset_drives(mask: u32) {
    bdos(37, mask as u64, 0);
}

/// A 36-byte CP/M File Control Block.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Fcb {
    pub bytes: [u8; 36],
}

impl Fcb {
    /// Build an FCB for `name` (e.g. "HELLO.TXT" or "HELLO") on the
    /// current disk. Returns None if the name is invalid.
    pub fn new(name: &str) -> Option<Fcb> {
        Self::build(0, name)
    }

    /// Build an FCB for `name` on `drive` (0 = A, ..., 25 = Z).
    /// Returns None if the name is invalid or the drive is outside
    /// A:-Z:. All file operations on this FCB go to that drive.
    pub fn new_on_drive(drive: u8, name: &str) -> Option<Fcb> {
        if drive >= MAX_DRIVES {
            return None;
        }
        Self::build(drive + 1, name)
    }

    fn build(drive_byte: u8, name: &str) -> Option<Fcb> {
        let (name_part, ext_part) = match name.split_once('.') {
            Some((n, e)) => (n, e),
            None => (name, ""),
        };
        if name_part.is_empty() || name_part.len() > 8 || ext_part.len() > 3 {
            return None;
        }
        let mut bytes = [0u8; 36];
        // Drive byte: 0 = current disk, 1 = A, ..., 26 = Z.
        // Name/ext are space-padded and uppercased.
        bytes[0] = drive_byte;
        for i in 0..8 {
            bytes[1 + i] = b' ';
        }
        for i in 0..3 {
            bytes[9 + i] = b' ';
        }
        for (i, b) in name_part.bytes().enumerate() {
            bytes[1 + i] = b.to_ascii_uppercase();
        }
        for (i, b) in ext_part.bytes().enumerate() {
            bytes[9 + i] = b.to_ascii_uppercase();
        }
        Some(Fcb { bytes })
    }

    /// Point this FCB at `drive` (0 = A, ..., 25 = Z), or at the
    /// current disk with None. Returns false (and changes nothing)
    /// for a drive outside A:-Z:.
    pub fn set_drive(&mut self, drive: Option<u8>) -> bool {
        match drive {
            None => {
                self.bytes[0] = 0;
                true
            }
            Some(d) if d < MAX_DRIVES => {
                self.bytes[0] = d + 1;
                true
            }
            Some(_) => false,
        }
    }

    /// The drive this FCB names: Some(0 = A, ..., 25 = Z), or None
    /// for "current disk" (drive byte 0). Note the BDOS stamps the
    /// resolved drive into the FCB on open/make, so after those
    /// calls this returns the drive the file actually lives on.
    pub fn drive(&self) -> Option<u8> {
        match self.bytes[0] {
            0 => None,
            d @ 1..=26 => Some(d - 1),
            _ => None,
        }
    }

    fn addr(&self) -> u64 {
        self as *const Fcb as u64
    }

    /// Open the file (BDOS function 15). True on success.
    pub fn open(&mut self) -> bool {
        result_a(bdos(15, self.addr(), 0)) == 0
    }

    /// Close the file (BDOS function 16). True on success.
    pub fn close(&mut self) -> bool {
        result_a(bdos(16, self.addr(), 0)) == 0
    }

    /// Make (create) the file (BDOS function 22). True on success.
    pub fn make(&mut self) -> bool {
        result_a(bdos(22, self.addr(), 0)) == 0
    }

    /// Delete the file (BDOS function 19). True on success.
    pub fn delete(&mut self) -> bool {
        result_a(bdos(19, self.addr(), 0)) == 0
    }

    /// Read the next sequential 128-byte record into the DMA buffer
    /// (BDOS function 20). 0 = ok, 1 = EOF.
    pub fn read_seq(&mut self) -> u8 {
        result_a(bdos(20, self.addr(), 0))
    }

    /// Write the next sequential 128-byte record from the DMA buffer
    /// (BDOS function 21). 0 = ok.
    pub fn write_seq(&mut self) -> u8 {
        result_a(bdos(21, self.addr(), 0))
    }

    /// Read a random 128-byte record into the DMA buffer
    /// (BDOS function 33). 0 = ok, 1 = EOF.
    pub fn read_random(&mut self) -> u8 {
        result_a(bdos(33, self.addr(), 0))
    }

    /// Write a random 128-byte record from the DMA buffer
    /// (BDOS function 34). 0 = ok.
    pub fn write_random(&mut self) -> u8 {
        result_a(bdos(34, self.addr(), 0))
    }

    /// Set the random record number (BDOS function 36).
    pub fn set_random_record(&mut self, record: u32) {
        let b = &mut self.bytes;
        b[33] = (record & 0xFF) as u8;
        b[34] = ((record >> 8) & 0xFF) as u8;
        b[35] = ((record >> 16) & 0xFF) as u8;
    }
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    print_str("\r\nProgram panic\r\n");
    exit(1);
}
