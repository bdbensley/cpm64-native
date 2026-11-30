//! CP/M 2.2 BDOS (Basic Disk Operating System), native 64-bit Rust.
//!
//! The BDOS implements CP/M 2.2 functions 0-37. It works against a
//! [`cpmfs::CpmFs`] filesystem (backed by any [`cpmfs::Disk`]) and a
//! [`Console`] trait (implemented by the kernel's dual console).
//!
//! # 64-bit ABI notes (deliberate deviations from 8-bit CP/M)
//! * Addresses are 64-bit. The BDOS holds a `mem_base` (added to every
//!   address it dereferences): in the kernel `mem_base` is 0, so addresses
//!   are absolute virtual addresses (the program's memory is mapped at
//!   0x400000, the kernel's own memory is mapped where the bootloader put
//!   it). In host tests `mem_base` points at a test buffer and addresses
//!   are offsets into it.
//! * The DMA address is a 64-bit address, set with function 26. The
//!   default DMA for a program is load_address + 0x80 (0x400080).
//! * There is a single disk in v1. Drive letters A:-P: are accepted by
//!   select-disk and by FCBs, but they all map to the one mounted disk.
//!   The CCP's `B:` prompt works; files are the same on every drive.
//! * The disk map in directory entries is filled from the real block
//!   list (cpmfs tracks it), but the BDOS does not use it for I/O —
//!   file offsets are computed from extent/record numbers.

#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use cpmfs::{parse_name, CpmFs, DirEntry, Disk, FsError};

/// Console abstraction. The kernel implements this with the dual console
/// (PS/2 keyboard + serial in, framebuffer + serial out).
pub trait Console {
    /// Blocking read of one byte (no echo — the BDOS echoes when needed).
    fn read_char(&mut self) -> u8;
    /// Write one byte.
    fn write_char(&mut self, ch: u8);
    /// True if a byte is available without blocking.
    fn char_ready(&mut self) -> bool;
    /// Printer (list device) output.
    fn list_out(&mut self, ch: u8);
}

/// What the BDOS asks the caller to do after a dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BdosAction {
    /// Normal return to the caller.
    Continue,
    /// Function 0 (system reset): return to the CCP / exit the program.
    WarmBoot,
}

/// Result of a BDOS dispatch: A register, HL register, and action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BdosResult {
    pub a: u8,
    pub hl: u16,
    pub action: BdosAction,
}

impl BdosResult {
    fn ok(a: u8) -> Self {
        Self { a, hl: 0, action: BdosAction::Continue }
    }
    fn ok_hl(a: u8, hl: u16) -> Self {
        Self { a, hl, action: BdosAction::Continue }
    }
    fn warm_boot() -> Self {
        Self { a: 0, hl: 0, action: BdosAction::WarmBoot }
    }
}

/// A parsed 36-byte CP/M File Control Block.
///
/// Layout: [0]=drive (0=current,1=A..), [1..9]=name, [9..12]=ext,
/// [12]=extent, [13]=s1, [14]=s2, [15]=record count,
/// [16..32]=disk map, [32]=current record, [33..36]=random record (24-bit LE).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fcb {
    pub drive: u8,
    pub name: [u8; 8],
    pub ext: [u8; 3],
    pub extent: u8,
    pub s1: u8,
    pub s2: u8,
    pub record_count: u8,
    pub disk_map: [u8; 16],
    pub current_record: u8,
    pub random_record: u32, // 24-bit
}

impl Fcb {
    pub fn from_bytes(b: &[u8; 36]) -> Self {
        let mut name = [0u8; 8];
        let mut ext = [0u8; 3];
        let mut disk_map = [0u8; 16];
        name.copy_from_slice(&b[1..9]);
        ext.copy_from_slice(&b[9..12]);
        disk_map.copy_from_slice(&b[16..32]);
        Self {
            drive: b[0],
            name,
            ext,
            extent: b[12],
            s1: b[13],
            s2: b[14],
            record_count: b[15],
            disk_map,
            current_record: b[32],
            random_record: (b[33] as u32) | ((b[34] as u32) << 8) | ((b[35] as u32) << 16),
        }
    }

    pub fn to_bytes(&self) -> [u8; 36] {
        let mut b = [0u8; 36];
        b[0] = self.drive;
        b[1..9].copy_from_slice(&self.name);
        b[9..12].copy_from_slice(&self.ext);
        b[12] = self.extent;
        b[13] = self.s1;
        b[14] = self.s2;
        b[15] = self.record_count;
        b[16..32].copy_from_slice(&self.disk_map);
        b[32] = self.current_record;
        b[33] = (self.random_record & 0xFF) as u8;
        b[34] = ((self.random_record >> 8) & 0xFF) as u8;
        b[35] = ((self.random_record >> 16) & 0xFF) as u8;
        b
    }

