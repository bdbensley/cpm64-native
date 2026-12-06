//! The CCP's `System` implementation: file and console operations
//! built on the BDOS, plus program loading and SAVE.
//!
//! The CCP works through this trait, and this implementation calls the
//! BDOS (via the global `BDOS` lock in main.rs). A 4 KiB scratch
//! buffer (owned by this struct) holds FCBs and the DMA area for the
//! CCP's own file operations; the BDOS's `mem_base` is 0 in the
//! kernel, so the scratch address is an absolute virtual address.

use crate::memory::BootFrameAllocator;
use crate::program;
use crate::{bdos_entry_addr, bdos_lock};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use bdos::{Fcb, PROGRAM_BASE};
use ccp::{ProgramError, System};
use x86_64::structures::paging::OffsetPageTable;

/// Scratch buffer size (FCBs + DMA + line buffer).
const SCRATCH_SIZE: usize = 4096;

/// The kernel's implementation of the CCP's System trait.
pub struct KernelSystem<'a> {
    pub mapper: &'a mut OffsetPageTable<'static>,
    pub frame_allocator: &'a mut BootFrameAllocator,
    pub phys_mem_offset: u64,
    scratch: Vec<u8>,
    /// True once a program has run: the program region is mapped
    /// (and left mapped for SAVE). Before that, PROGRAM_BASE is
    /// unmapped and SAVE must fail cleanly instead of faulting.
    program_loaded: bool,
}

impl<'a> KernelSystem<'a> {
    pub fn new(
        mapper: &'a mut OffsetPageTable<'static>,
        frame_allocator: &'a mut BootFrameAllocator,
        phys_mem_offset: u64,
    ) -> Self {
        Self {
            mapper,
            frame_allocator,
            phys_mem_offset,
            scratch: alloc::vec![0u8; SCRATCH_SIZE],
            program_loaded: false,
        }
    }

    /// Absolute address of the scratch buffer.
    fn scratch_addr(&self) -> u64 {
        self.scratch.as_ptr() as u64
    }

    /// FCB address (start of scratch).
    fn fcb_addr(&self) -> u64 {
        self.scratch_addr()
    }

    /// DMA address (scratch + 0x100, after the FCB area).
    fn dma_addr(&self) -> u64 {
        self.scratch_addr() + 0x100
    }

