use core::{arch::asm, ops::Range, ptr};

use aarch32_cpu::register::Par;

use crate::{cpu::vmsa::PhysicalAccessRegister, logging};

const SECTION_SIZE: u32 = 1 << 20;
const SECTION_MASK: u32 = !0 << 20;

/// Reads data from the given address into a buffer.
///
/// Returns how many bytes were possible to read.
pub fn read_memory(start_addr: u32, data: &mut [u8]) -> usize {
    let end_addr = start_addr.saturating_add(data.len() as u32);
    let readable_bytes = test_access(start_addr..end_addr, false);
    logging::trace!("Num readable bytes = {readable_bytes}");

    let ptr = start_addr as *const u8;
    // SAFETY: We have ensured these sections are readable before accessing them.
    unsafe {
        ptr::copy(ptr, data.as_mut_ptr(), readable_bytes);
    }

    readable_bytes
}

/// Reads an aligned 32-bit word, or returns None if the address is misaligned or unreadable.
pub fn read_word(addr: u32) -> Option<u32> {
    let mut bytes = [0; 4];
    let readable = addr.is_multiple_of(4) && read_memory(addr, &mut bytes) == bytes.len();
    readable.then(|| u32::from_ne_bytes(bytes))
}

/// Reads an aligned 16-bit halfword, or returns None if the address is misaligned or unreadable.
pub fn read_halfword(addr: u32) -> Option<u16> {
    let mut bytes = [0; 2];
    let readable = addr.is_multiple_of(2) && read_memory(addr, &mut bytes) == bytes.len();
    readable.then(|| u16::from_ne_bytes(bytes))
}

/// Writes data from a buffer to a given address.
///
/// Returns whether any bytes were written.
pub fn write_memory(start_addr: u32, data: &[u8]) -> bool {
    let end_addr = start_addr.saturating_add(data.len() as u32);
    let writable_bytes = test_access(start_addr..end_addr, true);
    logging::trace!("Num writable bytes = {writable_bytes}");

    if writable_bytes < data.len() {
        return false;
    }

    let ptr = start_addr as *mut u8;
    // SAFETY: We have ensured these sections are writable before accessing them.
    unsafe {
        ptr::copy(data.as_ptr(), ptr, writable_bytes);
    }

    true
}

/// Given a range of addresses, returns how many bytes can be written to or read from without
/// faulting.
pub fn test_access(mut range: Range<u32>, write: bool) -> usize {
    logging::trace!(
        "Testing access for {:#010x}..{:#010x} (write={write})",
        range.start,
        range.end
    );

    let mut check_addr = range.start & SECTION_MASK;
    while check_addr < range.end {
        unsafe {
            asm!(
                "cmp {write}, #1",
                "ite eq",
                "mcreq p15, 0, {check_addr}, c7, c8, 1 @ ATS1CPW",
                "mcrne p15, 0, {check_addr}, c7, c8, 0 @ ATS1CPR",
                "isb",
                write = in(reg) write as u32,
                check_addr = in(reg) check_addr,
                options(nomem, nostack)
            );
        }

        let par = PhysicalAccessRegister::from(Par::read());

        if par.fault() {
            range.end = check_addr;
            break;
        }

        check_addr = check_addr.saturating_add(SECTION_SIZE);
    }

    range.end.saturating_sub(range.start) as usize
}