    /// "HELLO.TXT" or "HELLO" (no trailing spaces, no dot if ext blank).
    pub fn filename(&self) -> String {
        let name: String = String::from_utf8_lossy(&self.name).trim_end().into();
        let ext: String = String::from_utf8_lossy(&self.ext).trim_end().into();
        if ext.is_empty() {
            name
        } else {
            alloc::format!("{}.{}", name, ext)
        }
    }

    pub fn set_filename(&mut self, name: &str) -> Result<(), FsError> {
        let (n, e) = parse_name(name)?;
        self.name = n;
        self.ext = e;
        Ok(())
    }

    /// Set the FCB name/ext from a search pattern, allowing `?` wildcards
    /// (e.g. "????????.TXT"). Used for SEARCH; not for file creation.
    pub fn set_pattern(&mut self, pattern: &str) -> Result<(), FsError> {
        let (name_part, ext_part) = match pattern.split_once('.') {
            Some((n, e)) => (n, e),
            None => (pattern, ""),
        };
        if name_part.len() > 8 || ext_part.len() > 3 {
            return Err(FsError::InvalidName);
        }
        for ch in name_part.chars().chain(ext_part.chars()) {
            if !(ch.is_ascii_alphanumeric() || ch == '?' || ch == '_' || ch == '-') {
                return Err(FsError::InvalidName);
            }
        }
        let mut name = [b' '; 8];
        let mut ext = [b' '; 3];
        for (i, b) in name_part.bytes().enumerate() {
            name[i] = b.to_ascii_uppercase();
        }
        for (i, b) in ext_part.bytes().enumerate() {
            ext[i] = b.to_ascii_uppercase();
        }
        self.name = name;
        self.ext = ext;
        Ok(())
    }

    /// True if this FCB's name/ext pattern (with `?` wildcards) matches
    /// the given directory entry.
    pub fn matches(&self, entry: &DirEntry) -> bool {
        for i in 0..8 {
            if self.name[i] != b'?' && self.name[i] != entry.name[i] {
                return false;
            }
        }
        for i in 0..3 {
            if self.ext[i] != b'?' && self.ext[i] != entry.ext[i] {
                return false;
            }
        }
        true
    }
}

/// The BDOS. Generic over the disk type and console type so host tests
/// can use a RAM disk and a fake console.
pub struct Bdos<'a, D: Disk + ?Sized, C: Console + ?Sized> {
    pub fs: CpmFs<'a, D>,
    pub console: &'a mut C,
    /// Base added to every address the BDOS dereferences. 0 in the kernel
    /// (absolute virtual addresses); a test buffer's address in tests.
    pub mem_base: u64,
    pub dma: u64,
    pub current_disk: u8, // 0 = A
    pub user: u8,
    /// SEARCH FIRST/NEXT state: full match list (one DirEntry per extent),
    /// the index of the next entry to return, and the start index of the
    /// batch currently in the DMA buffer (4 entries per batch).
    search_results: Vec<DirEntry>,
    search_pos: usize,
    search_batch_start: usize,
}

/// Base of a program's address space (the "zero page", like CP/M's
/// page 0: the command tail lives at BASE+0x80, the default DMA).
/// The program's code is linked at [`PROGRAM_ENTRY`], after the zero page.
pub const PROGRAM_BASE: u64 = 0x400000;
/// Address the kernel jumps to: the program's entry point (the flat
/// binary is linked here).
pub const PROGRAM_ENTRY: u64 = 0x400100;
/// Default DMA for a program (BASE + 0x80, like CP/M).
pub const DEFAULT_DMA: u64 = PROGRAM_BASE + 0x80;

impl<'a, D: Disk + ?Sized, C: Console + ?Sized> Bdos<'a, D, C> {
    pub fn new(fs: CpmFs<'a, D>, console: &'a mut C, mem_base: u64) -> Self {
        Self {
            fs,
            console,
            mem_base,
            dma: DEFAULT_DMA,
            current_disk: 0,
            user: 0,
            search_results: Vec::new(),
            search_pos: 0,
            search_batch_start: 0,
        }
    }

    // ----- memory helpers -----

    fn ptr(&self, addr: u64) -> *mut u8 {
        (self.mem_base.wrapping_add(addr)) as *mut u8
    }

    fn read_fcb(&self, addr: u64) -> Fcb {
        let mut b = [0u8; 36];
        unsafe {
            let src = self.ptr(addr);
            core::ptr::copy_nonoverlapping(src, b.as_mut_ptr(), 36);
        }
        Fcb::from_bytes(&b)
    }

    fn write_fcb(&self, addr: u64, fcb: &Fcb) {
        let b = fcb.to_bytes();
        unsafe {
            let dst = self.ptr(addr);
            core::ptr::copy_nonoverlapping(b.as_ptr(), dst, 36);
        }
    }

    fn read_dma(&self, buf: &mut [u8; 128]) {
        unsafe {
            core::ptr::copy_nonoverlapping(self.ptr(self.dma), buf.as_mut_ptr(), 128);
        }
    }

