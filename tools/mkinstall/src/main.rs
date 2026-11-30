//! Build a single install image (`disk/install.img`) from the UEFI
//! boot image (`disk/boot.img`) and the CP/M filesystem image
//! (`disk/cpm.img`).
//!
//! Layout of the output image (all sizes in 512-byte sectors):
//! ```text
//! LBA 0              protective MBR
//! LBA 1              primary GPT header
//! LBA 2..33          primary partition entries (128 x 128 bytes)
//! LBA 34..14369      EFI system partition (from boot.img; size varies)
//! LBA 14370..262143  zero padding
//! LBA 262144         CP/M filesystem (16384 sectors = 8 MiB)
//!   ..278527
//! LBA 278528..278559 backup partition entries
//! LBA 278560         backup GPT header
//! ```
//! The CP/M offset is `cpmfs::INSTALL_CPM_LBA` — the single source
//! of truth shared with the kernel, which probes ATA drives at that
//! offset (see `crates/kernel/src/disk.rs`). The 33 sectors after
//! the CP/M image hold the relocated backup GPT, so the backup GPT
//! never overlaps the filesystem: the CP/M partition's last LBA is
//! exactly the last usable LBA.
//!
//! Usage: `mkinstall <boot.img> <cpm.img> <install.img>`

use cpmfs::{DISK_SIZE, INSTALL_CPM_LBA, TOTAL_SECTORS};
use std::env;
use std::fs;
use std::process::exit;

const SECTOR: u64 = 512;
/// Sectors the backup GPT occupies: 32 for the entries + 1 header.
const BACKUP_GPT_SECTORS: u64 = 33;
/// Linux filesystem partition type GUID, stored little-endian as GPT
/// does (0FC63DAF-8483-4772-8E79-3D69D8477DE4).
const LINUX_FS_TYPE_GUID: [u8; 16] = [
    0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4,
];
/// Fixed unique GUID for the CP/M partition
/// (5A4B3C2D-1E2F-4A5B-8C9D-0E1F2A3B4C5D).
const CPM_PART_UNIQUE_GUID: [u8; 16] = [
    0x2D, 0x3C, 0x4B, 0x5A, 0x2F, 0x1E, 0x5B, 0x4A, 0x8C, 0x9D, 0x0E, 0x1F, 0x2A, 0x3B, 0x4C, 0x5D,
];

/// CRC-32 (IEEE 802.3, the one GPT uses), table generated at compile time.
const fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = crc32_table();

fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        let idx = ((crc ^ b as u32) & 0xFF) as usize;
        crc = CRC32_TABLE[idx] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

