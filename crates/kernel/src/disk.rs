//! Disk layer: an adapter that makes the bios ATA driver look like a
//! [`cpmfs::Disk`], the boot-time drive-table population, and the
//! RAM-disk fallbacks (seeded from the full embedded CP/M disk image).
//!
//! The kernel fills the BDOS drive table (A:-Z:) at boot. This build
//! populates two slots:
//!
//! * **A:** the primary disk — the first ATA candidate (below) that
//!   carries a CP/M filesystem, else the embedded RAM disk.
//! * **B:** a second ATA candidate (another drive, or a CP/M
//!   filesystem at the install offset on a disk A: did not come
//!   from), else a RAM disk: a copy of the embedded image when A: is
//!   ATA, or a freshly formatted blank RAM disk when A: already is
//!   the embedded image.
//!
//! Slots C:-Z: stay empty until more hardware drivers exist (the
//! BIOS ATA driver covers the primary IDE channel only; there is no
//! AHCI or USB mass-storage driver yet — either would mount into
//! this same table).
//!
//! ATA candidates, probed in order:
//! 1. ATA drive 1 (primary slave), sector 0 — the two-drive QEMU
//!    setup (`disk/boot.img` + `disk/cpm.img`).
//! 2. ATA drive 0 (primary master), sector 0 — a bare CP/M image
//!    attached as the only drive.
//! 3. ATA drive 0 at `INSTALL_CPM_LBA` — the single install image
//!    (`disk/install.img`): GPT + ESP, then the CP/M filesystem at a
//!    fixed offset. This is the real-hardware case: one USB stick or
//!    SATA drive carrying both the boot image and the CP/M disk.
//! 4. ATA drive 1 at `INSTALL_CPM_LBA` — same, on the slave.
//!
//! The embedded RAM disk is the CP/M image compiled into the kernel
//! (`include_bytes!`), so any UEFI machine can boot and run even
//! with no ATA disk at all (e.g. USB-only boot, where the kernel
//! has no USB driver and cannot read the stick at runtime).
//! Volatile: writes are lost on reboot.

use alloc::boxed::Box;
use alloc::vec::Vec;
use bdos::DriveKind;
use bios::AtaDisk;
use cpmfs::{CpmFs, Disk, DiskError, RamDisk, OffsetDisk, INSTALL_CPM_LBA, DISK_SIZE};

/// The CP/M disk image is 8 MiB = 16384 sectors.
pub const CPM_DISK_SECTORS: u64 = DISK_SIZE / 512;

/// Adapter: bios `AtaDisk` -> cpmfs `Disk`.
///
/// Note: this adapter deliberately does NOT clamp the LBA to the
/// CP/M disk size. It is also used underneath `OffsetDisk` for the
/// install image, where the filesystem lives at
/// `INSTALL_CPM_LBA` (262144) on a much larger disk — a clamp here
/// would reject those sectors. Out-of-range LBAs fail at the drive
/// itself (ATA error), and the filesystem only ever addresses sectors
/// inside its own layout, so nothing here can read past the disk.
pub struct AtaDiskAdapter {
    ata: AtaDisk,
}

impl AtaDiskAdapter {
    pub fn new(ata: AtaDisk) -> Self {
        Self { ata }
    }
}

impl Disk for AtaDiskAdapter {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
        self.ata
            .read_sector(lba as u32, buf)
            .map_err(|_| DiskError::Io)
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
        self.ata
            .write_sector(lba as u32, buf)
            .map_err(|_| DiskError::Io)
    }

    fn num_sectors(&self) -> u64 {
        CPM_DISK_SECTORS
    }
}

/// Where the mounted disk came from (for the boot message).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiskSource {
    /// ATA primary slave, CP/M filesystem at sector 0.
    AtaDrive1,
    /// ATA primary master, CP/M filesystem at sector 0.
    AtaDrive0,
    /// ATA primary master, CP/M filesystem at `INSTALL_CPM_LBA`
    /// (single install image).
    AtaDrive0Install,
    /// ATA primary slave, CP/M filesystem at `INSTALL_CPM_LBA`.
    AtaDrive1Install,
    /// Embedded image, used as a RAM disk (volatile).
    RamEmbedded,
    /// Freshly formatted blank RAM disk (volatile). Used for B:
    /// when A: already is the embedded image.
    RamBlank,
}

