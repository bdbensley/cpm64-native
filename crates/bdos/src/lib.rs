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
//! * The BDOS owns a 26-entry drive table (A:-Z:). Each populated
//!   slot holds its own mounted [`cpmfs::CpmFs`]; empty slots are
//!   simply absent drives. The FCB drive byte is honored everywhere:
//!   0 = current drive, 1 = A:, ..., 26 = Z:. Selecting or first
//!   accessing a drive logs it in (mounts it and rebuilds its
//!   allocation bitmap); the login vector (function 24) is a native
//!   32-bit extension whose low 16 bits keep the CP/M 2.2 A:-P:
//!   meaning. Function 37 (reset drives) logs the masked drives back
//!   out so the next access re-reads the disk.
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

/// Number of drive slots in the BDOS drive table: A: through Z:.
pub const MAX_DRIVES: usize = 26;

/// CP/M64-native OS version (the BDOS crate version). BDOS function
/// 12 still reports the CP/M compatibility level (0x0022 = CP/M 2.2);
/// this is the native OS release version.
pub const OS_VERSION: &str = env!("CARGO_PKG_VERSION");

/// What backs a drive slot. The BDOS only needs the label for
/// reporting (e.g. the CCP's DRIVES command); all kinds behave the
/// same through the [`cpmfs::Disk`] trait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveKind {
    /// A disk on the ATA (IDE) bus, CP/M filesystem at sector 0.
    Ata,
    /// A CP/M filesystem at a fixed offset/partition on a larger disk.
    Partition,
    /// A RAM disk (volatile; contents lost on reboot).
    Ram,
    /// Backing store not described (host tests, legacy single disk).
    Unknown,
}

impl DriveKind {
    pub fn label(self) -> &'static str {
        match self {
            DriveKind::Ata => "ATA disk",
            DriveKind::Partition => "ATA partition",
            DriveKind::Ram => "RAM disk",
            DriveKind::Unknown => "disk",
        }
    }
}

/// One populated slot of the drive table: a mounted filesystem plus
/// its login / read-only state.
pub struct Drive<'a, D: Disk + ?Sized> {
    pub fs: CpmFs<'a, D>,
    pub kind: DriveKind,
    pub label: &'static str,
    logged_in: bool,
    read_only: bool,
}

impl<'a, D: Disk + ?Sized> Drive<'a, D> {
    pub fn new(fs: CpmFs<'a, D>, kind: DriveKind, label: &'static str) -> Self {
        Self { fs, kind, label, logged_in: false, read_only: false }
    }

    pub fn is_logged_in(&self) -> bool {
        self.logged_in
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Log the drive in: (re)mount it so the allocation bitmap is
    /// rebuilt from the directory on the disk. Idempotent.
    pub fn login(&mut self) -> Result<(), FsError> {
        if !self.logged_in {
            self.fs.mount()?;
            self.logged_in = true;
        }
        Ok(())
    }

    /// Log the drive out (BDOS reset-drive semantics): the next
    /// access re-mounts it, and any read-only status is cleared.
    pub fn reset(&mut self) {
        self.logged_in = false;
        self.read_only = false;
    }
}

/// Snapshot of one drive slot, for reporting (CCP DRIVES command).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveInfo {
    pub kind: DriveKind,
    pub label: &'static str,
    pub logged_in: bool,
    pub read_only: bool,
}

/// The BDOS drive table: 26 slots, A: (index 0) through Z: (25).
pub type DriveTable<'a, D> = [Option<Drive<'a, D>>; MAX_DRIVES];

/// An empty drive table (all slots absent).
pub fn empty_drive_table<'a, D: Disk + ?Sized>() -> DriveTable<'a, D> {
    core::array::from_fn(|_| None)
}

/// Result of a BDOS dispatch: A register, HL register, and action.
/// HL is 32 bits wide in this native ABI (the login / read-only
/// vectors need 26 bits); the low 16 bits keep their CP/M 2.2
/// meaning, so existing programs reading a 16-bit HL are unaffected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BdosResult {
    pub a: u8,
    pub hl: u32,
    pub action: BdosAction,
}