fn die(msg: &str) -> ! {
    eprintln!("mkinstall: {msg}");
    exit(1);
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn write_u32_le(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: mkinstall <boot.img> <cpm.img> <install.img>");
        exit(2);
    }
    let (boot_path, cpm_path, out_path) = (&args[1], &args[2], &args[3]);

    let boot = fs::read(boot_path).unwrap_or_else(|e| die(&format!("read {boot_path}: {e}")));
    let cpm = fs::read(cpm_path).unwrap_or_else(|e| die(&format!("read {cpm_path}: {e}")));

    // --- Validate inputs ------------------------------------------------
    if boot.len() as u64 > INSTALL_CPM_LBA * SECTOR {
        die(&format!(
            "boot image is {} bytes, larger than the install offset {} bytes — \
             increase INSTALL_CPM_LBA",
            boot.len(),
            INSTALL_CPM_LBA * SECTOR
        ));
    }
    if boot.len() % SECTOR as usize != 0 {
        die("boot image size is not a whole number of sectors");
    }
    if boot.len() < 512 * 2 || boot[510] != 0x55 || boot[511] != 0xAA {
        die("boot image has no protective MBR (missing 0x55AA signature)");
    }
    if boot[446 + 4] != 0xEE {
        die("boot image protective MBR partition is not type 0xEE (GPT)");
    }
    let gpt_hdr = &boot[512..1024];
    if &gpt_hdr[0..8] != b"EFI PART" {
        die("boot image has no GPT header at LBA 1");
    }
    let hdr_size = read_u32_le(gpt_hdr, 12) as usize;
    let entries_lba = read_u64_le(gpt_hdr, 72);
    let num_entries = read_u32_le(gpt_hdr, 80);
    let entry_size = read_u32_le(gpt_hdr, 84);
    if hdr_size != 92 || num_entries != 128 || entry_size != 128 || entries_lba != 2 {
        die(&format!(
            "unexpected GPT layout in boot image (header {hdr_size}, \
             entries_lba {entries_lba}, num {num_entries}, size {entry_size})"
        ));
    }
    if cpm.len() as u64 != DISK_SIZE {
        die(&format!(
            "CP/M image is {} bytes, expected {} (DISK_SIZE)",
            cpm.len(),
            DISK_SIZE
        ));
    }
    if &cpm[0..8] != b"CPM64FS\0" {
        die("CP/M image has no CPM64FS magic at sector 0");
    }

    // --- Assemble the image ---------------------------------------------
    let cpm_last_lba = INSTALL_CPM_LBA + TOTAL_SECTORS - 1;
    let total_sectors = INSTALL_CPM_LBA + TOTAL_SECTORS + BACKUP_GPT_SECTORS;
    let last_usable = total_sectors - BACKUP_GPT_SECTORS - 1; // == cpm_last_lba
    assert_eq!(last_usable, cpm_last_lba);
    let mut out = vec![0u8; (total_sectors * SECTOR) as usize];
    out[..boot.len()].copy_from_slice(&boot);
    let cpm_off = (INSTALL_CPM_LBA * SECTOR) as usize;
    out[cpm_off..cpm_off + cpm.len()].copy_from_slice(&cpm);

    // --- Fix the protective MBR: partition size covers the whole disk ---
    write_u32_le(&mut out, 446 + 12, (total_sectors - 1) as u32);

    // --- Partition entries: keep entry 0 (ESP), add entry 1 (CP/M) -----
    let entries_off = (entries_lba * SECTOR) as usize;
    let entries_len = (num_entries * entry_size) as usize;
    let mut entries = out[entries_off..entries_off + entries_len].to_vec();
    // Entry 1: type Linux filesystem, unique GUID, LBA range, name.
    let e1 = 128..256;
    entries[e1.clone()].fill(0);
    entries[e1.start..e1.start + 16].copy_from_slice(&LINUX_FS_TYPE_GUID);
    entries[e1.start + 16..e1.start + 32].copy_from_slice(&CPM_PART_UNIQUE_GUID);
    write_u64_le(&mut entries, e1.start + 32, INSTALL_CPM_LBA);
    write_u64_le(&mut entries, e1.start + 40, cpm_last_lba);
    // Name "CPM64FS" in UTF-16LE (2 bytes per unit).
    for (i, unit) in "CPM64FS".encode_utf16().enumerate() {
        let off = e1.start + 56 + i * 2;
        entries[off..off + 2].copy_from_slice(&unit.to_le_bytes());
    }
    let entries_crc = crc32(&entries);
    // Write the entries to both the primary and backup locations.
    let backup_entries_lba = total_sectors - BACKUP_GPT_SECTORS;
    let backup_entries_off = (backup_entries_lba * SECTOR) as usize;
    out[entries_off..entries_off + entries_len].copy_from_slice(&entries);
    out[backup_entries_off..backup_entries_off + entries_len].copy_from_slice(&entries);

    // --- Primary GPT header (LBA 1): point at the new end of disk ------
    let hdr_off = SECTOR as usize;
    write_u64_le(&mut out, hdr_off + 32, total_sectors - 1); // alternate LBA
    write_u64_le(&mut out, hdr_off + 48, last_usable);
    write_u32_le(&mut out, hdr_off + 88, entries_crc);
    write_u32_le(&mut out, hdr_off + 16, 0); // CRC field zero while computing
    let hdr_crc = crc32(&out[hdr_off..hdr_off + hdr_size]);
    write_u32_le(&mut out, hdr_off + 16, hdr_crc);

    // --- Backup GPT header (last LBA): copy of primary, relabeled ------
    let backup_hdr_off = ((total_sectors - 1) * SECTOR) as usize;
    let hdr_copy = out[hdr_off..hdr_off + hdr_size].to_vec();
    out[backup_hdr_off..backup_hdr_off + hdr_size].copy_from_slice(&hdr_copy);
    write_u64_le(&mut out, backup_hdr_off + 24, total_sectors - 1); // my LBA
    write_u64_le(&mut out, backup_hdr_off + 32, 1); // alternate LBA
    write_u64_le(&mut out, backup_hdr_off + 72, backup_entries_lba);
    write_u32_le(&mut out, backup_hdr_off + 16, 0);
    let backup_hdr_crc = crc32(&out[backup_hdr_off..backup_hdr_off + hdr_size]);
    write_u32_le(&mut out, backup_hdr_off + 16, backup_hdr_crc);

    fs::write(out_path, &out).unwrap_or_else(|e| die(&format!("write {out_path}: {e}")));

    let esp_first = read_u64_le(&entries, 32);
    let esp_last = read_u64_le(&entries, 40);
    println!("install image: {out_path}");
    println!("  total: {total_sectors} sectors = {} MiB", total_sectors * SECTOR / (1024 * 1024));
    println!("  partition 1 (EFI system): LBA {esp_first}..{esp_last}");
    println!(
        "  partition 2 (CP/M filesystem): LBA {INSTALL_CPM_LBA}..{cpm_last_lba} \
         ({} MiB at byte offset {})",
        DISK_SIZE / (1024 * 1024),
        INSTALL_CPM_LBA * SECTOR
    );
    println!("  backup GPT: entries LBA {backup_entries_lba}, header LBA {}", total_sectors - 1);
}