    fn write_dma(&self, buf: &[u8; 128]) {
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), self.ptr(self.dma), 128);
        }
    }

    // ----- console functions -----

    pub fn console_input(&mut self) -> u8 {
        let ch = self.console.read_char();
        // BDOS echoes console input (except control chars are echoed as-is).
        self.console.write_char(ch);
        ch
    }

    pub fn console_output(&mut self, ch: u8) {
        self.console.write_char(ch);
    }

    /// Function 9: print a `$`-terminated string at `addr`.
    pub fn print_string(&mut self, addr: u64) {
        let mut p = self.ptr(addr);
        loop {
            let ch = unsafe { *p };
            if ch == b'$' {
                break;
            }
            self.console.write_char(ch);
            p = unsafe { p.add(1) };
        }
    }

    /// Function 10: read a console line into the buffer at `addr`.
    /// Buffer layout: [0]=max length, [1]=length read, [2..]=chars.
    /// Handles backspace (echoes backspace-space-backspace) and ends on CR or LF.
    pub fn read_console_buffer(&mut self, addr: u64) {
        let base = self.ptr(addr);
        let max = unsafe { *base };
        let mut len: u8 = 0;
        loop {
            let ch = self.console.read_char();
            match ch {
                b'\r' | b'\n' => {
                    self.console.write_char(b'\r');
                    self.console.write_char(b'\n');
                    break;
                }
                0x08 | 0x7F => {
                    // Backspace: erase one char if any.
                    if len > 0 {
                        len -= 1;
                        self.console.write_char(0x08);
                        self.console.write_char(b' ');
                        self.console.write_char(0x08);
                    }
                }
                0x03 => {
                    // Ctrl-C: abort the line (warm boot in a real CCP; here
                    // just return an empty line and let the caller decide).
                    break;
                }
                _ => {
                    if len < max {
                        unsafe { *base.add(2 + len as usize) = ch };
                        len += 1;
                        self.console.write_char(ch);
                    }
                }
            }
        }
        unsafe { *base.add(1) = len };
    }

    pub fn console_status(&mut self) -> u8 {
        if self.console.char_ready() {
            0xFF
        } else {
            0x00
        }
    }

    /// Function 6: direct console I/O. ch == 0xFF means input (returns
    /// 0 if no char ready); otherwise outputs the char and returns 0.
    pub fn direct_console_io(&mut self, ch: u8) -> u8 {
        if ch == 0xFF {
            if self.console.char_ready() {
                self.console.read_char()
            } else {
                0
            }
        } else {
            self.console.write_char(ch);
            0
        }
    }

    // ----- disk system -----

    pub fn reset_disk_system(&mut self) {
        self.current_disk = 0;
        self.user = 0;
        self.dma = DEFAULT_DMA;
        self.search_results.clear();
        self.search_pos = 0;
        self.search_batch_start = 0;
    }

    pub fn select_disk(&mut self, disk: u8) -> u8 {
        // v1: a single disk; every drive letter maps to it.
        self.current_disk = disk & 0x0F;
        0
    }

    pub fn get_current_disk(&self) -> u8 {
        self.current_disk
    }

    pub fn get_login_vector(&self) -> u16 {
        0x0001 // only drive A is logged in
    }

    pub fn get_alloc_vector(&self) -> u16 {
        0 // no real allocation vector exposed in v1
    }

    pub fn get_readonly_vector(&self) -> u16 {
        0
    }

    pub fn get_disk_params(&self) -> u16 {
        0 // no DPB exposed in v1
    }

    /// Function 32: E == 0xFF means get, otherwise set. Returns the (new)
    /// user number in A.
    pub fn get_set_user(&mut self, arg: u8) -> u8 {
        if arg == 0xFF {
            self.user
        } else {
            self.user = arg & 0x0F;
            self.user
        }
    }

    pub fn set_dma(&mut self, addr: u64) {
        self.dma = addr;
    }

    pub fn reset_drives(&mut self, _drives: u16) {
        // v1: nothing to reset (single disk, always mounted).
    }

    // ----- file operations (FCB-based) -----

    /// Fill an FCB's record_count from the directory entry for its extent.
    fn fill_fcb_from_entry(&self, fcb: &mut Fcb, entry: &DirEntry) {
        fcb.record_count = entry.records;
        // Fill the disk map from the entry's block list (2 bytes per block).
        for i in 0..8 {
            let blk = entry.blocks[i];
            fcb.disk_map[i * 2] = (blk & 0xFF) as u8;
            fcb.disk_map[i * 2 + 1] = ((blk >> 8) & 0xFF) as u8;
        }
    }

    /// Function 15: open file. Returns 0xFF if not found, else 0.
    /// Honors the extent in the FCB (opens that extent's entry).
    pub fn open_file(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let entries = match self.fs.list_dir() {
            Ok(e) => e,
            Err(_) => return 0xFF,
        };
        // Find the entry for this name with the requested extent.
        let wanted_extent = fcb.extent as u16;
        for entry in &entries {
            if fcb.matches(entry) && entry.extent == wanted_extent {
                self.fill_fcb_from_entry(&mut fcb, entry);
                fcb.current_record = 0;
                self.write_fcb(fcb_addr, &fcb);
                return 0;
            }
        }
        let _ = name;
        0xFF
    }

    /// Function 16: close file. v1: the filesystem is kept consistent
    /// on every write, so close is a no-op that returns success.
    pub fn close_file(&mut self, _fcb_addr: u64) -> u8 {
        0
    }

    /// Build the 32-byte CP/M directory record for a DirEntry.
    fn dir_record(entry: &DirEntry) -> [u8; 32] {
        let mut r = [0u8; 32];
        r[0] = entry.user;
        r[1..9].copy_from_slice(&entry.name);
        r[9..12].copy_from_slice(&entry.ext);
        r[12] = (entry.extent & 0xFF) as u8;
        r[13] = 0;
        r[14] = ((entry.extent >> 8) & 0xFF) as u8;
        r[15] = entry.records;
        for i in 0..8 {
            let blk = entry.blocks[i];
            r[16 + i * 2] = (blk & 0xFF) as u8;
            r[16 + i * 2 + 1] = ((blk >> 8) & 0xFF) as u8;
        }
        r
    }

    /// Write up to 4 directory records from `entries[start..]` into the
    /// DMA buffer. Returns the number written.
    fn write_dir_batch(&self, entries: &[DirEntry], start: usize) -> usize {
        let mut dma = [0u8; 128];
        let mut n = 0;
        for i in 0..4 {
            if start + i >= entries.len() {
                break;
            }
            let rec = Self::dir_record(&entries[start + i]);
            dma[i * 32..(i + 1) * 32].copy_from_slice(&rec);
            n += 1;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(dma.as_ptr(), self.ptr(self.dma), 128);
        }
        n
    }

    /// Function 17: search for first. Returns the DMA slot (0-3) of the
    /// first match, or 0xFF if none. Writes the first batch of up to 4
    /// matching directory entries into the DMA buffer.
    pub fn search_first(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let entries = match self.fs.list_dir() {
            Ok(e) => e,
            Err(_) => return 0xFF,
        };
        let matches: Vec<DirEntry> = entries
            .into_iter()
            .filter(|e| fcb.matches(e))
            .collect();
        if matches.is_empty() {
            self.search_results.clear();
            self.search_pos = 0;
            self.search_batch_start = 0;
            return 0xFF;
        }
        self.search_results = matches;
        self.search_batch_start = 0;
        self.write_dir_batch(&self.search_results.clone(), 0);
        self.search_pos = 1; // next entry to return
        0 // first match is at DMA slot 0
    }

    /// Function 18: search for next. Returns the DMA slot (0-3) of the
    /// next match, or 0xFF if there are no more. If the current DMA
    /// batch is exhausted, loads the next batch of 4 first.
    pub fn search_next(&mut self) -> u8 {
        if self.search_pos >= self.search_results.len() {
            return 0xFF;
        }
        if self.search_pos >= self.search_batch_start + 4 {
            // Current DMA batch exhausted: load the next batch.
            self.search_batch_start = self.search_pos;
            self.write_dir_batch(&self.search_results.clone(), self.search_batch_start);
        }
        let slot = (self.search_pos - self.search_batch_start) as u8;
        self.search_pos += 1;
        slot
    }

    /// Function 19: delete file (all extents). 0xFF if not found.
    pub fn delete_file(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        match self.fs.delete(&name) {
            Ok(()) => 0,
            Err(_) => 0xFF,
        }
    }

    /// Byte offset of the FCB's current sequential position.
    fn seq_offset(fcb: &Fcb) -> u64 {
        (fcb.extent as u64) * 16384 + (fcb.current_record as u64) * 128
    }

    /// Advance the FCB's sequential position by one record, rolling
    /// over to the next extent at 128 records.
    fn advance_seq(fcb: &mut Fcb) {
        fcb.current_record += 1;
        if fcb.current_record >= 128 {
            fcb.current_record = 0;
            fcb.extent = fcb.extent.wrapping_add(1);
        }
    }

    /// Function 20: read sequential. 0 = ok, 1 = EOF.
    pub fn read_seq(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let offset = Self::seq_offset(&fcb);
        let mut buf = [0u8; 128];
        match self.fs.read(&name, offset, &mut buf) {
            Ok(0) => 1, // EOF
            Ok(_) => {
                self.write_dma(&buf);
                Self::advance_seq(&mut fcb);
                self.write_fcb(fcb_addr, &fcb);
                0
            }
            Err(_) => 1,
        }
    }

    /// Function 21: write sequential. 0 = ok.
    pub fn write_seq(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let offset = Self::seq_offset(&fcb);
        let mut buf = [0u8; 128];
        self.read_dma(&mut buf);
        match self.fs.write(&name, offset, &buf) {
            Ok(()) => {
                // Update the FCB record count for this extent.
                let recs = (fcb.current_record as u16 + 1).min(128) as u8;
                if recs > fcb.record_count {
                    fcb.record_count = recs;
                }
                Self::advance_seq(&mut fcb);
                self.write_fcb(fcb_addr, &fcb);
                0
            }
            Err(_) => 0xFF,
        }
    }

    /// Function 22: make file. 0xFF if it already exists.
    pub fn make_file(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        match self.fs.create(&name) {
            Ok(()) => {
                fcb.extent = 0;
                fcb.current_record = 0;
                fcb.record_count = 0;
                fcb.random_record = 0;
                self.write_fcb(fcb_addr, &fcb);
                0
            }
            Err(_) => 0xFF,
        }
    }

    /// Function 23: rename file. The new name is in a second FCB-like
    /// 16-byte block at fcb_addr + 16 (drive + name + ext).
    pub fn rename_file(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let old = fcb.filename();
        // Read the new name from fcb_addr + 16.
        let mut raw = [0u8; 16];
        unsafe {
            core::ptr::copy_nonoverlapping(self.ptr(fcb_addr + 16), raw.as_mut_ptr(), 16);
        }
        let mut new_fcb = Fcb {
            drive: raw[0],
            name: [0u8; 8],
            ext: [0u8; 3],
            extent: 0,
            s1: 0,
            s2: 0,
            record_count: 0,
            disk_map: [0u8; 16],
            current_record: 0,
            random_record: 0,
        };
        new_fcb.name.copy_from_slice(&raw[1..9]);
        new_fcb.ext.copy_from_slice(&raw[9..12]);
        let new = new_fcb.filename();
        match self.fs.rename(&old, &new) {
            Ok(()) => 0,
            Err(_) => 0xFF,
        }
    }

    /// Function 33: read random. 0 = ok, 1 = EOF.
    pub fn read_random(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let offset = (fcb.random_record as u64) * 128;
        let mut buf = [0u8; 128];
        match self.fs.read(&name, offset, &mut buf) {
            Ok(0) => 1,
            Ok(_) => {
                self.write_dma(&buf);
                0
            }
            Err(_) => 1,
        }
    }

    /// Function 34: write random. 0 = ok.
    pub fn write_random(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let offset = (fcb.random_record as u64) * 128;
        let mut buf = [0u8; 128];
        self.read_dma(&mut buf);
        match self.fs.write(&name, offset, &buf) {
            Ok(()) => 0,
            Err(_) => 0xFF,
        }
    }

    /// Function 35: compute file size. Sets the FCB's random record
    /// field to the number of 128-byte records in the file.
    pub fn compute_file_size(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        match self.fs.file_size(&name) {
            Ok(size) => {
                let records = ((size + 127) / 128) as u32;
                fcb.random_record = records;
                self.write_fcb(fcb_addr, &fcb);
                0
            }
            Err(_) => 0xFF,
        }
    }

    /// Function 36: set random record from extent + current record.
    pub fn set_random_record(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        fcb.random_record = (fcb.extent as u32) * 128 + (fcb.current_record as u32);
        self.write_fcb(fcb_addr, &fcb);
        0
    }

    // ----- dispatch -----

    /// Dispatch a BDOS call. `func` is the CP/M function number (C
    /// register in 8080 terms), `arg` is DE (the main argument).
    pub fn dispatch(&mut self, func: u8, arg: u64) -> BdosResult {
        match func {
            0 => BdosResult::warm_boot(),
            1 => BdosResult::ok(self.console_input()),
            2 => {
                self.console_output(arg as u8);
                BdosResult::ok(0)
            }
            3 => BdosResult::ok(0x1A), // reader: EOF
            4 => BdosResult::ok(0),    // punch: ignore
            5 => {
                self.console.list_out(arg as u8);
                BdosResult::ok(0)
            }
            6 => BdosResult::ok(self.direct_console_io(arg as u8)),
            7 => BdosResult::ok(0), // I/O byte
            8 => BdosResult::ok(0), // set I/O byte: ignore
            9 => {
                self.print_string(arg);
                BdosResult::ok(0)
            }
            10 => {
                self.read_console_buffer(arg);
                BdosResult::ok(0)
            }
            11 => BdosResult::ok(self.console_status()),
            12 => BdosResult::ok_hl(0, 0x0022), // CP/M 2.2
            13 => {
                self.reset_disk_system();
                BdosResult::ok(0)
            }
            14 => BdosResult::ok(self.select_disk(arg as u8)),
            15 => BdosResult::ok(self.open_file(arg)),
            16 => BdosResult::ok(self.close_file(arg)),
            17 => BdosResult::ok(self.search_first(arg)),
            18 => BdosResult::ok(self.search_next()),
            19 => BdosResult::ok(self.delete_file(arg)),
            20 => BdosResult::ok(self.read_seq(arg)),
            21 => BdosResult::ok(self.write_seq(arg)),
            22 => BdosResult::ok(self.make_file(arg)),
            23 => BdosResult::ok(self.rename_file(arg)),
            24 => BdosResult::ok_hl(0, self.get_login_vector()),
            25 => BdosResult::ok(self.get_current_disk()),
            26 => {
                self.set_dma(arg);
                BdosResult::ok(0)
            }
            27 => BdosResult::ok_hl(0, self.get_alloc_vector()),
            28 => BdosResult::ok(0), // write protect: no-op
            29 => BdosResult::ok_hl(0, self.get_readonly_vector()),
            30 => BdosResult::ok(0), // set file attributes: no-op
            31 => BdosResult::ok_hl(0, self.get_disk_params()),
            32 => BdosResult::ok(self.get_set_user(arg as u8)),
            33 => BdosResult::ok(self.read_random(arg)),
            34 => BdosResult::ok(self.write_random(arg)),
            35 => BdosResult::ok(self.compute_file_size(arg)),
            36 => BdosResult::ok(self.set_random_record(arg)),
            37 => {
                self.reset_drives(arg as u16);
                BdosResult::ok(0)
            }
            _ => BdosResult::ok(0), // functions 38/40 unimplemented in v1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::VecDeque;
    use cpmfs::{CpmFs, RamDisk, DISK_SIZE};

    pub struct TestConsole {
        pub input: VecDeque<u8>,
        pub output: Vec<u8>,
        pub list: Vec<u8>,
    }

    impl TestConsole {
        pub fn new() -> Self {
            Self { input: VecDeque::new(), output: Vec::new(), list: Vec::new() }
        }
        pub fn feed(&mut self, s: &str) {
            for b in s.bytes() {
                self.input.push_back(b);
            }
        }
    }

    impl Console for TestConsole {
        fn read_char(&mut self) -> u8 {
            self.input.pop_front().unwrap_or(0)
        }
        fn write_char(&mut self, ch: u8) {
            self.output.push(ch);
        }
        fn char_ready(&mut self) -> bool {
            !self.input.is_empty()
        }
        fn list_out(&mut self, ch: u8) {
            self.list.push(ch);
        }
    }

    fn make_bdos() -> (RamDisk, TestConsole, [u8; 65536]) {
        let disk = RamDisk::new(DISK_SIZE as usize);
        let console = TestConsole::new();
        let mem = [0u8; 65536];
        (disk, console, mem)
    }

    fn setup(disk: &mut RamDisk) -> CpmFs<'_, RamDisk> {
        let mut fs = CpmFs::new(disk);
        fs.format().unwrap();
        fs.mount().unwrap();
        fs
    }

    /// Write a 36-byte FCB into mem at addr for `name` (e.g. "TEST.TXT").
    fn write_fcb_at(mem: &mut [u8; 65536], addr: usize, name: &str) {
        let mut fcb = Fcb {
            drive: 0,
            name: [b' '; 8],
            ext: [b' '; 3],
            extent: 0,
            s1: 0,
            s2: 0,
            record_count: 0,
            disk_map: [0; 16],
            current_record: 0,
            random_record: 0,
        };
        fcb.set_filename(name).unwrap();
        let b = fcb.to_bytes();
        mem[addr..addr + 36].copy_from_slice(&b);
    }

    /// Write a 36-byte FCB with a wildcard pattern into mem at addr.
    fn write_pattern_at(mem: &mut [u8; 65536], addr: usize, pattern: &str) {
        let mut fcb = Fcb {
            drive: 0,
            name: [b' '; 8],
            ext: [b' '; 3],
            extent: 0,
            s1: 0,
            s2: 0,
            record_count: 0,
            disk_map: [0; 16],
            current_record: 0,
            random_record: 0,
        };
        fcb.set_pattern(pattern).unwrap();
        let b = fcb.to_bytes();
        mem[addr..addr + 36].copy_from_slice(&b);
    }

    fn fcb_name(mem: &[u8; 65536], addr: usize) -> String {
        let mut b = [0u8; 36];
        b.copy_from_slice(&mem[addr..addr + 36]);
        Fcb::from_bytes(&b).filename()
    }

    #[test]
    fn version_is_cpm_22() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        let r = bdos.dispatch(12, 0);
        assert_eq!(r.a, 0);
        assert_eq!(r.hl, 0x0022);
        let _ = &mut mem;
    }

    #[test]
    fn print_string_stops_at_dollar() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        mem[0x200..0x200 + 13].copy_from_slice(b"Hello, CP/M!$");
        let mut bdos = Bdos::new(fs, &mut console, base);
        bdos.dispatch(9, 0x200);
        assert_eq!(bdos.console.output, b"Hello, CP/M!");
    }

    #[test]
    fn console_input_echoes() {
        let (mut disk, mut console, mem) = make_bdos();
        console.feed("X");
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        let r = bdos.dispatch(1, 0);
        assert_eq!(r.a, b'X');
        assert_eq!(bdos.console.output, b"X");
    }

    #[test]
    fn console_status_reflects_input() {
        let (mut disk, mut console, mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        assert_eq!(bdos.dispatch(11, 0).a, 0x00);
        bdos.console.feed("a");
        assert_eq!(bdos.dispatch(11, 0).a, 0xFF);
    }

    #[test]
    fn direct_console_io() {
        let (mut disk, mut console, mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        assert_eq!(bdos.dispatch(6, 0xFF).a, 0); // no input ready
        bdos.console.feed("Z");
        assert_eq!(bdos.dispatch(6, 0xFF).a, b'Z');
        bdos.dispatch(6, b'Q' as u64);
        assert_eq!(bdos.console.output, b"Q");
    }

    #[test]
    fn read_console_buffer_line() {
        let (mut disk, mut console, mut mem) = make_bdos();
        console.feed("DIR\r");
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        mem[0x300] = 32; // max length
        let mut bdos = Bdos::new(fs, &mut console, base);
        bdos.dispatch(10, 0x300);
        assert_eq!(mem[0x301], 3); // length
        assert_eq!(&mem[0x302..0x305], b"DIR");
    }

    #[test]
    fn make_write_read_file() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        bdos.set_dma(0x400);
        // Make TEST.TXT
        write_fcb_at(&mut mem, 0x100, "TEST.TXT");
        assert_eq!(bdos.dispatch(22, 0x100).a, 0);
        // Write two records: first all 'A', second all 'B'.
        for (i, fill) in [b'A', b'B'].iter().enumerate() {
            for j in 0..128 {
                mem[0x400 + j] = *fill;
            }
            assert_eq!(bdos.dispatch(21, 0x100).a, 0, "write record {}", i);
        }
        assert_eq!(bdos.dispatch(16, 0x100).a, 0); // close
        // Reopen and read back.
        write_fcb_at(&mut mem, 0x100, "TEST.TXT");
        assert_eq!(bdos.dispatch(15, 0x100).a, 0);
        assert_eq!(bdos.dispatch(20, 0x100).a, 0);
        assert!(mem[0x400..0x480].iter().all(|&b| b == b'A'));
        assert_eq!(bdos.dispatch(20, 0x100).a, 0);
        assert!(mem[0x400..0x480].iter().all(|&b| b == b'B'));
        assert_eq!(bdos.dispatch(20, 0x100).a, 1); // EOF
    }

    #[test]
    fn search_first_and_next() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        for name in ["A.TXT", "B.TXT", "C.COM"] {
            write_fcb_at(&mut mem, 0x100, name);
            assert_eq!(bdos.dispatch(22, 0x100).a, 0, "make {}", name);
        }
        // Search *.TXT
        write_pattern_at(&mut mem, 0x100, "????????.TXT");
        bdos.set_dma(0x400);
        assert_eq!(bdos.dispatch(17, 0x100).a, 0);
        // First DMA entry should be A.TXT (slot 0).
        assert_eq!(&mem[0x401..0x409], b"A       ");
        assert_eq!(&mem[0x409..0x40C], b"TXT");
        // Search next returns the next slot in the same batch (B.TXT, slot 1).
        assert_eq!(bdos.dispatch(18, 0).a, 1);
        assert_eq!(&mem[0x421..0x429], b"B       ");
        // Then no more.
        assert_eq!(bdos.dispatch(18, 0).a, 0xFF);
        // Search for *.COM finds C.COM.
        write_pattern_at(&mut mem, 0x100, "????????.COM");
        assert_eq!(bdos.dispatch(17, 0x100).a, 0);
        assert_eq!(&mem[0x401..0x409], b"C       ");
        // Search for a missing pattern.
        write_fcb_at(&mut mem, 0x100, "ZZZ.TXT");
        assert_eq!(bdos.dispatch(17, 0x100).a, 0xFF);
    }

    #[test]
    fn delete_and_rename() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        write_fcb_at(&mut mem, 0x100, "OLD.TXT");
        assert_eq!(bdos.dispatch(22, 0x100).a, 0);
        // Rename OLD.TXT -> NEW.TXT (new name at FCB+16).
        write_fcb_at(&mut mem, 0x100, "OLD.TXT");
        write_fcb_at(&mut mem, 0x110, "NEW.TXT");
        assert_eq!(bdos.dispatch(23, 0x100).a, 0);
        assert_eq!(fcb_name(&mem, 0x100), "OLD.TXT"); // fcb itself unchanged
        // OLD.TXT no longer opens; NEW.TXT does.
        write_fcb_at(&mut mem, 0x100, "OLD.TXT");
        assert_eq!(bdos.dispatch(15, 0x100).a, 0xFF);
        write_fcb_at(&mut mem, 0x100, "NEW.TXT");
        assert_eq!(bdos.dispatch(15, 0x100).a, 0);
        // Delete it.
        assert_eq!(bdos.dispatch(19, 0x100).a, 0);
        assert_eq!(bdos.dispatch(15, 0x100).a, 0xFF);
        // Delete again -> not found.
        assert_eq!(bdos.dispatch(19, 0x100).a, 0xFF);
    }

    #[test]
    fn random_access_and_file_size() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        bdos.set_dma(0x400);
        write_fcb_at(&mut mem, 0x100, "RAND.BIN");
        assert_eq!(bdos.dispatch(22, 0x100).a, 0);
        // Write record 5 (random) filled with 0x55.
        for j in 0..128 {
            mem[0x400 + j] = 0x55;
        }
        // Set random record = 5 via set_random_record after positioning.
        // Easiest: write the random record field directly in the FCB.
        let mut fcb_bytes = [0u8; 36];
        fcb_bytes.copy_from_slice(&mem[0x100..0x124]);
        let mut fcb = Fcb::from_bytes(&fcb_bytes);
        fcb.random_record = 5;
        let b = fcb.to_bytes();
        mem[0x100..0x124].copy_from_slice(&b);
        assert_eq!(bdos.dispatch(34, 0x100).a, 0); // write random
        // File size should be 6 records (hole records 0-4 + record 5).
        assert_eq!(bdos.dispatch(35, 0x100).a, 0);
        let fcb_bytes2 = {
            let mut x = [0u8; 36];
            x.copy_from_slice(&mem[0x100..0x124]);
            x
        };
        let fcb2 = Fcb::from_bytes(&fcb_bytes2);
        assert_eq!(fcb2.random_record, 6);
        // Read record 5 back.
        let mut fcb3 = fcb2.clone();
        fcb3.random_record = 5;
        let b3 = fcb3.to_bytes();
        mem[0x100..0x124].copy_from_slice(&b3);
        for j in 0..128 {
            mem[0x400 + j] = 0;
        }
        assert_eq!(bdos.dispatch(33, 0x100).a, 0);
        assert!(mem[0x400..0x480].iter().all(|&b| b == 0x55));
        // Read record 0 (hole) -> zeros.
        let mut fcb4 = fcb3.clone();
        fcb4.random_record = 0;
        let b4 = fcb4.to_bytes();
        mem[0x100..0x124].copy_from_slice(&b4);
        assert_eq!(bdos.dispatch(33, 0x100).a, 0);
        assert!(mem[0x400..0x480].iter().all(|&b| b == 0));
        // Read past EOF -> 1.
        let mut fcb5 = fcb4.clone();
        fcb5.random_record = 100;
        let b5 = fcb5.to_bytes();
        mem[0x100..0x124].copy_from_slice(&b5);
        assert_eq!(bdos.dispatch(33, 0x100).a, 1);
        // set_random_record: extent 1, current record 3 -> random 131.
        let mut fcb6 = fcb5.clone();
        fcb6.extent = 1;
        fcb6.current_record = 3;
        let b6 = fcb6.to_bytes();
        mem[0x100..0x124].copy_from_slice(&b6);
        assert_eq!(bdos.dispatch(36, 0x100).a, 0);
        let fcb7 = {
            let mut x = [0u8; 36];
            x.copy_from_slice(&mem[0x100..0x124]);
            Fcb::from_bytes(&x)
        };
        assert_eq!(fcb7.random_record, 131);
    }

    #[test]
    fn disk_and_user_numbers() {
        let (mut disk, mut console, mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        assert_eq!(bdos.dispatch(25, 0).a, 0); // current disk A
        bdos.dispatch(14, 1); // select B
        assert_eq!(bdos.dispatch(25, 0).a, 1);
        bdos.dispatch(13, 0); // reset disk system -> back to A
        assert_eq!(bdos.dispatch(25, 0).a, 0);
        assert_eq!(bdos.dispatch(32, 0xFF).a, 0); // get user
        assert_eq!(bdos.dispatch(32, 3).a, 3); // set user 3
        assert_eq!(bdos.dispatch(32, 0xFF).a, 3);
        assert_eq!(bdos.dispatch(24, 0).hl, 0x0001); // login vector
    }

    #[test]
    fn warm_boot_on_function_zero() {
        let (mut disk, mut console, mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        let r = bdos.dispatch(0, 0);
        assert_eq!(r.action, BdosAction::WarmBoot);
    }

    #[test]
    fn open_missing_file_returns_ff() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        write_fcb_at(&mut mem, 0x100, "NOPE.TXT");
        assert_eq!(bdos.dispatch(15, 0x100).a, 0xFF);
        // Make twice -> second fails.
        assert_eq!(bdos.dispatch(22, 0x100).a, 0);
        assert_eq!(bdos.dispatch(22, 0x100).a, 0xFF);
    }
}