impl BdosResult {
    fn ok(a: u8) -> Self {
        Self { a, hl: 0, action: BdosAction::Continue }
    }
    fn ok_hl(a: u8, hl: u32) -> Self {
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
/// can use RAM disks and a fake console. All populated drives share
/// the disk type `D` (in the kernel, `dyn Disk + Send`, so ATA and
/// RAM disks sit in the same table).
pub struct Bdos<'a, D: Disk + ?Sized, C: Console + ?Sized> {
    /// The drive table: A: (0) through Z: (25). Empty slots are
    /// absent drives; selecting or accessing one is an error.
    pub drives: DriveTable<'a, D>,
    pub console: &'a mut C,
    /// Base added to every address the BDOS dereferences. 0 in the kernel
    /// (absolute virtual addresses); a test buffer's address in tests.
    pub mem_base: u64,
    pub dma: u64,
    pub current_disk: u8, // 0 = A, ..., 25 = Z
    pub user: u8,
    /// SEARCH FIRST/NEXT state: full match list (one DirEntry per extent),
    /// the drive the search ran on, the index of the next entry to
    /// return, and the start index of the batch currently in the DMA
    /// buffer (4 entries per batch).
    search_results: Vec<DirEntry>,
    search_drive: u8,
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
    /// Single-disk constructor (legacy): the filesystem becomes A:.
    pub fn new(fs: CpmFs<'a, D>, console: &'a mut C, mem_base: u64) -> Self {
        let mut drives = empty_drive_table();
        drives[0] = Some(Drive::new(fs, DriveKind::Unknown, "drive A"));
        Self::with_drives(drives, console, mem_base)
    }

    /// Drive-table constructor. The current drive starts at A: (or
    /// the first populated slot if A: is absent) and is logged in.
    pub fn with_drives(drives: DriveTable<'a, D>, console: &'a mut C, mem_base: u64) -> Self {
        let mut bdos = Self {
            drives,
            console,
            mem_base,
            dma: DEFAULT_DMA,
            current_disk: 0,
            user: 0,
            search_results: Vec::new(),
            search_drive: 0,
            search_pos: 0,
            search_batch_start: 0,
        };
        bdos.current_disk = bdos.default_drive();
        let current = bdos.current_disk;
        let _ = bdos.login_drive(current);
        bdos
    }

    /// A: if populated, else the first populated slot, else 0.
    fn default_drive(&self) -> u8 {
        if self.drive_present(0) {
            return 0;
        }
        for i in 0..MAX_DRIVES {
            if self.drives[i].is_some() {
                return i as u8;
            }
        }
        0
    }

    /// Install (or replace) the filesystem in a drive slot. The slot
    /// starts logged out; it logs in on first select/access (or
    /// immediately, if it is the current drive). Returns false for a
    /// drive number outside A:-Z:.
    pub fn mount_drive(
        &mut self,
        drive: u8,
        fs: CpmFs<'a, D>,
        kind: DriveKind,
        label: &'static str,
    ) -> bool {
        if (drive as usize) >= MAX_DRIVES {
            return false;
        }
        self.drives[drive as usize] = Some(Drive::new(fs, kind, label));
        if drive == self.current_disk {
            let _ = self.login_drive(drive);
        }
        true
    }

    pub fn drive_present(&self, drive: u8) -> bool {
        (drive as usize) < MAX_DRIVES && self.drives[drive as usize].is_some()
    }

    /// Bit vector of populated drives (bit 0 = A:, ..., bit 25 = Z:).
    pub fn present_vector(&self) -> u32 {
        let mut v = 0u32;
        for i in 0..MAX_DRIVES {
            if self.drives[i].is_some() {
                v |= 1u32 << i;
            }
        }
        v
    }

    pub fn drive_info(&self, drive: u8) -> Option<DriveInfo> {
        if (drive as usize) >= MAX_DRIVES {
            return None;
        }
        self.drives[drive as usize].as_ref().map(|d| DriveInfo {
            kind: d.kind,
            label: d.label,
            logged_in: d.logged_in,
            read_only: d.read_only,
        })
    }

    /// Log a drive in (mount it). False if absent or unmountable.
    fn login_drive(&mut self, drive: u8) -> bool {
        if (drive as usize) >= MAX_DRIVES {
            return false;
        }
        match self.drives[drive as usize].as_mut() {
            Some(d) => d.login().is_ok(),
            None => false,
        }
    }

    /// Resolve an FCB drive byte to a 0-based drive number:
    /// 0 (and '?', the search-all-users marker) = current drive,
    /// 1 = A:, ..., 26 = Z:. Anything else is invalid.
    fn resolve_drive(&self, fcb_drive: u8) -> Option<u8> {
        match fcb_drive {
            0 | b'?' => Some(self.current_disk),
            1..=26 => Some(fcb_drive - 1),
            _ => None,
        }
    }

    /// The drive an FCB refers to, logged in and ready. None if the
    /// drive byte is invalid, the slot is empty, or login fails.
    fn drive_for_fcb(&mut self, fcb: &Fcb) -> Option<(u8, &mut Drive<'a, D>)> {
        let drive = self.resolve_drive(fcb.drive)?;
        if !self.login_drive(drive) {
            return None;
        }
        let slot = self.drives[drive as usize].as_mut()?;
        Some((drive, slot))
    }

    fn clear_search(&mut self) {
        self.search_results.clear();
        self.search_pos = 0;
        self.search_batch_start = 0;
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

    /// Function 13: reset the disk system. Every drive is logged
    /// out and its read-only status cleared; the current drive goes
    /// back to A: (or the first populated slot) and is logged in.
    pub fn reset_disk_system(&mut self) {
        self.user = 0;
        self.dma = DEFAULT_DMA;
        self.clear_search();
        for slot in self.drives.iter_mut() {
            if let Some(d) = slot.as_mut() {
                d.reset();
            }
        }
        self.current_disk = self.default_drive();
        let current = self.current_disk;
        let _ = self.login_drive(current);
    }

    /// Function 14: select (and log in) a drive. 0 = A:, ..., 25 = Z:.
    /// Returns 0 on success, 0xFF if the drive is absent or cannot
    /// be logged in (the current drive is left unchanged then).
    pub fn select_disk(&mut self, disk: u8) -> u8 {
        if !self.login_drive(disk) {
            return 0xFF;
        }
        if disk != self.current_disk {
            self.clear_search();
        }
        self.current_disk = disk;
        0
    }

    pub fn get_current_disk(&self) -> u8 {
        self.current_disk
    }

    /// Function 24: the login vector — bit i set means drive i
    /// (A: = 0) is populated and logged in. 32 bits natively; the
    /// low 16 bits are the classic CP/M 2.2 A:-P: vector.
    pub fn get_login_vector(&self) -> u32 {
        let mut v = 0u32;
        for i in 0..MAX_DRIVES {
            if let Some(d) = self.drives[i].as_ref() {
                if d.logged_in {
                    v |= 1u32 << i;
                }
            }
        }
        v
    }

    pub fn get_alloc_vector(&self) -> u32 {
        0 // no allocation-vector address exposed (native ABI)
    }

    /// Function 29: the read-only vector — bit i set means drive i
    /// is write-protected (function 28).
    pub fn get_readonly_vector(&self) -> u32 {
        let mut v = 0u32;
        for i in 0..MAX_DRIVES {
            if let Some(d) = self.drives[i].as_ref() {
                if d.read_only {
                    v |= 1u32 << i;
                }
            }
        }
        v
    }

    /// Function 28: write-protect the current drive until it is reset.
    pub fn write_protect_current_disk(&mut self) {
        if let Some(d) = self.drives[self.current_disk as usize].as_mut() {
            d.read_only = true;
        }
    }

    pub fn get_disk_params(&self) -> u32 {
        0 // no DPB address exposed (native ABI); see drive_info()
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

    /// Function 37: reset the drives named in the 32-bit mask
    /// (bit 0 = A:, ..., bit 25 = Z:). A reset drive is logged out
    /// and its read-only status cleared, so the next select or file
    /// access re-mounts it and re-reads its directory — the way to
    /// pick up a changed disk. A search in progress on a reset
    /// drive is abandoned. The current drive stays selected; it
    /// simply logs in again on next use.
    pub fn reset_drives(&mut self, drives: u32) {
        for i in 0..MAX_DRIVES {
            if drives & (1u32 << i) != 0 {
                if let Some(d) = self.drives[i].as_mut() {
                    d.reset();
                }
                if self.search_drive == i as u8 {
                    self.clear_search();
                }
            }
        }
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

    /// Function 15: open file on the FCB's drive. Returns 0xFF if
    /// not found (or the drive is absent), else 0. Honors the extent
    /// in the FCB (opens that extent's entry) and stamps the FCB's
    /// drive byte with the resolved drive, so later sequential
    /// operations stay on this drive even if the current drive changes.
    pub fn open_file(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let (drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        let entries = match slot.fs.list_dir() {
            Ok(e) => e,
            Err(_) => return 0xFF,
        };
        // Find the entry for this name with the requested extent.
        let wanted_extent = fcb.extent as u16;
        for entry in &entries {
            if fcb.matches(entry) && entry.extent == wanted_extent {
                self.fill_fcb_from_entry(&mut fcb, entry);
                fcb.drive = drive + 1;
                fcb.current_record = 0;
                self.write_fcb(fcb_addr, &fcb);
                return 0;
            }
        }
        0xFF
    }

    /// Function 16: close file. The filesystem is kept consistent
    /// on every write, so close only validates the FCB's drive.
    pub fn close_file(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        if self.drive_for_fcb(&fcb).is_none() {
            return 0xFF;
        }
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
        let (drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        let entries = match slot.fs.list_dir() {
            Ok(e) => e,
            Err(_) => return 0xFF,
        };
        let matches: Vec<DirEntry> = entries
            .into_iter()
            .filter(|e| fcb.matches(e))
            .collect();
        if matches.is_empty() {
            self.clear_search();
            self.search_drive = drive;
            return 0xFF;
        }
        self.search_results = matches;
        self.search_drive = drive;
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

    /// Function 19: delete file (all extents) on the FCB's drive.
    /// 0xFF if not found, the drive is absent, or it is read-only.
    pub fn delete_file(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let (_drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        if slot.read_only {
            return 0xFF;
        }
        match slot.fs.delete(&name) {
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

    /// Function 20: read sequential from the FCB's drive. 0 = ok, 1 = EOF.
    pub fn read_seq(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let offset = Self::seq_offset(&fcb);
        let mut buf = [0u8; 128];
        let (_drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 1,
        };
        match slot.fs.read(&name, offset, &mut buf) {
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

    /// Function 21: write sequential to the FCB's drive. 0 = ok.
    pub fn write_seq(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let offset = Self::seq_offset(&fcb);
        let mut buf = [0u8; 128];
        self.read_dma(&mut buf);
        let (_drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        if slot.read_only {
            return 0xFF;
        }
        match slot.fs.write(&name, offset, &buf) {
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

    /// Function 22: make file on the FCB's drive. 0xFF if it
    /// already exists, the drive is absent, or it is read-only.
    /// Stamps the FCB's drive byte with the resolved drive.
    pub fn make_file(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let (drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        if slot.read_only {
            return 0xFF;
        }
        match slot.fs.create(&name) {
            Ok(()) => {
                fcb.drive = drive + 1;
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
        // Rename stays on one drive: the old FCB's drive. A new-name
        // drive byte naming a different drive is an error.
        let drive = match self.resolve_drive(fcb.drive) {
            Some(d) => d,
            None => return 0xFF,
        };
        if new_fcb.drive != 0 {
            match self.resolve_drive(new_fcb.drive) {
                Some(d) if d == drive => {}
                _ => return 0xFF,
            }
        }
        let (_drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        if slot.read_only {
            return 0xFF;
        }
        match slot.fs.rename(&old, &new) {
            Ok(()) => 0,
            Err(_) => 0xFF,
        }
    }

    /// Function 33: read random from the FCB's drive. 0 = ok, 1 = EOF.
    pub fn read_random(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let offset = (fcb.random_record as u64) * 128;
        let mut buf = [0u8; 128];
        let (_drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 1,
        };
        match slot.fs.read(&name, offset, &mut buf) {
            Ok(0) => 1,
            Ok(_) => {
                self.write_dma(&buf);
                0
            }
            Err(_) => 1,
        }
    }

    /// Function 34: write random to the FCB's drive. 0 = ok.
    pub fn write_random(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let offset = (fcb.random_record as u64) * 128;
        let mut buf = [0u8; 128];
        self.read_dma(&mut buf);
        let (_drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        if slot.read_only {
            return 0xFF;
        }
        match slot.fs.write(&name, offset, &buf) {
            Ok(()) => 0,
            Err(_) => 0xFF,
        }
    }

    /// Function 35: compute file size on the FCB's drive. Sets the
    /// FCB's random record field to the number of 128-byte records
    /// in the file, and stamps the drive byte with the resolved drive.
    pub fn compute_file_size(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let (drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        match slot.fs.file_size(&name) {
            Ok(size) => {
                let records = ((size + 127) / 128) as u32;
                fcb.drive = drive + 1;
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
            28 => {
                self.write_protect_current_disk();
                BdosResult::ok(0)
            }
            29 => BdosResult::ok_hl(0, self.get_readonly_vector()),
            30 => BdosResult::ok(0), // set file attributes: no-op
            31 => BdosResult::ok_hl(0, self.get_disk_params()),
            32 => BdosResult::ok(self.get_set_user(arg as u8)),
            33 => BdosResult::ok(self.read_random(arg)),
            34 => BdosResult::ok(self.write_random(arg)),
            35 => BdosResult::ok(self.compute_file_size(arg)),
            36 => BdosResult::ok(self.set_random_record(arg)),
            37 => {
                self.reset_drives(arg as u32);
                BdosResult::ok(0)
            }
            _ => BdosResult::ok(0), // functions 38/40 unimplemented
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
        // Single-disk BDOS: B: is absent, select fails, current stays A.
        assert_eq!(bdos.dispatch(14, 1).a, 0xFF);
        assert_eq!(bdos.dispatch(25, 0).a, 0);
        // Z: is a valid letter but also absent here.
        assert_eq!(bdos.dispatch(14, 25).a, 0xFF);
        assert_eq!(bdos.dispatch(25, 0).a, 0);
        bdos.dispatch(13, 0); // reset disk system -> A logged in
        assert_eq!(bdos.dispatch(25, 0).a, 0);
        assert_eq!(bdos.dispatch(32, 0xFF).a, 0); // get user
        assert_eq!(bdos.dispatch(32, 3).a, 3); // set user 3
        assert_eq!(bdos.dispatch(32, 0xFF).a, 3);
        assert_eq!(bdos.dispatch(24, 0).hl, 0x0001); // login vector: A only
        assert_eq!(bdos.present_vector(), 0x0001);
    }

    /// Write an FCB for `name` on drive `drive` (0 = A) into mem.
    fn write_fcb_drive_at(mem: &mut [u8; 65536], addr: usize, drive: u8, name: &str) {
        write_fcb_at(mem, addr, name);
        mem[addr] = drive + 1; // FCB drive byte: 1 = A
    }

    fn write_pattern_drive_at(mem: &mut [u8; 65536], addr: usize, drive: u8, pattern: &str) {
        write_pattern_at(mem, addr, pattern);
        mem[addr] = drive + 1;
    }

    /// Create `name` on `drive` with one record filled with `fill`.
    fn make_file_on(
        bdos: &mut Bdos<'_, RamDisk, TestConsole>,
        mem: &mut [u8; 65536],
        drive: u8,
        name: &str,
        fill: u8,
    ) {
        write_fcb_drive_at(mem, 0x100, drive, name);
        assert_eq!(bdos.dispatch(22, 0x100).a, 0, "make {} on drive {}", name, drive);
        for j in 0..128 {
            mem[0x400 + j] = fill;
        }
        assert_eq!(bdos.dispatch(21, 0x100).a, 0, "write {} on drive {}", name, drive);
        assert_eq!(bdos.dispatch(16, 0x100).a, 0);
    }

    #[test]
    fn drive_table_routes_files_per_drive() {
        let mut disk_a = RamDisk::new(DISK_SIZE as usize);
        let mut disk_b = RamDisk::new(DISK_SIZE as usize);
        let fs_a = setup(&mut disk_a);
        let fs_b = setup(&mut disk_b);
        let mut console = TestConsole::new();
        let mut mem = [0u8; 65536];
        let base = mem.as_ptr() as u64;
        let mut drives = empty_drive_table();
        drives[0] = Some(Drive::new(fs_a, DriveKind::Ram, "A RAM"));
        drives[1] = Some(Drive::new(fs_b, DriveKind::Ram, "B RAM"));
        let mut bdos = Bdos::with_drives(drives, &mut console, base);
        bdos.set_dma(0x400);

        // A is current and logged in; B is present but not yet logged in.
        assert_eq!(bdos.get_current_disk(), 0);
        assert_eq!(bdos.get_login_vector(), 0b01);
        assert_eq!(bdos.present_vector(), 0b11);

        // Same filename, different contents per drive.
        make_file_on(&mut bdos, &mut mem, 0, "SAME.TXT", b'A');
        make_file_on(&mut bdos, &mut mem, 1, "SAME.TXT", b'B');
        // Writing B via its FCB drive byte logged B in.
        assert_eq!(bdos.get_login_vector(), 0b11);

        // Read each drive's copy back through its FCB drive byte,
        // while A stays the current drive.
        for (drive, fill) in [(0u8, b'A'), (1u8, b'B')] {
            write_fcb_drive_at(&mut mem, 0x100, drive, "SAME.TXT");
            assert_eq!(bdos.dispatch(15, 0x100).a, 0);
            assert_eq!(bdos.dispatch(20, 0x100).a, 0);
            assert!(mem[0x400..0x480].iter().all(|&b| b == fill), "drive {}", drive);
        }
        assert_eq!(bdos.get_current_disk(), 0);

        // Search honors the FCB drive too: B-only file is invisible from A.
        make_file_on(&mut bdos, &mut mem, 1, "BONLY.TXT", b'X');
        write_pattern_drive_at(&mut mem, 0x100, 0, "????????.???");
        assert_eq!(bdos.dispatch(17, 0x100).a, 0);
        assert_eq!(&mem[0x401..0x409], b"SAME    ");
        assert_eq!(bdos.dispatch(18, 0).a, 0xFF); // nothing else on A
        write_pattern_drive_at(&mut mem, 0x100, 1, "BONLY.TXT");
        assert_eq!(bdos.dispatch(17, 0x100).a, 0);
        assert_eq!(&mem[0x401..0x409], b"BONLY   ");

        // Select B: works, current changes; Z: (absent) fails cleanly.
        assert_eq!(bdos.dispatch(14, 1).a, 0);
        assert_eq!(bdos.dispatch(25, 0).a, 1);
        assert_eq!(bdos.dispatch(14, 25).a, 0xFF);
        assert_eq!(bdos.dispatch(25, 0).a, 1);
        // Out-of-range drive numbers fail too.
        assert_eq!(bdos.dispatch(14, 26).a, 0xFF);
    }

    #[test]
    fn reset_drives_logs_out_and_relogin_works() {
        let mut disk_a = RamDisk::new(DISK_SIZE as usize);
        let mut disk_b = RamDisk::new(DISK_SIZE as usize);
        let fs_a = setup(&mut disk_a);
        let fs_b = setup(&mut disk_b);
        let mut console = TestConsole::new();
        let mut mem = [0u8; 65536];
        let base = mem.as_ptr() as u64;
        let mut drives = empty_drive_table();
        drives[0] = Some(Drive::new(fs_a, DriveKind::Ram, "A RAM"));
        drives[1] = Some(Drive::new(fs_b, DriveKind::Ram, "B RAM"));
        let mut bdos = Bdos::with_drives(drives, &mut console, base);
        bdos.set_dma(0x400);
        make_file_on(&mut bdos, &mut mem, 1, "BFILE.TXT", b'B');
        assert_eq!(bdos.get_login_vector(), 0b11);

        // Start a search on B, then reset B: login bit clears and the
        // in-progress search is abandoned.
        write_pattern_drive_at(&mut mem, 0x100, 1, "????????.???");
        assert_eq!(bdos.dispatch(17, 0x100).a, 0);
        bdos.dispatch(37, 0b10); // reset drive B
        assert_eq!(bdos.get_login_vector(), 0b01);
        assert_eq!(bdos.dispatch(18, 0).a, 0xFF);

        // Selecting B logs it in again; the file is still there.
        assert_eq!(bdos.dispatch(14, 1).a, 0);
        assert_eq!(bdos.get_login_vector(), 0b11);
        write_fcb_drive_at(&mut mem, 0x100, 1, "BFILE.TXT");
        assert_eq!(bdos.dispatch(15, 0x100).a, 0);

        // Resetting the current drive keeps it selected but logged
        // out; the next file access logs it back in.
        bdos.dispatch(37, 0b10);
        assert_eq!(bdos.get_current_disk(), 1);
        assert_eq!(bdos.get_login_vector(), 0b01);
        write_fcb_drive_at(&mut mem, 0x100, 1, "BFILE.TXT");
        assert_eq!(bdos.dispatch(15, 0x100).a, 0);
        assert_eq!(bdos.get_login_vector(), 0b11);

        // Reset disk system: back to A, only A logged in.
        bdos.dispatch(13, 0);
        assert_eq!(bdos.get_current_disk(), 0);
        assert_eq!(bdos.get_login_vector(), 0b01);
    }

    #[test]
    fn write_protect_blocks_writes_until_reset() {
        let mut disk_a = RamDisk::new(DISK_SIZE as usize);
        let mut disk_b = RamDisk::new(DISK_SIZE as usize);
        let fs_a = setup(&mut disk_a);
        let fs_b = setup(&mut disk_b);
        let mut console = TestConsole::new();
        let mut mem = [0u8; 65536];
        let base = mem.as_ptr() as u64;
        let mut drives = empty_drive_table();
        drives[0] = Some(Drive::new(fs_a, DriveKind::Ram, "A RAM"));
        drives[1] = Some(Drive::new(fs_b, DriveKind::Ram, "B RAM"));
        let mut bdos = Bdos::with_drives(drives, &mut console, base);
        bdos.set_dma(0x400);

        assert_eq!(bdos.dispatch(14, 1).a, 0); // select B
        bdos.dispatch(28, 0); // write-protect current drive (B)
        assert_eq!(bdos.get_readonly_vector(), 0b10);
        assert_eq!(bdos.dispatch(29, 0).hl, 0b10);
        // Writes to B fail; reads/searches still work; A is unaffected.
        write_fcb_drive_at(&mut mem, 0x100, 1, "NEW.TXT");
        assert_eq!(bdos.dispatch(22, 0x100).a, 0xFF);
        make_file_on(&mut bdos, &mut mem, 0, "AFILE.TXT", b'A');
        // Resetting B clears the protection.
        bdos.dispatch(37, 0b10);
        assert_eq!(bdos.get_readonly_vector(), 0);
        write_fcb_drive_at(&mut mem, 0x100, 1, "NEW.TXT");
        assert_eq!(bdos.dispatch(22, 0x100).a, 0);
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
