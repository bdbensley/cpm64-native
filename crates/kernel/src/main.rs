//! Native 64-bit CP/M kernel.
//!
//! Boot: the `bootloader` crate (UEFI) loads this kernel in long mode
//! with paging and a framebuffer set up. `kernel_main` then:
//! * sets up the frame allocator and heap,
//! * mounts the ATA disk (two-drive, bare, or install image) or falls
//!   back to the embedded-image RAM disk,
//! * creates the BDOS (global, behind a spin Mutex) and the dual
//!   console (framebuffer + serial out, keyboard + serial in),
//! * runs the CCP command loop.
//!
//! Programs are native 64-bit flat binaries. The kernel maps them at
//! 0x400100 (zero page at 0x400000), gives them a fresh stack, puts
//! the BDOS entry address in RBX, and jumps to them. BDOS function 0
//! (or a bare `ret`) returns to the kernel via `exit_stub`.

#![no_std]
#![no_main]

extern crate alloc;

mod console;
mod disk;
mod memory;
mod program;
mod system;

use alloc::boxed::Box;
use bdos::{Bdos, BdosAction, Console};
use bios::{FramebufferConsole, PixelFormat as BiosPixelFormat, Serial};
use bootloader_api::info::{MemoryRegionKind, PixelFormat as BootPixelFormat};
use bootloader_api::config::{BootloaderConfig, Mapping};
use bootloader_api::{entry_point, BootInfo};
use console::DualConsole;
use cpmfs::{CpmFs, Disk};
use memory::BootFrameAllocator;
use spin::Mutex;
use system::KernelSystem;
use x86_64::structures::paging::{OffsetPageTable, PageTable};
use x86_64::{registers::control::Cr3, VirtAddr};

/// Bootloader config: the default, plus a mapping of all physical
/// memory (needed for the frame allocator, the heap, and program
/// loading, which all work through the physical-memory offset).
const BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::new_default());
    config
};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

/// The global BDOS. Set up once in `kernel_main`; locked briefly by
/// the CCP's System methods and by the BDOS entry (program calls).
/// Never held across a program run (a program's BDOS calls would
/// deadlock otherwise).
pub static BDOS: Mutex<Option<Bdos<'static, dyn Disk + Send, dyn Console + Send>>> =
    Mutex::new(None);

/// Run a closure with the BDOS locked.
pub fn bdos_lock<F, R>(f: F) -> R
where
    F: FnOnce(&mut Bdos<'static, dyn Disk + Send, dyn Console + Send>) -> R,
{
    let mut guard = BDOS.lock();
    let bdos = guard.as_mut().expect("BDOS not initialized");
    f(bdos)
}

/// Address of the BDOS entry function (passed to programs in RBX).
pub fn bdos_entry_addr() -> u64 {
    bdos_entry as *const () as u64
}

/// The BDOS entry for native programs. Called with
/// (func, arg1, arg2) in (RDI, RSI, RDX); returns the packed result
/// (A in bits 0-7, HL in bits 8-23) in RAX.
/// Function 0 (warm boot) returns to the kernel via `exit_stub`.
pub extern "C" fn bdos_entry(func: u64, arg1: u64, _arg2: u64) -> u64 {
    let result = bdos_lock(|bdos| bdos.dispatch(func as u8, arg1));
    if result.action == BdosAction::WarmBoot {
        unsafe {
            core::arch::asm!("jmp {}", sym program::exit_stub, options(noreturn));
        }
    }
    ((result.hl as u64) << 8) | (result.a as u64)
}

/// Get the active level-4 page table (via the physical-memory offset).
unsafe fn active_level_4_table(physical_memory_offset: VirtAddr) -> &'static mut PageTable {
    let (level_4_table_frame, _) = Cr3::read();
    let phys = level_4_table_frame.start_address();
    let virt = physical_memory_offset + phys.as_u64();
    let page_table_ptr: *mut PageTable = virt.as_mut_ptr();
    unsafe { &mut *page_table_ptr }
}

