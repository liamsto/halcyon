//! Debug console I/O through the SBI Debug Console extension.

use crate::{
    mem,
    sbi::{self, Error},
};
use core::fmt::{self, Write};

const EXT_DBCN: usize = 0x4442_434E;
const FID_WRITE: usize = 0;
const FID_READ: usize = 1;

/// Writes bytes to the console, returning how many were written.
fn write(buf: &[u8]) -> Result<usize, Error> {
    let phys = mem::phys_buf(buf.as_ptr(), buf.len()).ok_or(Error::InvalidAddress)?;
    // SAFETY: `phys` is the start of `buf`, which is valid for reads.
    unsafe { sbi::call(EXT_DBCN, FID_WRITE, phys.len, phys.addr.get(), 0) }
}

/// Reads pending console input into `buf`, returning how many bytes were read.
///
/// Nonblocking, returns `Ok(0)` if no input is pending. Can return fewer bytes than are pending
/// even if `buf` has room for more.
pub fn read(buf: &mut [u8]) -> Result<usize, Error> {
    if buf.is_empty() {
        return Ok(0);
    }

    let phys = mem::phys_buf(buf.as_mut_ptr(), buf.len()).ok_or(Error::InvalidAddress)?;
    // SAFETY: `phys` is the start of `buf`, which is valid for writes.
    unsafe { sbi::call(EXT_DBCN, FID_READ, phys.len, phys.addr.get(), 0) }
}

struct Console;

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut buf = s.as_bytes();
        // The SBI may write fewer bytes than requested.
        while !buf.is_empty() {
            let written = write(buf).map_err(|_| fmt::Error)?;
            buf = buf.get(written..).ok_or(fmt::Error)?;
        }
        Ok(())
    }
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    // A failed console has nowhere to report errors, and panicking would recurse through the panic handler, so if this doesn't work, too bad for you!
    let _ = Console.write_fmt(args);
}

/// Prints to the debug console.
///
/// Console errors are ignored.
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => ($crate::console::_print(format_args!($($arg)*)));
}

/// Prints to the debug console, with a newline.
///
/// Console errors are ignored.
#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::print!("{}\n", format_args!($($arg)*)));
}
