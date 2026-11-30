#![no_std]
extern crate alloc;

use alloc::{vec::Vec, string::String, format};
use alloc::string::ToString;

pub const SECTOR_SIZE: usize = 512;
pub const BLOCK_SIZE: usize = 2048;
pub const RECORD_SIZE: usize = 128;
pub const DIR_ENTRIES: usize = 64;
pub const DISK_SIZE: u64 = 8 * 1024 * 1024;
pub const DATA_START_SECTOR: u64 = 5;

/// Total sectors on the disk (8 MiB / 512).
pub const TOTAL_SECTORS: u64 = DISK_SIZE / SECTOR_SIZE as u64; // 16384

/// LBA where the CP/M filesystem lives inside the single install
/// image (`disk/install.img`). The install image is laid out as:
/// GPT + EFI system partition (from `disk/boot.img`), zero padding,
/// then the 8 MiB CP/M filesystem at this offset, then a relocated
/// backup GPT. The offset is 128 MiB — far beyond any plausible boot
/// image size (the boot image is ~15 MiB once the kernel embeds the
/// 8 MiB CP/M image), so it stays stable as the kernel grows.
/// Single source of truth: `tools/mkinstall` builds the image using
/// this constant, and the kernel probes ATA drives at this offset
/// (see `crates/kernel/src/disk.rs`). Do not change it in one place
/// without the other.
pub const INSTALL_CPM_LBA: u64 = 262144; // 128 MiB / 512 bytes per sector
/// Value stored in the superblock `total blocks` field, per spec.
/// Note: blocks are numbered 0..4094 (4095 values). Block 0 is never
/// allocated (0 is the "unused" sentinel in directory entries) and
/// block 4094 is not fully inside the disk (it would need sector 16384),
/// so the number of *usable* data blocks is 4093 (blocks 1..=4093).
/// See `usable_blocks()`.
pub const TOTAL_BLOCKS: u64 = 4095;
/// First usable data block number (block 0 is the unused sentinel).
pub const FIRST_DATA_BLOCK: u16 = 1;
/// Last fully-contained data block: sector 5 + 4093*4 = 16377, +3 = 16380 < 16384.
pub const LAST_DATA_BLOCK: u16 = 4093;
/// Number of data blocks that can actually hold data.
pub const fn usable_blocks() -> u64 {
    (LAST_DATA_BLOCK - FIRST_DATA_BLOCK + 1) as u64 // 4093
}

const DIR_START_SECTOR: u64 = 1;
const DIR_SECTORS: u64 = 4;
const ENTRIES_PER_SECTOR: usize = SECTOR_SIZE / 32; // 16
const BLOCKS_PER_EXTENT: usize = 8;
const RECORDS_PER_BLOCK: usize = BLOCK_SIZE / RECORD_SIZE; // 16
const RECORDS_PER_EXTENT: usize = BLOCKS_PER_EXTENT * RECORDS_PER_BLOCK; // 128
const MAGIC: &[u8; 8] = b"CPM64FS\0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskError {
    Io,
    OutOfRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    Disk(DiskError),
    NotFound,
    AlreadyExists,
    NoSpace,
    InvalidName,
    NotFormatted,
    Corrupt,
}

impl From<DiskError> for FsError {
    fn from(e: DiskError) -> Self {
        FsError::Disk(e)
    }
}

pub trait Disk {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError>;
    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError>;
    fn num_sectors(&self) -> u64;
}

/// A mutable reference to a disk is itself a disk (lets wrappers like
/// `OffsetDisk` borrow a disk instead of owning it).
impl<D: Disk + ?Sized> Disk for &mut D {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
        (**self).read_sector(lba, buf)
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
        (**self).write_sector(lba, buf)
    }

    fn num_sectors(&self) -> u64 {
        (**self).num_sectors()
    }
}

pub struct RamDisk {
    data: Vec<u8>,
}

impl RamDisk {
    /// Zero-filled disk. `size_bytes` must be a multiple of 512.
    pub fn new(size_bytes: usize) -> Self {
        assert!(size_bytes % SECTOR_SIZE == 0, "RamDisk size must be a multiple of 512");
        Self { data: alloc::vec![0u8; size_bytes] }
    }

    pub fn from_bytes(data: Vec<u8>) -> Self {
        Self { data }
    }

    /// Raw image bytes (e.g. for writing a disk image to a host file).
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.data
    }
}

impl Disk for RamDisk {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
        if lba >= self.num_sectors() {
            return Err(DiskError::OutOfRange);
        }
        let off = lba as usize * SECTOR_SIZE;
        buf.copy_from_slice(&self.data[off..off + SECTOR_SIZE]);
        Ok(())
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
        if lba >= self.num_sectors() {
            return Err(DiskError::OutOfRange);
        }
        let off = lba as usize * SECTOR_SIZE;
        self.data[off..off + SECTOR_SIZE].copy_from_slice(buf);
        Ok(())
    }

    fn num_sectors(&self) -> u64 {
        (self.data.len() / SECTOR_SIZE) as u64
    }
}

/// A `Disk` view into a window of another disk: sector `lba` of this
/// disk is sector `base + lba` of the inner disk. Used by the kernel
/// to mount a CP/M filesystem that lives at a fixed offset inside a
/// larger disk — the install image (`disk/install.img`), where the
/// filesystem sits at `INSTALL_CPM_LBA`.
pub struct OffsetDisk<D: Disk> {
    inner: D,
    base: u64,
    sectors: u64,
}

impl<D: Disk> OffsetDisk<D> {
    /// `sectors` is how many sectors the window holds (the CP/M disk
    /// is `TOTAL_SECTORS` = 16384). Reads/writes outside the window
    /// fail with `OutOfRange`.
    pub fn new(inner: D, base: u64, sectors: u64) -> Self {
        Self { inner, base, sectors }
    }