    /// Write an FCB for `name` on `drive` (None = current) into the
    /// scratch buffer. The FCB drive byte carries the drive through
    /// the BDOS, so the operation lands on that drive's filesystem.
    fn write_fcb_on(&mut self, drive: Option<u8>, name: &str) -> Result<(), ()> {
        let mut fcb = Fcb {
            drive: drive.map(|d| d + 1).unwrap_or(0),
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
        fcb.set_filename(name).map_err(|_| ())?;
        let bytes = fcb.to_bytes();
        self.scratch[..36].copy_from_slice(&bytes);
        Ok(())
    }

    /// Write an FCB pattern (with `?` wildcards) for `drive` into
    /// the scratch buffer.
    fn write_pattern_fcb_on(&mut self, drive: Option<u8>, pattern: &str) -> Result<(), ()> {
        let mut fcb = Fcb {
            drive: drive.map(|d| d + 1).unwrap_or(0),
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
        fcb.set_pattern(pattern).map_err(|_| ())?;
        let bytes = fcb.to_bytes();
        self.scratch[..36].copy_from_slice(&bytes);
        Ok(())
    }

    /// Search for files matching `pattern` (already `?`-expanded)
    /// on `drive`. Returns the filenames (deduplicated across extents).
    fn search(&mut self, drive: Option<u8>, pattern: &str) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        let dma = self.dma_addr();
        if self.write_pattern_fcb_on(drive, pattern).is_err() {
            return names;
        }
        let fcb_addr = self.fcb_addr();
        bdos_lock(|bdos| {
            bdos.set_dma(dma);
            let mut slot = bdos.search_first(fcb_addr);
            loop {
                if slot == 0xFF {
                    break;
                }
                // Read the 32-byte directory entry at DMA + slot*32.
                let entry_addr = dma + (slot as u64) * 32;
                let mut rec = [0u8; 32];
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        entry_addr as *const u8,
                        rec.as_mut_ptr(),
                        32,
                    );
                }
                let name = String::from_utf8_lossy(&rec[1..9]).trim_end().to_string();
                let ext = String::from_utf8_lossy(&rec[9..12]).trim_end().to_string();
                let full = if ext.is_empty() {
                    name
                } else {
                    alloc::format!("{}.{}", name, ext)
                };
                if !names.contains(&full) {
                    names.push(full);
                }
                slot = bdos.search_next();
            }
        });
        names.sort();
        names
    }

    /// Read a whole file by name on `drive`. None if it cannot be opened.
    fn read_whole_file_on(&mut self, drive: Option<u8>, name: &str) -> Option<Vec<u8>> {
        if self.write_fcb_on(drive, name).is_err() {
            return None;
        }
        let fcb_addr = self.fcb_addr();
        let dma = self.dma_addr();
        let mut data: Vec<u8> = Vec::new();
        let opened = bdos_lock(|bdos| {
            bdos.set_dma(dma);
            bdos.open_file(fcb_addr) == 0
        });
        if !opened {
            return None;
        }
        // Number of records (for the read loop bound).
        let records = bdos_lock(|bdos| {
            bdos.compute_file_size(fcb_addr);
            // Read the random-record field back from the FCB.
            let mut raw = [0u8; 36];
            unsafe {
                core::ptr::copy_nonoverlapping(
                    fcb_addr as *const u8,
                    raw.as_mut_ptr(),
                    36,
                );
            }
            let fcb = Fcb::from_bytes(&raw);
            fcb.random_record as usize
        });
        for _ in 0..records {
            let result = bdos_lock(|bdos| bdos.read_seq(fcb_addr));
            if result != 0 {
                break;
            }
            let mut rec = [0u8; 128];
            unsafe {
                core::ptr::copy_nonoverlapping(dma as *const u8, rec.as_mut_ptr(), 128);
            }
            data.extend_from_slice(&rec);
        }
        bdos_lock(|bdos| {
            bdos.close_file(fcb_addr);
        });
        // Strip trailing padding (zeros / Ctrl-Z) from the last record.
        while let Some(&last) = data.last() {
            if last == 0x00 || last == 0x1A {
                data.pop();
            } else {
                break;
            }
        }
        Some(data)
    }
}

impl<'a> System for KernelSystem<'a> {
    fn print_str(&mut self, s: &str) {
        bdos_lock(|bdos| {
            for b in s.bytes() {
                bdos.console_output(b);
            }
        });
    }

    fn print_char(&mut self, ch: u8) {
        bdos_lock(|bdos| {
            bdos.console_output(ch);
        });
    }

    fn read_line(&mut self, buf: &mut [u8]) -> usize {
        // BDOS function 10 buffer at the scratch address:
        // [0]=max, [1]=len, [2..]=chars.
        let addr = self.scratch_addr();
        self.scratch[0] = 127; // max length
        bdos_lock(|bdos| {
            bdos.read_console_buffer(addr);
        });
        let len = self.scratch[1] as usize;
        let n = len.min(buf.len());
        buf[..n].copy_from_slice(&self.scratch[2..2 + n]);
        n
    }

    fn dir(&mut self, drive: Option<u8>, pattern: Option<&str>) -> Vec<String> {
        match pattern {
            Some(p) => self.search(drive, p),
            None => self.search(drive, "????????.???"),
        }
    }

    fn delete(&mut self, drive: Option<u8>, pattern: &str) -> usize {
        let names = self.search(drive, pattern);
        let mut count = 0;
        for name in names {
            if self.write_fcb_on(drive, &name).is_err() {
                continue;
            }
            let fcb_addr = self.fcb_addr();
            let deleted = bdos_lock(|bdos| bdos.delete_file(fcb_addr) == 0);
            if deleted {
                count += 1;
            }
        }
        count
    }