/// Map a bootloader pixel format to the bios crate's.
fn map_pixel_format(f: BootPixelFormat) -> BiosPixelFormat {
    match f {
        BootPixelFormat::Rgb => BiosPixelFormat::Rgb,
        BootPixelFormat::Bgr => BiosPixelFormat::Bgr,
        BootPixelFormat::U8 => BiosPixelFormat::U8,
        _ => BiosPixelFormat::Unknown,
    }
}

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    // ---- Memory first: the heap must exist before ANY allocation.
    // (The framebuffer console allocates its text grid on the heap.)
    let phys_mem_offset = boot_info
        .physical_memory_offset
        .into_option()
        .expect("bootloader did not map physical memory");
    let mut frame_allocator = BootFrameAllocator::new(&boot_info.memory_regions);
    unsafe {
        // 16 MiB heap. The CP/M disk itself is 8 MiB on ATA (not
        // heap), but the RAM-disk fallback copies the whole embedded
        // 8 MiB image into a heap Vec, so the heap must be comfortably
        // larger than that, plus room for the framebuffer console grid
        // and CCP/BDOS allocations.
        memory::init_heap(&mut frame_allocator, phys_mem_offset, 16 * 1024 * 1024);
    }

    // ---- Framebuffer console (early, for boot messages) ----
    let mut fb_console = {
        let mut fb_opt = boot_info.framebuffer.as_mut();
        match fb_opt.as_mut() {
            Some(fb) => {
                let info = fb.info();
                let addr = fb.buffer_mut().as_mut_ptr() as usize;
                FramebufferConsole::new(
                    addr,
                    info.width,
                    info.height,
                    info.stride,
                    info.bytes_per_pixel,
                    map_pixel_format(info.pixel_format),
                )
            }
            None => {
                // No framebuffer: null console (serial only). The
                // bios console tolerates a null address.
                FramebufferConsole::new(0, 0, 0, 0, 0, BiosPixelFormat::Unknown)
            }
        }
    };
    let _ = &mut fb_console;
    let mut console = DualConsole::new(fb_console);
    console.write_str("CP/M 64 -- native 64-bit CP/M\r\nBooting...\r\n");

    // ---- Page-table mapper (for program loading) ----
    let mut mapper = unsafe {
        let l4 = active_level_4_table(VirtAddr::new(phys_mem_offset));
        OffsetPageTable::new(l4, VirtAddr::new(phys_mem_offset))
    };

    // ---- Disk: ATA first (two-drive, bare, or install image),
    //      embedded RAM disk fallback ----
    let (boxed_disk, disk_source) = disk::select_disk();
    console.write_str(disk_source.message());
    console.write_str("\r\n");
    let disk: &'static mut (dyn Disk + Send) = Box::leak(boxed_disk);
    let mut fs = CpmFs::new(disk);
    fs.mount().expect("failed to mount the disk");
    let _ = MemoryRegionKind::Usable; // (kept for clarity; regions used above)

    // ---- BDOS (global) ----
    let console_box: Box<dyn Console + Send> = Box::new(console);
    let console_static: &'static mut (dyn Console + Send) = Box::leak(console_box);
    let bdos = Bdos::new(fs, console_static, 0);
    *BDOS.lock() = Some(bdos);

    // ---- Banner (via the BDOS) ----
    static BANNER: &[u8] = b"\r\nCP/M 64  --  native 64-bit CP/M\r\n(C) 2026 Bensley Computers. Type DIR to list files, HELLO to run the demo.$";
    bdos_lock(|bdos| {
        bdos.print_string(BANNER.as_ptr() as u64);
        bdos.console_output(b'\r');
        bdos.console_output(b'\n');
    });

    // ---- CCP loop (never returns; BYE shuts QEMU down) ----
    let system = KernelSystem::new(&mut mapper, &mut frame_allocator, phys_mem_offset);
    let mut ccp = ccp::Ccp::new(system);
    ccp.run();
}

/// Panic handler: print to the serial port (direct UART access, no
/// locks — the BDOS/console may be locked when a panic happens) and halt.
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write;
    struct SerialWriter(Serial);
    impl Write for SerialWriter {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            self.0.write_str(s);
            Ok(())
        }
    }
    let mut w = SerialWriter(Serial::new());
    let _ = write!(w, "\r\nKERNEL PANIC: {}\r\n", info.message());
    if let Some(loc) = info.location() {
        let _ = write!(w, "at {}:{}:{}\r\n", loc.file(), loc.line(), loc.column());
    }
    loop {
        x86_64::instructions::hlt();
    }
}