    /// Give the inner disk back (e.g. to mount it again differently).
    pub fn into_inner(self) -> D {
        self.inner
    }
}

impl<D: Disk> Disk for OffsetDisk<D> {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
        if lba >= self.sectors {
            return Err(DiskError::OutOfRange);
        }
        self.inner.read_sector(self.base + lba, buf)
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
        if lba >= self.sectors {
            return Err(DiskError::OutOfRange);
        }
        self.inner.write_sector(self.base + lba, buf)
    }

    fn num_sectors(&self) -> u64 {
        self.sectors
    }
}

/// Parse "HELLO.TXT" / "HELLO" into space-padded (name, ext).
/// Uppercases input. Rejects empty names, names > 8 chars, ext > 3 chars,
/// more than one '.', and characters outside [A-Z0-9_-$!#%&'()@^`{}~].
pub fn parse_name(name: &str) -> Result<([u8; 8], [u8; 3]), FsError> {
    if name.is_empty() {
        return Err(FsError::InvalidName);
    }
    let mut parts = name.split('.');
    let name_part = parts.next().unwrap_or("");
    let has_dot = name.contains('.');
    let ext_part = match parts.next() {
        Some(e) => e,
        None => "",
    };
    if parts.next().is_some() {
        return Err(FsError::InvalidName); // more than one '.'
    }
    if name_part.is_empty() || name_part.len() > 8 || ext_part.len() > 3 {
        return Err(FsError::InvalidName);
    }
    if has_dot && ext_part.is_empty() {
        return Err(FsError::InvalidName); // trailing '.' with no extension
    }
    // Validate characters on the raw input (before uppercasing).
    for c in name.chars() {
        if c == '.' {
            continue;
        }
        let ok = c.is_ascii_alphanumeric()
            || matches!(c, '_' | '-' | '$' | '!' | '#' | '%' | '&' | '\'' | '(' | ')' | '@' | '^' | '`' | '{' | '}' | '~');
        if !ok {
            return Err(FsError::InvalidName);
        }
    }
    let mut n = [b' '; 8];
    let mut e = [b' '; 3];
    for (i, c) in name_part.chars().enumerate() {
        n[i] = c.to_ascii_uppercase() as u8;
    }
    for (i, c) in ext_part.chars().enumerate() {
        e[i] = c.to_ascii_uppercase() as u8;
    }
    Ok((n, e))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: [u8; 8], // space-padded
    pub ext: [u8; 3],  // space-padded
    pub user: u8,
    pub extent: u16,      // extent number
    pub records: u8,      // records in this extent
    pub blocks: [u16; 8], // block numbers for this extent (0 = unused)
    pub size: u64,        // total file size in bytes (records*128 summed over extents)
}

impl DirEntry {
    pub fn full_name(&self) -> String {
        let name = trim_spaces(&self.name);
        let ext = trim_spaces(&self.ext);
        if ext.is_empty() {
            name
        } else {
            format!("{}.{}", name, ext)
        }
    }
}

fn trim_spaces(bytes: &[u8]) -> String {
    let s: String = bytes.iter().map(|&b| b as char).collect();
    s.trim_end().to_string()
}

/// A parsed on-disk directory entry plus its slot index (0..63).
#[derive(Debug, Clone)]
struct RawEntry {
    slot: usize,
    user: u8,
    name: [u8; 8],
    ext: [u8; 3],
    extent: u16,
    records: u8,
    blocks: [u16; 8],
}

impl RawEntry {
    fn to_dir_entry(&self, total_size: u64) -> DirEntry {
        DirEntry {
            name: self.name,
            ext: self.ext,
            user: self.user,
            extent: self.extent,
            records: self.records,
            blocks: self.blocks,
            size: total_size,
        }
    }

    fn to_bytes(&self) -> [u8; 32] {
        let mut b = [0u8; 32];
        b[0] = self.user;
        b[1..9].copy_from_slice(&self.name);
        b[9..12].copy_from_slice(&self.ext);
        b[12] = (self.extent & 0xFF) as u8;
        b[13] = 0; // S1
        b[14] = (self.extent >> 8) as u8;
        b[15] = self.records;
        for i in 0..8 {
            b[16 + i * 2..18 + i * 2].copy_from_slice(&self.blocks[i].to_le_bytes());
        }
        b
    }

    fn from_bytes(slot: usize, b: &[u8; 32]) -> Self {
        let mut blocks = [0u16; 8];
        for i in 0..8 {
            blocks[i] = u16::from_le_bytes([b[16 + i * 2], b[17 + i * 2]]);
        }
        let mut name = [0u8; 8];
        let mut ext = [0u8; 3];
        name.copy_from_slice(&b[1..9]);
        ext.copy_from_slice(&b[9..12]);
        RawEntry {
            slot,
            user: b[0],
            name,
            ext,
            extent: (b[12] as u16) | ((b[14] as u16) << 8),
            records: b[15],
            blocks,
        }
    }

    /// True for an empty/deleted slot: 0xE5 marker, an all-zero entry
    /// (freshly formatted directory), an all-space name, or a bogus
    /// user number (valid users are 0..=15).
    fn is_empty(b: &[u8; 32]) -> bool {
        if b[0] == 0xE5 {
            return true;
        }
        if b[0] > 15 {
            return true;
        }
        // All-zero entry (zero-filled directory after format).
        if b.iter().all(|&x| x == 0) {
            return true;
        }
        // Name all NULs or all spaces.
        if b[1..9].iter().all(|&x| x == 0 || x == b' ') {
            return true;
        }
        false
    }
}

pub struct CpmFs<'a, D: Disk + ?Sized> {
    disk: &'a mut D,
    /// bitmap[block] == true means the block is in use (or reserved).
    /// Index 0 (unused sentinel) and LAST_DATA_BLOCK+1.. are always true.
    bitmap: Vec<bool>,
    mounted: bool,
}