impl DiskSource {
    /// One-line boot message for this source (without trailing CRLF).
    pub fn message(&self) -> &'static str {
        match self {
            DiskSource::AtaDrive1 => "Disk: ATA CP/M filesystem found (drive A:)",
            DiskSource::AtaDrive0 => {
                "Disk: ATA CP/M filesystem found on ATA drive 0 (drive A:)"
            }
            DiskSource::AtaDrive0Install => {
                "Disk: ATA CP/M filesystem found on install image, ATA drive 0 (drive A:)"
            }
            DiskSource::AtaDrive1Install => {
                "Disk: ATA CP/M filesystem found on install image, ATA drive 1 (drive A:)"
            }
            DiskSource::RamEmbedded => {
                "Disk: no CP/M filesystem on ATA; using embedded RAM disk (changes lost on reboot)"
            }
            DiskSource::RamBlank => "Disk: blank RAM disk (changes lost on reboot)",
        }
    }

    /// Short label for the drive table / DRIVES listing.
    pub fn label(&self) -> &'static str {
        match self {
            DiskSource::AtaDrive1 => "ATA drive 1",
            DiskSource::AtaDrive0 => "ATA drive 0",
            DiskSource::AtaDrive0Install => "install image, ATA drive 0",
            DiskSource::AtaDrive1Install => "install image, ATA drive 1",
            DiskSource::RamEmbedded => "embedded RAM disk",
            DiskSource::RamBlank => "blank RAM disk",
        }
    }

    /// Drive-table kind for this source.
    pub fn kind(&self) -> DriveKind {
        match self {
            DiskSource::AtaDrive1 | DiskSource::AtaDrive0 => DriveKind::Ata,
            DiskSource::AtaDrive0Install | DiskSource::AtaDrive1Install => {
                DriveKind::Partition
            }
            DiskSource::RamEmbedded | DiskSource::RamBlank => DriveKind::Ram,
        }
    }
}

/// Try one ATA candidate: `drive` (0 = master, 1 = slave) with the
/// CP/M filesystem at `base_lba` on that drive. Returns the mounted
/// disk on success, `None` if the drive is absent or has no valid
/// CP/M filesystem at that offset.
fn try_ata(drive: u8, base_lba: u64) -> Option<Box<dyn Disk + Send>> {
    let mut ata = AtaDisk::new(drive);
    if !ata.present() {
        return None;
    }
    let mut boxed: Box<dyn Disk + Send> = if base_lba == 0 {
        Box::new(AtaDiskAdapter::new(ata))
    } else {
        Box::new(OffsetDisk::new(
            AtaDiskAdapter::new(ata),
            base_lba,
            CPM_DISK_SECTORS,
        ))
    };
    let ok = {
        let mut fs = CpmFs::new(&mut *boxed);
        fs.mount().is_ok()
    };
    if ok {
        Some(boxed)
    } else {
        None
    }
}

/// The full CP/M disk image, compiled into the kernel. Built by
/// `tools/mkdisk` (`disk/cpm.img`) before the kernel compiles — see
/// `build.sh`. The RAM-disk fallback mounts this image in memory.
pub const CPM_IMG: &[u8] = include_bytes!("../../../disk/cpm.img");

/// Seed files for the RAM disk fallback-of-last-resort (used only if
/// the embedded image somehow fails to mount — e.g. a stale build).
pub const HELLO_TXT: &[u8] = b"Hello from drive A!\r\nThis is a sample text file for TYPE.\r\n";
pub const README_TXT: &[u8] = b"CP/M 64 -- native 64-bit CP/M\r\n\r\nThis disk was created by mkdisk.\r\nCommands: DIR, TYPE, ERA, REN, SAVE, USER, DRIVES, B:, BYE\r\nPrograms: HELLO\r\n";