    fn rename(&mut self, drive: Option<u8>, old: &str, new: &str) -> Result<(), ()> {
        if self.write_fcb_on(drive, old).is_err() {
            return Err(());
        }
        // New name goes in a second FCB-like block at fcb+16, with
        // the same drive byte (rename stays on one drive).
        let mut new_fcb = Fcb {
            drive: drive.map(|d| d + 1).unwrap_or(0),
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
        new_fcb.set_filename(new).map_err(|_| ())?;
        let new_bytes = new_fcb.to_bytes();
        self.scratch[16..32].copy_from_slice(&new_bytes[..16]);
        let fcb_addr = self.fcb_addr();
        let ok = bdos_lock(|bdos| bdos.rename_file(fcb_addr) == 0);
        if ok {
            Ok(())
        } else {
            Err(())
        }
    }

    fn read_file(&mut self, drive: Option<u8>, name: &str) -> Option<Vec<u8>> {
        self.read_whole_file_on(drive, name)
    }

    fn write_file(&mut self, drive: Option<u8>, name: &str, data: &[u8]) -> Result<(), ()> {
        if self.write_fcb_on(drive, name).is_err() {
            return Err(());
        }
        let fcb_addr = self.fcb_addr();
        let dma = self.dma_addr();
        // Delete any existing file with this name, then make it.
        bdos_lock(|bdos| {
            bdos.delete_file(fcb_addr);
        });
        let made = bdos_lock(|bdos| {
            bdos.set_dma(dma);
            bdos.make_file(fcb_addr) == 0
        });
        if !made {
            return Err(());
        }
        // Write 128-byte records (last one zero-padded).
        let mut offset = 0usize;
        while offset < data.len() {
            let mut rec = [0u8; 128];
            let n = (data.len() - offset).min(128);
            rec[..n].copy_from_slice(&data[offset..offset + n]);
            unsafe {
                core::ptr::copy_nonoverlapping(rec.as_ptr(), dma as *mut u8, 128);
            }
            let ok = bdos_lock(|bdos| bdos.write_seq(fcb_addr) == 0);
            if !ok {
                return Err(());
            }
            offset += n;
        }
        // Empty file: write nothing (make already created it).
        bdos_lock(|bdos| {
            bdos.close_file(fcb_addr);
        });
        Ok(())
    }

    fn current_disk(&self) -> u8 {
        bdos_lock(|bdos| bdos.get_current_disk())
    }

    fn set_disk(&mut self, disk: u8) -> bool {
        bdos_lock(|bdos| bdos.select_disk(disk) == 0)
    }

    fn drive_line(&mut self, drive: u8) -> Option<String> {
        bdos_lock(|bdos| {
            bdos.drive_info(drive).map(|info| {
                alloc::format!(
                    "{} ({}){}{}",
                    info.kind.label(),
                    info.label,
                    if info.logged_in { " [logged in]" } else { "" },
                    if info.read_only { " [read-only]" } else { "" }
                )
            })
        })
    }

    fn user(&self) -> u8 {
        bdos_lock(|bdos| bdos.get_set_user(0xFF))
    }

    fn set_user(&mut self, user: u8) {
        bdos_lock(|bdos| {
            bdos.get_set_user(user);
        });
    }

    fn run_program(
        &mut self,
        drive: Option<u8>,
        name: &str,
        args: &str,
    ) -> Result<(), ProgramError> {
        let image = match self.read_whole_file_on(drive, name) {
            Some(data) => data,
            None => return Err(ProgramError::NotFound),
        };
        if image.is_empty() {
            return Err(ProgramError::LoadFailed);
        }
        let result = program::run_program(
            self.mapper,
            self.frame_allocator,
            self.phys_mem_offset,
            &image,
            args,
            bdos_entry_addr(),
        );
        if result.is_ok() {
            // The program region stays mapped after exit (for SAVE).
            self.program_loaded = true;
        }
        result
    }

    fn save_memory(&mut self, pages: u8, drive: Option<u8>, name: &str) -> Result<(), ()> {
        if !self.program_loaded {
            // Nothing has run yet, so the program region is not
            // mapped; reading it would fault. Fail cleanly.
            return Err(());
        }
        // The program region is left mapped after a program exits, so
        // SAVE can read it. Copy pages*256 bytes from PROGRAM_BASE.
        let n = pages as usize * 256;
        let mut data = alloc::vec![0u8; n];
        unsafe {
            core::ptr::copy_nonoverlapping(PROGRAM_BASE as *const u8, data.as_mut_ptr(), n);
        }
        self.write_file(drive, name, &data)
    }

    fn exit(&mut self) {
        // Shut QEMU down via the isa-debug-exit device (port 0xF4).
        // QEMU exits with status (value << 1) | 1; writing 0 is the
        // clean-shutdown signal.
        use x86_64::instructions::port::Port;
        unsafe {
            Port::<u32>::new(0xF4).write(0);
        }
        loop {
            x86_64::instructions::hlt();
        }
    }
}