impl<'a, D: Disk + ?Sized> CpmFs<'a, D> {
    pub fn new(disk: &'a mut D) -> Self {
        let mut bitmap = alloc::vec![false; TOTAL_BLOCKS as usize];
        bitmap[0] = true; // block 0 is the "unused" sentinel, never allocated
        if (TOTAL_BLOCKS as usize) > (LAST_DATA_BLOCK as usize) + 1 {
            // Block 4094 is not fully inside the disk; never allocate it.
            bitmap[LAST_DATA_BLOCK as usize + 1] = true;
        }
        Self { disk, bitmap, mounted: false }
    }

    fn check_mounted(&self) -> Result<(), FsError> {
        if self.mounted {
            Ok(())
        } else {
            Err(FsError::NotFormatted)
        }
    }

    fn read_sector(&mut self, lba: u64) -> Result<[u8; SECTOR_SIZE], FsError> {
        let mut buf = [0u8; SECTOR_SIZE];
        self.disk.read_sector(lba, &mut buf)?;
        Ok(buf)
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; SECTOR_SIZE]) -> Result<(), FsError> {
        self.disk.write_sector(lba, buf)?;
        Ok(())
    }

    /// Read all live directory entries (skipping empty slots).
    fn read_directory(&mut self) -> Result<Vec<RawEntry>, FsError> {
        let mut out = Vec::new();
        for s in 0..DIR_SECTORS {
            let sector = self.read_sector(DIR_START_SECTOR + s)?;
            for i in 0..ENTRIES_PER_SECTOR {
                let off = i * 32;
                let mut raw = [0u8; 32];
                raw.copy_from_slice(&sector[off..off + 32]);
                if RawEntry::is_empty(&raw) {
                    continue;
                }
                let slot = (s as usize) * ENTRIES_PER_SECTOR + i;
                out.push(RawEntry::from_bytes(slot, &raw));
            }
        }
        Ok(out)
    }

    fn write_entry(&mut self, entry: &RawEntry) -> Result<(), FsError> {
        let sector_lba = DIR_START_SECTOR + (entry.slot / ENTRIES_PER_SECTOR) as u64;
        let mut sector = self.read_sector(sector_lba)?;
        let off = (entry.slot % ENTRIES_PER_SECTOR) * 32;
        sector[off..off + 32].copy_from_slice(&entry.to_bytes());
        self.write_sector(sector_lba, &sector)
    }

    fn clear_entry(&mut self, slot: usize) -> Result<(), FsError> {
        let sector_lba = DIR_START_SECTOR + (slot / ENTRIES_PER_SECTOR) as u64;
        let mut sector = self.read_sector(sector_lba)?;
        let off = (slot % ENTRIES_PER_SECTOR) * 32;
        for b in &mut sector[off..off + 32] {
            *b = 0;
        }
        sector[off] = 0xE5; // deleted / empty marker
        self.write_sector(sector_lba, &sector)
    }

    fn find_empty_slot(&mut self) -> Result<usize, FsError> {
        for s in 0..DIR_SECTORS {
            let sector = self.read_sector(DIR_START_SECTOR + s)?;
            for i in 0..ENTRIES_PER_SECTOR {
                let off = i * 32;
                let mut raw = [0u8; 32];
                raw.copy_from_slice(&sector[off..off + 32]);
                if RawEntry::is_empty(&raw) {
                    return Ok((s as usize) * ENTRIES_PER_SECTOR + i);
                }
            }
        }
        Err(FsError::NoSpace)
    }

    /// All extents of a file, sorted by extent number.
    fn file_extents(&mut self, name: &[u8; 8], ext: &[u8; 3]) -> Result<Vec<RawEntry>, FsError> {
        let mut v: Vec<RawEntry> = self
            .read_directory()?
            .into_iter()
            .filter(|e| e.name == *name && e.ext == *ext)
            .collect();
        v.sort_by_key(|e| e.extent);
        Ok(v)
    }

    fn total_size_of(extents: &[RawEntry]) -> u64 {
        extents.iter().map(|e| e.records as u64 * RECORD_SIZE as u64).sum()
    }

    fn total_records_of(extents: &[RawEntry]) -> u64 {
        extents.iter().map(|e| e.records as u64).sum()
    }

    fn alloc_block(&mut self) -> Result<u16, FsError> {
        for b in FIRST_DATA_BLOCK..=LAST_DATA_BLOCK {
            if !self.bitmap[b as usize] {
                self.bitmap[b as usize] = true;
                // Zero the block so holes / reused blocks read back as zeros.
                let zero = [0u8; SECTOR_SIZE];
                let base = DATA_START_SECTOR + b as u64 * 4;
                for s in 0..4 {
                    self.write_sector(base + s, &zero)?;
                }
                return Ok(b);
            }
        }
        Err(FsError::NoSpace)
    }

    fn free_block(&mut self, b: u16) {
        if (b as usize) < self.bitmap.len() && b != 0 {
            self.bitmap[b as usize] = false;
        }
    }

    fn rebuild_bitmap(&mut self) -> Result<(), FsError> {
        for b in self.bitmap.iter_mut() {
            *b = false;
        }
        self.bitmap[0] = true;
        if (TOTAL_BLOCKS as usize) > (LAST_DATA_BLOCK as usize) + 1 {
            self.bitmap[LAST_DATA_BLOCK as usize + 1] = true;
        }
        for e in self.read_directory()? {
            for &b in e.blocks.iter() {
                if b != 0 && (b as usize) < self.bitmap.len() {
                    self.bitmap[b as usize] = true;
                }
            }
        }
        Ok(())
    }

    /// Writes the superblock + an empty (zeroed) directory.
    pub fn format(&mut self) -> Result<(), FsError> {
        let mut sb = [0u8; SECTOR_SIZE];
        sb[0..8].copy_from_slice(MAGIC);
        sb[8..12].copy_from_slice(&(TOTAL_SECTORS as u32).to_le_bytes());
        sb[12..16].copy_from_slice(&(BLOCK_SIZE as u32).to_le_bytes());
        sb[16..20].copy_from_slice(&(DIR_ENTRIES as u32).to_le_bytes());
        sb[20..24].copy_from_slice(&(DATA_START_SECTOR as u32).to_le_bytes());
        sb[24..28].copy_from_slice(&(TOTAL_BLOCKS as u32).to_le_bytes());
        self.write_sector(0, &sb)?;
        let zero = [0u8; SECTOR_SIZE];
        for s in 0..DIR_SECTORS {
            self.write_sector(DIR_START_SECTOR + s, &zero)?;
        }
        for b in self.bitmap.iter_mut() {
            *b = false;
        }
        self.bitmap[0] = true;
        if (TOTAL_BLOCKS as usize) > (LAST_DATA_BLOCK as usize) + 1 {
            self.bitmap[LAST_DATA_BLOCK as usize + 1] = true;
        }
        self.mounted = true;
        Ok(())
    }

    /// Checks the magic, rebuilds the allocation bitmap by scanning the directory.
    pub fn mount(&mut self) -> Result<(), FsError> {
        let sb = self.read_sector(0)?;
        if &sb[0..8] != MAGIC {
            return Err(FsError::NotFormatted);
        }
        self.rebuild_bitmap()?;
        self.mounted = true;
        Ok(())
    }

    /// One entry per extent (a 2-extent file appears twice); sorted by name then extent.
    pub fn list_dir(&mut self) -> Result<Vec<DirEntry>, FsError> {
        self.check_mounted()?;
        let entries = self.read_directory()?;
        let mut out = Vec::new();
        for e in &entries {
            let total = Self::total_size_of(
                &entries
                    .iter()
                    .filter(|x| x.name == e.name && x.ext == e.ext)
                    .cloned()
                    .collect::<Vec<_>>(),
            );
            out.push(e.to_dir_entry(total));
        }
        out.sort_by(|a, b| {
            (a.name, a.ext, a.extent).cmp(&(b.name, b.ext, b.extent))
        });
        Ok(out)
    }

    /// Returns the FIRST extent entry (extent 0) with total size, or None.
    pub fn find(&mut self, name: &str) -> Result<Option<DirEntry>, FsError> {
        self.check_mounted()?;
        let (n, e) = parse_name(name)?;
        let extents = self.file_extents(&n, &e)?;
        if extents.is_empty() {
            return Ok(None);
        }
        let total = Self::total_size_of(&extents);
        // Prefer extent 0; fall back to the lowest extent if 0 is missing.
        let first = extents.iter().find(|x| x.extent == 0).unwrap_or(&extents[0]);
        Ok(Some(first.to_dir_entry(total)))
    }

    pub fn exists(&mut self, name: &str) -> Result<bool, FsError> {
        Ok(self.find(name)?.is_some())
    }

    /// Empty file (one extent entry, 0 records). Errors AlreadyExists.
    pub fn create(&mut self, name: &str) -> Result<(), FsError> {
        self.check_mounted()?;
        let (n, e) = parse_name(name)?;
        if !self.file_extents(&n, &e)?.is_empty() {
            return Err(FsError::AlreadyExists);
        }
        let slot = self.find_empty_slot()?;
        let entry = RawEntry {
            slot,
            user: 0,
            name: n,
            ext: e,
            extent: 0,
            records: 0,
            blocks: [0; 8],
        };
        self.write_entry(&entry)
    }

    /// Frees all its blocks + all extent entries.
    pub fn delete(&mut self, name: &str) -> Result<(), FsError> {
        self.check_mounted()?;
        let (n, e) = parse_name(name)?;
        let extents = self.file_extents(&n, &e)?;
        if extents.is_empty() {
            return Err(FsError::NotFound);
        }
        for entry in &extents {
            for &b in entry.blocks.iter() {
                if b != 0 {
                    self.free_block(b);
                }
            }
        }
        for entry in &extents {
            self.clear_entry(entry.slot)?;
        }
        Ok(())
    }

    pub fn rename(&mut self, old: &str, new: &str) -> Result<(), FsError> {
        self.check_mounted()?;
        let (on, oe) = parse_name(old)?;
        let (nn, ne) = parse_name(new)?;
        let extents = self.file_extents(&on, &oe)?;
        if extents.is_empty() {
            return Err(FsError::NotFound);
        }
        if !self.file_extents(&nn, &ne)?.is_empty() {
            return Err(FsError::AlreadyExists);
        }
        for mut entry in extents {
            entry.name = nn;
            entry.ext = ne;
            self.write_entry(&entry)?;
        }
        Ok(())
    }

    /// Returns bytes read (0 at EOF); reads across extents.
    pub fn read(&mut self, name: &str, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        self.check_mounted()?;
        let (n, e) = parse_name(name)?;
        let extents = self.file_extents(&n, &e)?;
        if extents.is_empty() {
            return Err(FsError::NotFound);
        }
        let size = Self::total_size_of(&extents);
        if offset >= size || buf.is_empty() {
            return Ok(0);
        }
        let to_read = core::cmp::min(buf.len() as u64, size - offset) as usize;
        let mut read = 0usize;
        while read < to_read {
            let file_pos = offset + read as u64;
            let record_idx = file_pos / RECORD_SIZE as u64;
            let extent_idx = (record_idx / RECORDS_PER_EXTENT as u64) as u16;
            let rec_in_ext = (record_idx % RECORDS_PER_EXTENT as u64) as usize;
            let block_idx = rec_in_ext / RECORDS_PER_BLOCK;
            let offset_in_block = (rec_in_ext % RECORDS_PER_BLOCK) * RECORD_SIZE
                + (file_pos % RECORD_SIZE as u64) as usize;
            let extent = extents.iter().find(|x| x.extent == extent_idx);
            let block = extent.map(|x| x.blocks[block_idx]).unwrap_or(0);
            // Chunk is bounded by the end of the current sector and the request.
            let sector_off = offset_in_block % SECTOR_SIZE;
            let chunk = core::cmp::min(to_read - read, SECTOR_SIZE - sector_off);
            if block == 0 {
                // Hole / unallocated block: zeros.
                for b in &mut buf[read..read + chunk] {
                    *b = 0;
                }
            } else {
                let lba = DATA_START_SECTOR + block as u64 * 4 + (offset_in_block / SECTOR_SIZE) as u64;
                let sector = self.read_sector(lba)?;
                buf[read..read + chunk].copy_from_slice(&sector[sector_off..sector_off + chunk]);
            }
            read += chunk;
        }
        Ok(read)
    }

    /// Extends the file as needed, allocating blocks/extents; creates the
    /// file if it does not exist.
    pub fn write(&mut self, name: &str, offset: u64, data: &[u8]) -> Result<(), FsError> {
        self.check_mounted()?;
        if data.is_empty() {
            // Still ensure the file exists (matches "creates if not exists").
            let (n, e) = parse_name(name)?;
            if self.file_extents(&n, &e)?.is_empty() {
                return self.create(name);
            }
            return Ok(());
        }
        let (n, e) = parse_name(name)?;
        let mut extents = self.file_extents(&n, &e)?;
        if extents.is_empty() {
            self.create(name)?;
            extents = self.file_extents(&n, &e)?;
        }
        let old_records = Self::total_records_of(&extents);
        let new_end = offset + data.len() as u64;
        let needed_records = new_end.div_ceil(RECORD_SIZE as u64);
        let needed_extents = needed_records.div_ceil(RECORDS_PER_EXTENT as u64) as usize;

        // Create missing extent entries.
        while extents.len() < needed_extents {
            let idx = extents.len() as u16;
            let slot = self.find_empty_slot()?;
            let entry = RawEntry {
                slot,
                user: 0,
                name: n,
                ext: e,
                extent: idx,
                records: 0,
                blocks: [0; 8],
            };
            self.write_entry(&entry)?;
            extents.push(entry);
        }
        extents.sort_by_key(|x| x.extent);

        // Allocate blocks for every record that will exist after this write
        // but does not have a block yet (covers holes from offset writes).
        let mut dirty = false;
        for rec in old_records..needed_records {
            let extent_idx = (rec / RECORDS_PER_EXTENT as u64) as usize;
            let rec_in_ext = (rec % RECORDS_PER_EXTENT as u64) as usize;
            let block_idx = rec_in_ext / RECORDS_PER_BLOCK;
            if extents[extent_idx].blocks[block_idx] == 0 {
                let b = self.alloc_block()?;
                extents[extent_idx].blocks[block_idx] = b;
                dirty = true;
            }
        }
        // Also cover records below old_records whose block is somehow 0
        // (defensive; should not happen for a well-formed file).
        for rec in 0..old_records {
            let extent_idx = (rec / RECORDS_PER_EXTENT as u64) as usize;
            let rec_in_ext = (rec % RECORDS_PER_EXTENT as u64) as usize;
            let block_idx = rec_in_ext / RECORDS_PER_BLOCK;
            if extents[extent_idx].blocks[block_idx] == 0 {
                let b = self.alloc_block()?;
                extents[extent_idx].blocks[block_idx] = b;
                dirty = true;
            }
        }
        // Update per-extent record counts.
        for (i, entry) in extents.iter_mut().enumerate() {
            let start = i as u64 * RECORDS_PER_EXTENT as u64;
            let count = if needed_records > start {
                core::cmp::min(RECORDS_PER_EXTENT as u64, needed_records - start) as u8
            } else {
                0
            };
            if entry.records != count {
                entry.records = count;
                dirty = true;
            }
        }
        if dirty {
            for entry in &extents {
                self.write_entry(entry)?;
            }
        }

        // Write the data, read-modify-write per sector.
        let mut written = 0usize;
        while written < data.len() {
            let file_pos = offset + written as u64;
            let record_idx = file_pos / RECORD_SIZE as u64;
            let extent_idx = (record_idx / RECORDS_PER_EXTENT as u64) as usize;
            let rec_in_ext = (record_idx % RECORDS_PER_EXTENT as u64) as usize;
            let block_idx = rec_in_ext / RECORDS_PER_BLOCK;
            let offset_in_block =
                (rec_in_ext % RECORDS_PER_BLOCK) * RECORD_SIZE + (file_pos % RECORD_SIZE as u64) as usize;
            let block = extents[extent_idx].blocks[block_idx];
            if block == 0 {
                return Err(FsError::Corrupt);
            }
            let sector_off = offset_in_block % SECTOR_SIZE;
            let chunk = core::cmp::min(data.len() - written, SECTOR_SIZE - sector_off);
            let lba = DATA_START_SECTOR + block as u64 * 4 + (offset_in_block / SECTOR_SIZE) as u64;
            let mut sector = self.read_sector(lba)?;
            sector[sector_off..sector_off + chunk]
                .copy_from_slice(&data[written..written + chunk]);
            self.write_sector(lba, &sector)?;
            written += chunk;
        }
        Ok(())
    }

    pub fn file_size(&mut self, name: &str) -> Result<u64, FsError> {
        self.check_mounted()?;
        let (n, e) = parse_name(name)?;
        let extents = self.file_extents(&n, &e)?;
        if extents.is_empty() {
            return Err(FsError::NotFound);
        }
        Ok(Self::total_size_of(&extents))
    }

    pub fn free_blocks(&self) -> u64 {
        self.bitmap.iter().filter(|&&used| !used).count() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn fresh_fs() -> RamDisk {
        RamDisk::new(DISK_SIZE as usize)
    }

    #[test]
    fn format_and_mount() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        assert_eq!(fs.free_blocks(), usable_blocks());
        assert_eq!(fs.list_dir().unwrap().len(), 0);
        drop(fs);
        let mut fs2 = CpmFs::new(&mut disk);
        fs2.mount().unwrap();
        assert_eq!(fs2.list_dir().unwrap().len(), 0);
    }

    #[test]
    fn mount_unformatted_errors() {
        let mut disk = fresh_fs(); // all zeros: no magic
        let mut fs = CpmFs::new(&mut disk);
        assert_eq!(fs.mount(), Err(FsError::NotFormatted));
        // Operations before mount/format also report NotFormatted.
        assert_eq!(fs.list_dir(), Err(FsError::NotFormatted));
    }

    #[test]
    fn create_write_read_small() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        fs.create("HELLO.TXT").unwrap();
        assert!(fs.exists("hello.txt").unwrap()); // case-insensitive input
        assert_eq!(fs.file_size("HELLO.TXT").unwrap(), 0);
        fs.write("HELLO.TXT", 0, b"Hello, CP/M!").unwrap();
        assert_eq!(fs.file_size("HELLO.TXT").unwrap(), 128); // 1 record, rounded up
        // Read fills the whole buffer up to the (record-rounded) file size.
        let mut buf = [0u8; 32];
        let n = fs.read("HELLO.TXT", 0, &mut buf).unwrap();
        assert_eq!(n, 32);
        assert_eq!(&buf[..12], b"Hello, CP/M!");
        assert_eq!(&buf[12..], [0u8; 20]);
        // Rest of the record reads back as zeros.
        let mut buf2 = [0u8; 128];
        let n2 = fs.read("HELLO.TXT", 0, &mut buf2).unwrap();
        assert_eq!(n2, 128);
        assert_eq!(&buf2[12..], [0u8; 116]);
    }

    #[test]
    fn write_creates_file_if_missing() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        fs.write("NEW.TXT", 0, b"data").unwrap();
        assert!(fs.exists("NEW.TXT").unwrap());
        assert_eq!(fs.file_size("NEW.TXT").unwrap(), 128);
    }

    #[test]
    fn multi_block_file() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        fs.write("BIG.BIN", 0, &data).unwrap();
        // 5000 bytes -> 40 records -> 5120 bytes, 3 blocks (2048*2=4096 < 5000).
        assert_eq!(fs.file_size("BIG.BIN").unwrap(), 40 * 128);
        let mut out = vec![0u8; 5000];
        let n = fs.read("BIG.BIN", 0, &mut out).unwrap();
        assert_eq!(n, 5000);
        assert_eq!(out, data);
        // Offset read.
        let mut mid = [0u8; 100];
        let n = fs.read("BIG.BIN", 2048, &mut mid).unwrap();
        assert_eq!(n, 100);
        assert_eq!(&mid[..], &data[2048..2148]);
    }

    #[test]
    fn multi_extent_file() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        // > 16 KiB = more than one extent (16384 bytes / extent).
        let data: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        fs.write("HUGE.BIN", 0, &data).unwrap();
        assert_eq!(fs.file_size("HUGE.BIN").unwrap(), 157 * 128); // ceil(20000/128)=157 records
        let mut out = vec![0u8; 20_000];
        let n = fs.read("HUGE.BIN", 0, &mut out).unwrap();
        assert_eq!(n, 20_000);
        assert_eq!(out, data);
        // list_dir shows one entry per extent, sorted.
        let list = fs.list_dir().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].extent, 0);
        assert_eq!(list[1].extent, 1);
        assert_eq!(list[0].records, 128);
        assert_eq!(list[1].records, 29); // 157 - 128
        assert_eq!(list[0].size, 157 * 128);
        assert_eq!(list[1].size, 157 * 128);
        // find() returns extent 0 with the total size.
        let found = fs.find("HUGE.BIN").unwrap().unwrap();
        assert_eq!(found.extent, 0);
        assert_eq!(found.size, 157 * 128);
        assert_eq!(found.full_name(), "HUGE.BIN");
    }

    #[test]
    fn read_at_eof_returns_zero() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        fs.write("A.TXT", 0, b"abc").unwrap();
        let mut buf = [0u8; 10];
        assert_eq!(fs.read("A.TXT", 128, &mut buf).unwrap(), 0);
        assert_eq!(fs.read("A.TXT", 1000, &mut buf).unwrap(), 0);
        // Partial read at the tail returns only what remains.
        assert_eq!(fs.read("A.TXT", 120, &mut buf).unwrap(), 8);
        // Missing file.
        assert_eq!(fs.read("NOPE.TXT", 0, &mut buf), Err(FsError::NotFound));
    }

    #[test]
    fn delete_frees_blocks_and_reuses_them() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        let before = fs.free_blocks();
        let data = vec![0xAAu8; 5000];
        fs.write("DEL.BIN", 0, &data).unwrap();
        let after_write = fs.free_blocks();
        assert!(after_write < before);
        assert_eq!(before - after_write, 3); // 3 blocks for 5000 bytes
        fs.delete("DEL.BIN").unwrap();
        assert_eq!(fs.free_blocks(), before);
        assert!(!fs.exists("DEL.BIN").unwrap());
        assert_eq!(fs.delete("DEL.BIN"), Err(FsError::NotFound));
        // A subsequent create reuses the freed blocks (lowest-first allocation).
        fs.write("NEW.BIN", 0, &data).unwrap();
        assert_eq!(fs.free_blocks(), after_write);
        let list = fs.list_dir().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].blocks[0], 1); // lowest free block reused
    }

    #[test]
    fn rename_works() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        fs.write("OLD.TXT", 0, b"keep me").unwrap();
        fs.create("OTHER.TXT").unwrap();
        // Rename onto an existing name fails.
        assert_eq!(fs.rename("OLD.TXT", "OTHER.TXT"), Err(FsError::AlreadyExists));
        fs.rename("OLD.TXT", "NEW.TXT").unwrap();
        assert!(!fs.exists("OLD.TXT").unwrap());
        assert!(fs.exists("NEW.TXT").unwrap());
        let mut buf = [0u8; 7];
        let n = fs.read("NEW.TXT", 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"keep me");
        assert_eq!(fs.rename("MISSING.TXT", "X.TXT"), Err(FsError::NotFound));
    }

    #[test]
    fn list_dir_ordering_and_contents() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        fs.create("ZEBRA.TXT").unwrap();
        fs.create("ALPHA").unwrap();
        fs.create("MIDDLE.DOC").unwrap();
        let list = fs.list_dir().unwrap();
        let names: Vec<String> = list.iter().map(|e| e.full_name()).collect();
        assert_eq!(names, vec!["ALPHA", "MIDDLE.DOC", "ZEBRA.TXT"]);
        assert_eq!(list[0].full_name(), "ALPHA");
        // Duplicate create fails.
        assert_eq!(fs.create("ALPHA"), Err(FsError::AlreadyExists));
        // find() returns None for a missing file.
        assert_eq!(fs.find("NOPE.TXT").unwrap(), None);
    }

    #[test]
    fn invalid_names_rejected() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        for bad in [
            "",
            "TOOLONGNAME.TXT", // name > 8
            "HELLO.TOOLONG",   // ext > 3
            "A.B.C",           // two dots
            "HEL LO.TXT",      // space
            "HELLO/TXT",
            "HELLO*.TXT",
            ".TXT", // empty name part
            "HELLO.",
        ] {
            assert_eq!(fs.create(bad), Err(FsError::InvalidName), "name: {bad:?}");
        }
        // Valid edge cases.
        assert!(parse_name("HELLO").unwrap().1 == [b' '; 3]);
        assert!(parse_name("a.b").unwrap().0[0] == b'A');
        fs.create("OK-1.TXT").unwrap();
        assert!(fs.exists("OK-1.TXT").unwrap());
    }

    #[test]
    fn write_at_offset_hole_reads_zeros() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        fs.write("HOLE.BIN", 0, b"start").unwrap();
        // Write at offset 4096, leaving a hole from 128..4096.
        fs.write("HOLE.BIN", 4096, b"end!").unwrap();
        assert_eq!(fs.file_size("HOLE.BIN").unwrap(), 4096 + 128);
        let mut buf = vec![0u8; 4224];
        let n = fs.read("HOLE.BIN", 0, &mut buf).unwrap();
        assert_eq!(n, 4224);
        assert_eq!(&buf[..5], b"start");
        assert!(buf[128..4096].iter().all(|&b| b == 0));
        assert_eq!(&buf[4096..4100], b"end!");
        // Hole over a reused (previously dirty) block also reads zeros:
        // delete a file full of 0xFF, then write a holey file reusing its blocks.
        let mut disk2 = fresh_fs();
        let mut fs2 = CpmFs::new(&mut disk2);
        fs2.format().unwrap();
        fs2.write("DIRTY.BIN", 0, &vec![0xFFu8; 8192]).unwrap();
        fs2.delete("DIRTY.BIN").unwrap();
        fs2.write("HOLE2.BIN", 8192, b"tail").unwrap();
        let mut buf2 = vec![0u8; 8320];
        let n2 = fs2.read("HOLE2.BIN", 0, &mut buf2).unwrap();
        assert_eq!(n2, 8320);
        assert!(buf2[..8192].iter().all(|&b| b == 0));
        assert_eq!(&buf2[8192..8196], b"tail");
    }

    #[test]
    fn ramdisk_sector_read_write() {
        let mut disk = RamDisk::new(1024);
        assert_eq!(disk.num_sectors(), 2);
        let mut w = [0u8; 512];
        w[0] = 0x42;
        w[511] = 0x99;
        disk.write_sector(1, &w).unwrap();
        let mut r = [0u8; 512];
        disk.read_sector(1, &mut r).unwrap();
        assert_eq!(r, w);
        // Sector 0 untouched.
        let mut r0 = [0u8; 512];
        disk.read_sector(0, &mut r0).unwrap();
        assert_eq!(r0, [0u8; 512]);
        // Out of range.
        assert_eq!(disk.read_sector(2, &mut r), Err(DiskError::OutOfRange));
        assert_eq!(disk.write_sector(2, &w), Err(DiskError::OutOfRange));
        // from_bytes round-trip.
        let disk2 = RamDisk::from_bytes(vec![7u8; 512]);
        assert_eq!(disk2.num_sectors(), 1);
        assert_eq!(disk2.as_bytes()[0], 7);
    }

    #[test]
    fn offset_disk_window() {
        // Inner disk: 4 sectors, each filled with its sector number.
        let mut inner = RamDisk::new(4 * 512);
        for s in 0..4u64 {
            let mut buf = [s as u8; 512];
            buf[0] = s as u8;
            inner.write_sector(s, &buf).unwrap();
        }
        // Window of 2 sectors starting at inner sector 1.
        let mut win = OffsetDisk::new(inner, 1, 2);
        assert_eq!(win.num_sectors(), 2);
        let mut r = [0u8; 512];
        win.read_sector(0, &mut r).unwrap();
        assert_eq!(r[0], 1);
        win.read_sector(1, &mut r).unwrap();
        assert_eq!(r[0], 2);
        // Writes land at base + lba in the inner disk.
        let w = [0xAB; 512];
        win.write_sector(1, &w).unwrap();
        // Out of the window: errors, and the inner disk is untouched there.
        assert_eq!(win.read_sector(2, &mut r), Err(DiskError::OutOfRange));
        assert_eq!(win.write_sector(2, &w), Err(DiskError::OutOfRange));
        // A filesystem mounted on the window sees only the window.
        let mut fs = CpmFs::new(&mut win);
        // The window is not a formatted filesystem (sector 1 of the
        // inner disk has no magic), so mount fails cleanly.
        assert_eq!(fs.mount(), Err(FsError::NotFormatted));
    }

    #[test]
    fn offset_disk_mounts_filesystem_at_offset() {
        // Build a real filesystem on a RamDisk, then view it through
        // an offset window placed at INSTALL_CPM_LBA inside a bigger
        // backing disk — the install-image layout in miniature.
        let mut backing = RamDisk::new((INSTALL_CPM_LBA as usize + TOTAL_SECTORS as usize) * 512);
        {
            let mut win = OffsetDisk::new(&mut backing, INSTALL_CPM_LBA, TOTAL_SECTORS);
            let mut fs = CpmFs::new(&mut win);
            fs.format().unwrap();
            fs.write("AT.OFF", 0, b"offset works").unwrap();
        }
        // Remount through a fresh window and read back.
        let mut win2 = OffsetDisk::new(&mut backing, INSTALL_CPM_LBA, TOTAL_SECTORS);
        let mut fs2 = CpmFs::new(&mut win2);
        fs2.mount().unwrap();
        let mut buf = [0u8; 12];
        assert_eq!(fs2.read("AT.OFF", 0, &mut buf).unwrap(), 12);
        assert_eq!(&buf, b"offset works");
        // And the plain (offset-0) view of the backing disk is not a
        // filesystem — the magic lives at the offset, not at sector 0.
        let mut fs0 = CpmFs::new(&mut backing);
        assert_eq!(fs0.mount(), Err(FsError::NotFormatted));
    }

    #[test]
    fn exact_on_disk_layout() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        fs.write("HELLO.TXT", 0, &[b'A'; 300]).unwrap();
        drop(fs);

        // Sector 0: superblock, read straight off the disk.
        let mut sb = [0u8; 512];
        disk.read_sector(0, &mut sb).unwrap();
        assert_eq!(&sb[0..8], b"CPM64FS\0");
        assert_eq!(u32::from_le_bytes(sb[8..12].try_into().unwrap()), 16384);
        assert_eq!(u32::from_le_bytes(sb[12..16].try_into().unwrap()), 2048);
        assert_eq!(u32::from_le_bytes(sb[16..20].try_into().unwrap()), 64);
        assert_eq!(u32::from_le_bytes(sb[20..24].try_into().unwrap()), 5);
        assert_eq!(u32::from_le_bytes(sb[24..28].try_into().unwrap()), 4095);
        assert!(sb[28..].iter().all(|&b| b == 0));

        // Sector 1: first directory entry, checked byte by byte.
        let mut dir = [0u8; 512];
        disk.read_sector(1, &mut dir).unwrap();
        let e = &dir[0..32];
        assert_eq!(e[0], 0); // user 0
        assert_eq!(&e[1..9], b"HELLO   ");
        assert_eq!(&e[9..12], b"TXT");
        assert_eq!(e[12], 0); // extent low
        assert_eq!(e[13], 0); // S1
        assert_eq!(e[14], 0); // extent high
        assert_eq!(e[15], 3); // ceil(300/128) = 3 records
        assert_eq!(u16::from_le_bytes([e[16], e[17]]), 1); // first data block
        assert_eq!(&e[18..32], &[0u8; 14]); // remaining block slots unused
        // Remaining directory entries are empty (zero-filled after format).
        assert!(dir[32..].iter().all(|&b| b == 0));

        // Data: block 1 starts at sector 5 + 1*4 = 9, holds the 300 'A' bytes.
        let mut data_sec = [0u8; 512];
        disk.read_sector(9, &mut data_sec).unwrap();
        assert!(data_sec[..300].iter().all(|&b| b == b'A'));
        assert!(data_sec[300..].iter().all(|&b| b == 0));

        // And it still mounts and reads back through the FS.
        let mut fs2 = CpmFs::new(&mut disk);
        fs2.mount().unwrap();
        assert_eq!(fs2.free_blocks(), usable_blocks() - 1);
        let mut buf = [0u8; 300];
        assert_eq!(fs2.read("HELLO.TXT", 0, &mut buf).unwrap(), 300);
        assert!(buf.iter().all(|&b| b == b'A'));
    }

    #[test]
    fn mount_rebuilds_bitmap() {
        let mut disk = fresh_fs();
        {
            let mut fs = CpmFs::new(&mut disk);
            fs.format().unwrap();
            fs.write("KEEP.BIN", 0, &vec![1u8; 3000]).unwrap();
        }
        // Fresh mount: bitmap rebuilt from the directory, blocks stay used.
        let mut fs = CpmFs::new(&mut disk);
        fs.mount().unwrap();
        assert_eq!(fs.free_blocks(), usable_blocks() - 2);
        let mut buf = vec![0u8; 3000];
        assert_eq!(fs.read("KEEP.BIN", 0, &mut buf).unwrap(), 3000);
        fs.delete("KEEP.BIN").unwrap();
        assert_eq!(fs.free_blocks(), usable_blocks());
    }

    #[test]
    fn overwrite_in_place_and_extend() {
        let mut disk = fresh_fs();
        let mut fs = CpmFs::new(&mut disk);
        fs.format().unwrap();
        fs.write("F.TXT", 0, b"0123456789").unwrap();
        fs.write("F.TXT", 0, b"AB").unwrap(); // overwrite, no growth
        assert_eq!(fs.file_size("F.TXT").unwrap(), 128);
        let mut buf = [0u8; 10];
        assert_eq!(fs.read("F.TXT", 0, &mut buf).unwrap(), 10);
        assert_eq!(&buf, b"AB23456789");
        // Append past the end.
        fs.write("F.TXT", 128, b"second record").unwrap();
        assert_eq!(fs.file_size("F.TXT").unwrap(), 256);
        let mut buf2 = [0u8; 13];
        assert_eq!(fs.read("F.TXT", 128, &mut buf2).unwrap(), 13);
        assert_eq!(&buf2, b"second record");
    }
}
