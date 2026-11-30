//! Native program loading and running.
//!
//! A program is a flat binary linked at [`PROGRAM_ENTRY`] (0x400100).
//! The region 0x400000..0x400100 is the "zero page" (command tail at
//! 0x400080, the default DMA), like CP/M's page 0. The program gets a
//! fresh stack mapped at 0x500000..0x510000.
//!
//! The kernel jumps to the program with RBX = the BDOS entry address
//! and RSP = the top of the program stack (with the exit stub's
//! address pushed, so a bare `ret` returns to the kernel). BDOS
//! function 0 also returns to the kernel (see `bdos_entry` in main.rs).
//!
//! Context switch: `switch_to_program` is a naked function that saves
//! the kernel's callee-saved registers and RSP, switches to the
//! program stack, and jumps to the program entry. `exit_stub` (also
//! naked) restores them and returns to `run_program`'s caller. The
//! program's frames are leaked in v1 (the bump allocator has no free);
//! the *mappings* are removed after the program exits so the next
//! program can be loaded at the same addresses.

use crate::memory::BootFrameAllocator;
use bdos::{PROGRAM_BASE, PROGRAM_ENTRY};
use ccp::ProgramError;
use core::sync::atomic::AtomicU64;
use x86_64::structures::paging::FrameAllocator;
use x86_64::{
    structures::paging::{
        mapper::MapToError, Mapper, OffsetPageTable, Page, PageTableFlags, Size4KiB,
    },
    VirtAddr,
};

/// Program stack: 64 KiB at 0x500000..0x510000, RSP starts at the top.
pub const PROGRAM_STACK_BASE: u64 = 0x500000;
pub const PROGRAM_STACK_PAGES: usize = 16;
pub const PROGRAM_STACK_TOP: u64 = PROGRAM_STACK_BASE + (PROGRAM_STACK_PAGES as u64) * 4096;
/// Maximum program size: 64 KiB (16 pages) of code.
pub const PROGRAM_MAX_PAGES: usize = 16;

/// Saved kernel stack pointer (points at the callee-saved registers
/// pushed by `switch_to_program`). Restored by `exit_stub`.
pub static KERNEL_RSP: AtomicU64 = AtomicU64::new(0);

/// Map `pages` pages starting at `virt_base` to freshly allocated
/// frames, and copy `data` into them (via the physical-memory offset
/// mapping). `data` must fit in `pages` pages.
fn map_and_copy(
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut BootFrameAllocator,
    phys_mem_offset: u64,
    virt_base: u64,
    pages: usize,
    data: &[u8],
) -> Result<(), MapToError<Size4KiB>> {
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
    for i in 0..pages {
        let frame = frame_allocator
            .allocate_frame()
            .ok_or(MapToError::FrameAllocationFailed)?;
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(virt_base + (i as u64) * 4096));
        unsafe {
            mapper.map_to(page, frame, flags, frame_allocator)?.flush();
        }
        // Copy this page's worth of data into the frame.
        let offset = i * 4096;
        if offset < data.len() {
            let n = (data.len() - offset).min(4096);
            let src = &data[offset..offset + n];
            let dst_phys = frame.start_address().as_u64();
            let dst = (phys_mem_offset + dst_phys) as *mut u8;
            unsafe {
                core::ptr::copy_nonoverlapping(src.as_ptr(), dst, n);
                // Zero the rest of the page.
                if n < 4096 {
                    core::ptr::write_bytes(dst.add(n), 0, 4096 - n);
                }
            }
        } else {
            // Whole page is zero.
            let dst_phys = frame.start_address().as_u64();
            let dst = (phys_mem_offset + dst_phys) as *mut u8;
            unsafe {
                core::ptr::write_bytes(dst, 0, 4096);
            }
        }
    }
    Ok(())
}

/// Unmap `pages` pages starting at `virt_base` (so the next program
/// can reuse the addresses). The frames are leaked (v1).
fn unmap_range(mapper: &mut OffsetPageTable<'static>, virt_base: u64, pages: usize) {
    for i in 0..pages {
        let page =
            Page::<Size4KiB>::containing_address(VirtAddr::new(virt_base + (i as u64) * 4096));
        if let Ok((_frame, flush)) = mapper.unmap(page) {
            flush.flush();
        }
    }
}

