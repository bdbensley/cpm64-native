//! mkdisk: build an 8 MiB CPM64FS disk image seeded with sample files.
//!
//! Usage: `mkdisk <output.img> [hello.bin path]`
//!
//! Creates the image, formats it with CpmFs, writes the seed files
//! embedded from `seed/` (HELLO.TXT, README.TXT), and — if a path to a
//! flat binary is given as the second argument — writes it as file
//! "HELLO" (no extension). Prints a summary afterwards.

use cpmfs::{CpmFs, RamDisk, DISK_SIZE};
use std::env;
use std::fs;
use std::process::ExitCode;

const HELLO_TXT: &[u8] = include_bytes!("../seed/HELLO.TXT");
const README_TXT: &[u8] = include_bytes!("../seed/README.TXT");

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 || args.len() > 3 {
        return Err(format!(
            "usage: {} <output.img> [hello.bin path]",
            args.get(0).map(|s| s.as_str()).unwrap_or("mkdisk")
        ));
    }
    let output = &args[1];
    let hello_path = args.get(2);

    let mut disk = RamDisk::new(DISK_SIZE as usize);
    let mut fs = CpmFs::new(&mut disk);
    fs.format().map_err(|e| format!("format failed: {e:?}"))?;

    let mut written: Vec<(String, u64)> = Vec::new();

    fs.write("HELLO.TXT", 0, HELLO_TXT)
        .map_err(|e| format!("writing HELLO.TXT failed: {e:?}"))?;
    written.push(("HELLO.TXT".to_string(), HELLO_TXT.len() as u64));

    fs.write("README.TXT", 0, README_TXT)
        .map_err(|e| format!("writing README.TXT failed: {e:?}"))?;
    written.push(("README.TXT".to_string(), README_TXT.len() as u64));

    match hello_path {
        Some(path) => match fs::read(path) {
            Ok(bin) => {
                fs.write("HELLO", 0, &bin)
                    .map_err(|e| format!("writing HELLO failed: {e:?}"))?;
                written.push(("HELLO".to_string(), bin.len() as u64));
            }
            Err(e) => {
                eprintln!("warning: could not read hello binary '{path}': {e}; building image without HELLO");
            }
        },
        None => {
            eprintln!("warning: no hello binary given; building image without HELLO");
        }
    }

    let free_blocks = fs.free_blocks();
    let entries = fs
        .list_dir()
        .map_err(|e| format!("listing directory failed: {e:?}"))?;
    // Drop the fs borrow so we can move the disk bytes out.
    drop(fs);
    let image = disk.into_bytes();
    fs::write(output, &image)
        .map_err(|e| format!("writing image '{output}' failed: {e}"))?;

    println!("wrote {} ({} bytes, {} sectors)", output, image.len(), image.len() / 512);
    println!("files:");
    for (name, len) in &written {
        println!("  {name:<12} {len} bytes");
    }
    println!(
        "directory entries: {} ({} extent(s))",
        entries.len(),
        entries.len()
    );
    println!("free blocks: {free_blocks} ({} KiB free)", free_blocks * 2);
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mkdisk: {e}");
            ExitCode::FAILURE
        }
    }
}
