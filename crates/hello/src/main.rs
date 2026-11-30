#![no_std]
#![no_main]

use cpm64_sys::*;

/// Demo native 64-bit CP/M program. Prints via BDOS function 9 and
/// exits via BDOS function 0.
#[no_mangle]
pub extern "C" fn main() -> i32 {
    print_str("Hello from native CP/M!\r\n");
    0
}