/// The HELLO program flat binary, embedded in the kernel so the
/// fallback RAM disk can carry it. Built by build.sh before the kernel.
pub const HELLO_BIN: &[u8] = include_bytes!("../../../disk/hello.bin");

/// Create a RAM disk from the embedded CP/M image. If the image does
/// not mount (stale or corrupt build), fall back to formatting a fresh
/// RAM disk and seeding the three files, as before.
pub fn make_ram_disk() -> RamDisk {
    let mut ram = RamDisk::from_bytes(CPM_IMG.to_vec());
    let ok = {
        let mut fs = CpmFs::new(&mut ram);
        fs.mount().is_ok()
    };
    if ok {
        return ram;
    }
    // Fallback: fresh format + seed files.
    let mut ram = RamDisk::new(DISK_SIZE as usize);
    {
        let mut fs = CpmFs::new(&mut ram);
        fs.format().expect("RAM disk format failed");
        fs.mount().expect("RAM disk mount failed");
        fs.write("HELLO.TXT", 0, HELLO_TXT)
            .expect("seed HELLO.TXT failed");
        fs.write("README.TXT", 0, README_TXT)
            .expect("seed README.TXT failed");
        fs.write("HELLO", 0, HELLO_BIN).expect("seed HELLO failed");
    }
    ram
}

/// Create a blank RAM disk: freshly formatted, with one seed file
/// explaining itself. Used for B: when A: is the embedded image.
pub fn make_blank_ram_disk() -> RamDisk {
    let mut ram = RamDisk::new(DISK_SIZE as usize);
    {
        let mut fs = CpmFs::new(&mut ram);
        fs.format().expect("blank RAM disk format failed");
        fs.mount().expect("blank RAM disk mount failed");
        fs.write(
            "BDRIVE.TXT",
            0,
            b"Drive B: is a RAM disk.\r\nFiles saved here are lost on reboot.\r\n",
        )
        .expect("seed BDRIVE.TXT failed");
    }
    ram
}

/// One drive to install in the BDOS drive table.
pub struct BootDrive {
    pub disk: Box<dyn Disk + Send>,
    pub source: DiskSource,
}

/// Probe the ATA candidates and build the boot drive list: index 0
/// is A:, index 1 is B:. Always returns two drives (see the module
/// docs for the A:/B: assignment rules).
pub fn select_drives() -> Vec<BootDrive> {
    // Probe every candidate; keep the successes in priority order.
    let candidates: [(u8, u64, DiskSource); 4] = [
        (1, 0, DiskSource::AtaDrive1),
        (0, 0, DiskSource::AtaDrive0),
        (0, INSTALL_CPM_LBA, DiskSource::AtaDrive0Install),
        (1, INSTALL_CPM_LBA, DiskSource::AtaDrive1Install),
    ];
    let mut found: Vec<(u8, u64, BootDrive)> = Vec::new();
    for (drive, base_lba, source) in candidates {
        if let Some(disk) = try_ata(drive, base_lba) {
            found.push((drive, base_lba, BootDrive { disk, source }));
        }
    }

    if found.is_empty() {
        // No ATA filesystem anywhere: A: = embedded image, B: = blank RAM.
        return alloc::vec![
            BootDrive {
                disk: Box::new(make_ram_disk()),
                source: DiskSource::RamEmbedded,
            },
            BootDrive {
                disk: Box::new(make_blank_ram_disk()),
                source: DiskSource::RamBlank,
            },
        ];
    }

    // A: is the first candidate that probed clean.
    let (a_drive, a_lba, a) = found.remove(0);
    // B: is the next distinct candidate (another drive, or the
    // install-offset filesystem on a disk A: did not come from);
    // otherwise the embedded image as a RAM disk.
    let b = match found
        .into_iter()
        .find(|(drive, base_lba, _)| (*drive, *base_lba) != (a_drive, a_lba))
    {
        Some((_, _, boot)) => boot,
        None => BootDrive {
            disk: Box::new(make_ram_disk()),
            source: DiskSource::RamEmbedded,
        },
    };
    alloc::vec![a, b]
}