/// Load `image` (a flat binary linked at PROGRAM_ENTRY) and run it
/// with `args` as the command tail. Returns when the program exits
/// (BDOS function 0 or a bare `ret`).
///
/// `bdos_entry` is the address of the kernel's BDOS entry function.
pub fn run_program(
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut BootFrameAllocator,
    phys_mem_offset: u64,
    image: &[u8],
    args: &str,
    bdos_entry: u64,
) -> Result<(), ProgramError> {
    if image.len() > PROGRAM_MAX_PAGES * 4096 - 4096 {
        return Err(ProgramError::LoadFailed);
    }
    // Unmap any previous program (so the addresses are free). The
    // program region is left mapped after a program exits so SAVE can
    // read it; the next run unmaps it here first.
    unmap_range(mapper, PROGRAM_BASE, PROGRAM_MAX_PAGES);
    unmap_range(mapper, PROGRAM_STACK_BASE, PROGRAM_STACK_PAGES);

    // The program occupies PROGRAM_BASE .. PROGRAM_BASE + 0x100 + len:
    // the zero page (0x100 bytes: tail at +0x80) then the image at
    // PROGRAM_ENTRY (0x400100). PROGRAM_ENTRY is *inside* the first
    // page, so the whole region is mapped as contiguous pages from
    // PROGRAM_BASE and the image is copied to its virtual address.
    let total_bytes = 0x100 + image.len();
    let total_pages = total_bytes.div_ceil(4096);
    let stack_pages = PROGRAM_STACK_PAGES;
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
    for i in 0..total_pages {
        let page_addr = PROGRAM_BASE + (i as u64) * 4096;
        let frame = frame_allocator
            .allocate_frame()
            .ok_or(ProgramError::LoadFailed)?;
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(page_addr));
        match unsafe { mapper.map_to(page, frame, flags, frame_allocator) } {
            Ok(flush) => {
                flush.flush();
            }
            Err(_) => {
                return Err(ProgramError::LoadFailed);
            }
        }
        // Zero the page (via the physical-memory mapping).
        let dst = (phys_mem_offset + frame.start_address().as_u64()) as *mut u8;
        unsafe {
            core::ptr::write_bytes(dst, 0, 4096);
        }
    }
    // Copy the image to its virtual address (PROGRAM_ENTRY).
    unsafe {
        core::ptr::copy_nonoverlapping(image.as_ptr(), PROGRAM_ENTRY as *mut u8, image.len());
    }
    // Program stack.
    map_and_copy(
        mapper,
        frame_allocator,
        phys_mem_offset,
        PROGRAM_STACK_BASE,
        stack_pages,
        &[],
    )
    .map_err(|_| ProgramError::LoadFailed)?;

    // Command tail at the default DMA (BASE + 0x80): [len, chars...].
    // The zero page is mapped, so write it via its virtual address.
    {
        let tail = args.as_bytes();
        let n = tail.len().min(127);
        let dma = (PROGRAM_BASE + 0x80) as *mut u8;
        unsafe {
            core::ptr::write(dma, n as u8);
            core::ptr::copy_nonoverlapping(tail.as_ptr(), dma.add(1), n);
            core::ptr::write(dma.add(1 + n), 0);
        }
    }

    // Jump to the program. This does not return until the program
    // exits (via exit_stub). The program region is left mapped so
    // SAVE can read it afterwards.
    unsafe {
        switch_to_program(PROGRAM_ENTRY, PROGRAM_STACK_TOP, bdos_entry);
    }

    Ok(())
}

/// Switch to a program. Naked: saves the kernel's callee-saved
/// registers and RSP, switches to the program stack (with the exit
/// stub's address pushed), sets RBX to the BDOS entry, and jumps to
/// the program entry. Control returns (via `exit_stub`) to the
/// instruction after the call to this function, so it is declared to
/// return `()` even though it never falls through to a `ret` itself.
#[unsafe(naked)]
pub unsafe extern "C" fn switch_to_program(entry: u64, stack_top: u64, bdos_entry: u64) {
    core::arch::naked_asm!(
        // Save the kernel's callee-saved registers.
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        // Save RSP (points at the saved registers).
        "lea rax, [rip + {kernel_rsp}]",
        "mov [rax], rsp",
        // Switch to the program stack; push the exit stub address so
        // a bare `ret` in the program returns to the kernel.
        "mov rsp, rsi",
        "lea rax, [rip + {exit_stub}]",
        "push rax",
        // RBX = BDOS entry. RDI = entry, RSI = stack, RDX = bdos_entry.
        "mov rbx, rdx",
        "jmp rdi",
        kernel_rsp = sym KERNEL_RSP,
        exit_stub = sym exit_stub,
    );
}

/// Return from a program to the kernel. Naked: restores the kernel
/// stack pointer (saved by `switch_to_program`), pops the saved
/// callee-saved registers, and returns to `run_program`'s caller.
#[unsafe(naked)]
pub unsafe extern "C" fn exit_stub() {
    core::arch::naked_asm!(
        "lea rax, [rip + {kernel_rsp}]",
        "mov rsp, [rax]",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "ret",
        kernel_rsp = sym KERNEL_RSP,
    );
}
