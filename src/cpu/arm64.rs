/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
#![allow(dead_code)]
//! Experimental AArch64 CPU, backed by dynarmic's A64 frontend.
//!
//! This is a *parallel* path to [`crate::cpu::Cpu`]. It uses 64-bit guest
//! addresses and the Apple ARM64 calling convention (x0-x7 arguments, x0
//! return value, x8 indirect result, x16/x17 intra-procedure scratch, x29/x30
//! frame/link, 16-byte stack alignment). Nothing here is shared with the
//! 32-bit path except the execution-result enum, so 32-bit behaviour cannot
//! change by construction.

use crate::cpu::{CpuError, CpuState};
use crate::mem64::Mem64;
use std::ffi::c_void;
use PomeHLE_dynarmic_wrapper::a64::*;

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

/// Address and kind of the most recent guest bus access that failed. A halt
/// caused by a memory error is only actionable if the address is known, and
/// the bus callbacks are the only place that sees it.
static LAST_FAULT_ADDR: AtomicU64 = AtomicU64::new(0);
/// Total guest cycles/instructions executed by all guest CPU instances.
static EXECUTED_TICKS: AtomicU64 = AtomicU64::new(0);
static LAST_FAULT_KIND: AtomicU8 = AtomicU8::new(0);

const FAULT_NONE: u8 = 0;
const FAULT_READ8: u8 = 1;
const FAULT_READ16: u8 = 2;
const FAULT_READ32: u8 = 3;
const FAULT_READ64: u8 = 4;
const FAULT_WRITE8: u8 = 5;
const FAULT_WRITE16: u8 = 6;
const FAULT_WRITE32: u8 = 7;
const FAULT_WRITE64: u8 = 8;

fn record_fault(addr: u64, kind: u8) {
    LAST_FAULT_ADDR.store(addr, Ordering::Relaxed);
    LAST_FAULT_KIND.store(kind, Ordering::Relaxed);
}

/// Address and access kind of the last failed guest bus access, if any.
pub fn last_memory_fault() -> Option<(u64, &'static str)> {
    let kind = match LAST_FAULT_KIND.load(Ordering::Relaxed) {
        FAULT_NONE => return None,
        FAULT_READ8 => "read8",
        FAULT_READ16 => "read16",
        FAULT_READ32 => "read32",
        FAULT_READ64 => "read64",
        FAULT_WRITE8 => "write8",
        FAULT_WRITE16 => "write16",
        FAULT_WRITE32 => "write32",
        _ => "write64",
    };
    Some((LAST_FAULT_ADDR.load(Ordering::Relaxed), kind))
}

/// Total guest cycles/instructions executed so far (diagnostics only).
pub fn executed_ticks() -> u64 {
    EXECUTED_TICKS.load(Ordering::Relaxed)
}

/// Forget the last recorded fault, so a later halt cannot report a stale one.
pub fn clear_memory_fault() {
    LAST_FAULT_KIND.store(FAULT_NONE, Ordering::Relaxed);
}

/// Register numbers in the AArch64 integer register file.
pub const X0: usize = 0;
pub const X1: usize = 1;
pub const X8: usize = 8;
pub const X16: usize = 16;
pub const X17: usize = 17;
pub const X29: usize = 29;
pub const X30: usize = 30;
pub const SP_INDEX: usize = 31;
pub const LR: usize = X30;

/// The AArch64 stack pointer must stay 16-byte aligned at public interfaces.
pub const STACK_ALIGNMENT: u64 = 16;

pub struct Cpu64 {
    inner: *mut PomeHLE_A64Wrapper,
}

impl Cpu64 {
    pub fn new() -> Self {
        Self {
            inner: unsafe { PomeHLE_A64_new(0) },
        }
    }

    /// Create a CPU whose JIT uses the supplied flat guest page table for
    /// inline loads/stores. Falls back to callbacks for null entries,
    /// boundary-crossing accesses and pages outside the table.
    pub fn new_with_page_table(page_table: *mut *mut u8) -> Self {
        Self {
            inner: unsafe { PomeHLE_A64_new_with_page_table(0, page_table) },
        }
    }

    pub fn set_tpidr(&mut self, value: u64) {
        unsafe { PomeHLE_A64_set_tpidr(self.inner, value) }
    }

    pub fn tpidrro(&self) -> u64 {
        unsafe { PomeHLE_A64_get_tpidrro(self.inner) }
    }

    pub fn pc(&self) -> u64 {
        unsafe { PomeHLE_A64_get_pc(self.inner) }
    }

    pub fn set_pc(&mut self, pc: u64) {
        unsafe { PomeHLE_A64_set_pc(self.inner, pc) }
    }

    pub fn sp(&self) -> u64 {
        unsafe { PomeHLE_A64_get_sp(self.inner) }
    }

    pub fn set_sp(&mut self, sp: u64) {
        unsafe { PomeHLE_A64_set_sp(self.inner, sp) }
    }

    pub fn reg(&self, index: usize) -> u64 {
        assert!(index < 31, "x{index} is not a general-purpose register");
        unsafe { PomeHLE_A64_get_register(self.inner, index) }
    }

    pub fn set_reg(&mut self, index: usize, value: u64) {
        assert!(index < 31, "x{index} is not a general-purpose register");
        unsafe { PomeHLE_A64_set_register(self.inner, index, value) }
    }

    pub fn regs(&self) -> [u64; 31] {
        let mut regs = [0u64; 31];
        unsafe { PomeHLE_A64_get_registers(self.inner, regs.as_mut_ptr()) };
        regs
    }

    /// Read a 128-bit SIMD/FP register (`v0`..`v31`).
    pub fn vector_reg(&self, index: usize) -> [u64; 2] {
        assert!(index < 32);
        let mut out = [0u64; 2];
        unsafe { PomeHLE_A64_get_vector_register(self.inner, index, out.as_mut_ptr()) };
        out
    }

    pub fn set_vector_reg(&mut self, index: usize, value: [u64; 2]) {
        assert!(index < 32);
        unsafe { PomeHLE_A64_set_vector_register(self.inner, index, value.as_ptr()) };
    }

    pub fn set_regs(&mut self, regs: &[u64; 31]) {
        unsafe { PomeHLE_A64_set_registers(self.inner, regs.as_ptr()) };
    }

    pub fn pstate(&self) -> u32 {
        unsafe { PomeHLE_A64_get_pstate(self.inner) }
    }

    pub fn set_pstate(&mut self, pstate: u32) {
        unsafe { PomeHLE_A64_set_pstate(self.inner, pstate) }
    }

    pub fn fpcr(&self) -> u32 {
        unsafe { PomeHLE_A64_get_fpcr(self.inner) }
    }

    pub fn set_fpcr(&mut self, fpcr: u32) {
        unsafe { PomeHLE_A64_set_fpcr(self.inner, fpcr) }
    }

    pub fn fpsr(&self) -> u32 {
        unsafe { PomeHLE_A64_get_fpsr(self.inner) }
    }

    pub fn set_fpsr(&mut self, fpsr: u32) {
        unsafe { PomeHLE_A64_set_fpsr(self.inner, fpsr) }
    }

    pub fn invalidate_cache_range(&mut self, start: u64, size: u64) {
        unsafe { PomeHLE_A64_invalidate_cache_range(self.inner, start, size) }
    }

    /// Execute until the tick budget runs out, or until a halt condition.
    pub fn run(&mut self, mem: &mut Mem64, mut ticks: u64) -> CpuState {
        self.run_or_step(mem, Some(&mut ticks))
    }

    /// Execute a single instruction.
    pub fn step(&mut self, mem: &mut Mem64) -> CpuState {
        self.run_or_step(mem, None)
    }

    #[must_use]
    fn run_or_step(&mut self, mem: &mut Mem64, ticks: Option<&mut u64>) -> CpuState {
        let bus = PomeHLE_A64Bus {
            ctx: mem as *mut Mem64 as *mut c_void,
            read8: Some(bus_read8),
            read16: Some(bus_read16),
            read32: Some(bus_read32),
            read64: Some(bus_read64),
            write8: Some(bus_write8),
            write16: Some(bus_write16),
            write32: Some(bus_write32),
            write64: Some(bus_write64),
        };
        let initial_ticks = ticks.as_ref().map(|t| **t);
        let (ticks_ptr, ticks_raw) = match ticks {
            Some(t) => {
                let ptr = t as *mut u64;
                (ptr, Some(ptr))
            }
            None => (std::ptr::null_mut(), None),
        };
        let res = unsafe { PomeHLE_A64_run_or_step(self.inner, &bus, ticks_ptr) };
        if let (Some(initial), Some(ptr)) = (initial_ticks, ticks_raw) {
            let remaining = unsafe { *ptr };
            if initial > remaining {
                EXECUTED_TICKS.fetch_add(initial - remaining, Ordering::Relaxed);
            }
        }
        match res {
            -1 => CpuState::Normal,
            -2 => CpuState::Error(CpuError::MemoryError),
            -3 => CpuState::Error(CpuError::UndefinedInstruction),
            -4 => CpuState::Error(CpuError::Breakpoint),
            -5 => CpuState::Error(CpuError::InterpreterFallback),
            svc if svc >= 0 => CpuState::Svc(svc as u32),
            _ => panic!("Unexpected A64 CPU execution result: {res}"),
        }
    }
}

impl Drop for Cpu64 {
    fn drop(&mut self) {
        unsafe { PomeHLE_A64_delete(self.inner) }
    }
}

// Bus callbacks. Guest memory is little-endian and accesses may be unaligned,
// so multi-byte accesses are assembled byte-wise; a page boundary in the
// middle of an access therefore behaves exactly like two separate accesses.

unsafe fn mem<'a>(ctx: *mut c_void) -> &'a Mem64 {
    &*(ctx as *const Mem64)
}

unsafe fn mem_mut<'a>(ctx: *mut c_void) -> &'a mut Mem64 {
    &mut *(ctx as *mut Mem64)
}

unsafe extern "C" fn bus_read8(ctx: *mut c_void, addr: u64, error: *mut bool) -> u8 {
    match mem(ctx).read_u8(addr) {
        Some(value) => value,
        None => {
            record_fault(addr, FAULT_READ8);
            *error = true;
            0
        }
    }
}

unsafe extern "C" fn bus_read16(ctx: *mut c_void, addr: u64, error: *mut bool) -> u16 {
    match mem(ctx).read_u16(addr) {
        Some(value) => value,
        None => {
            record_fault(addr, FAULT_READ16);
            *error = true;
            0
        }
    }
}

unsafe extern "C" fn bus_read32(ctx: *mut c_void, addr: u64, error: *mut bool) -> u32 {
    match mem(ctx).read_u32(addr) {
        Some(value) => value,
        None => {
            record_fault(addr, FAULT_READ32);
            *error = true;
            0
        }
    }
}

unsafe extern "C" fn bus_read64(ctx: *mut c_void, addr: u64, error: *mut bool) -> u64 {
    match mem(ctx).read_u64(addr) {
        Some(value) => value,
        None => {
            record_fault(addr, FAULT_READ64);
            *error = true;
            0
        }
    }
}

unsafe extern "C" fn bus_write8(ctx: *mut c_void, addr: u64, value: u8) -> bool {
    if mem_mut(ctx).write_u8(addr, value).is_none() {
        record_fault(addr, FAULT_WRITE8);
        return true;
    }
    false
}

unsafe extern "C" fn bus_write16(ctx: *mut c_void, addr: u64, value: u16) -> bool {
    if mem_mut(ctx).write_u16(addr, value).is_none() {
        record_fault(addr, FAULT_WRITE16);
        return true;
    }
    false
}

unsafe extern "C" fn bus_write32(ctx: *mut c_void, addr: u64, value: u32) -> bool {
    if mem_mut(ctx).write_u32(addr, value).is_none() {
        record_fault(addr, FAULT_WRITE32);
        return true;
    }
    false
}

unsafe extern "C" fn bus_write64(ctx: *mut c_void, addr: u64, value: u64) -> bool {
    if mem_mut(ctx).write_u64(addr, value).is_none() {
        if std::env::var_os("POMEHLE_ARM64_BUS_TRACE").is_some() {
            eprintln!("[bus] write64 fail addr={addr:#x} value={value:#x}");
        }
        record_fault(addr, FAULT_WRITE64);
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mem64::PAGE_SIZE;
    use crate::objc64::read_u64;

    const CODE_BASE: u64 = 0x1_0000_1000; // above 4 GiB on purpose
    const SPIN: u32 = 0x1400_0000; // b .

    fn code(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn boot(mem: &mut Mem64, words: &[u32]) -> Cpu64 {
        mem.map(CODE_BASE, &code(words)).unwrap();
        // A stack above 4 GiB, aligned as the ABI requires.
        mem.map_zeroed_range(0x2_0000_0000, PAGE_SIZE as u64)
            .unwrap();
        let mut cpu = Cpu64::new();
        cpu.set_pc(CODE_BASE);
        cpu.set_sp(0x2_0000_0800);
        assert_eq!(cpu.sp() % STACK_ALIGNMENT, 0);
        cpu
    }

    #[test]
    fn memory_abort_reports_the_faulting_instruction_pc() {
        let mut mem = Mem64::new();
        // movz x1, #0x1000 ; movz x0, #0x42 ; str x0, [x1] ; b .
        let mut cpu = boot(&mut mem, &[0xd282_0001, 0xd280_0840, 0xf900_0020, SPIN]);
        assert!(matches!(
            cpu.run(&mut mem, 100),
            CpuState::Error(CpuError::MemoryError)
        ));
        assert_eq!(cpu.pc(), CODE_BASE + 8);
    }

    #[test]
    fn stp_preindexed_sp_writes_guest_stack_not_host_pointer() {
        let mut mem = Mem64::new();
        // stp x22, x21, [sp, #-0x30]! ; b .
        let mut cpu = boot(&mut mem, &[0xa9bd_57f6, SPIN]);
        cpu.set_reg(21, 0x1122_3344_5566_7788);
        cpu.set_reg(22, 0x99aa_bbcc_ddee_ff00);
        assert_eq!(cpu.run(&mut mem, 100), CpuState::Normal);
        assert_eq!(cpu.sp(), 0x2_0000_07d0);
        assert_eq!(
            read_u64(&mem, 0x2_0000_07d0).ok(),
            Some(0x99aa_bbcc_ddee_ff00)
        );
        assert_eq!(
            read_u64(&mem, 0x2_0000_07d8).ok(),
            Some(0x1122_3344_5566_7788)
        );
    }

    #[test]
    fn executes_above_four_gib_and_keeps_64_bit_registers() {
        // movz x0, #0x1234 ; add x0, x0, #1 ; movz x1, #0x5678 ; b .
        let mut mem = Mem64::new();
        let mut cpu = boot(&mut mem, &[0xd282_4680, 0x9100_0400, 0xd28a_cf01, SPIN]);
        cpu.set_reg(X30, CODE_BASE + 12);
        assert_eq!(cpu.run(&mut mem, 1_000), CpuState::Normal);
        assert_eq!(cpu.reg(X0), 0x1235);
        assert_eq!(cpu.reg(X1), 0x5678);
        // The PC really is above 4 GiB, not a truncated 32-bit value.
        assert!(cpu.pc() >= 0x1_0000_0000);
    }

    #[test]
    fn svc_halts_with_hle_index_and_preserves_arguments() {
        // movz x0, #41 ; svc #7 ; add x0, x0, #1 ; b .
        let mut mem = Mem64::new();
        let mut cpu = boot(&mut mem, &[0xd280_0520, 0xd400_00e1, 0x9100_0400, SPIN]);
        cpu.set_reg(X30, CODE_BASE + 12);

        match cpu.run(&mut mem, 1_000) {
            CpuState::Svc(7) => {}
            other => panic!("expected svc #7, got {other:?}"),
        }
        // Guest argument register, as an HLE handler would see it.
        assert_eq!(cpu.reg(X0), 41);
        assert_eq!(cpu.pc(), CODE_BASE + 8); // svc is the second instruction

        // Stand-in for the HLE handler: overwrite x0 with the return value.
        cpu.set_reg(X0, 100);
        assert_eq!(cpu.run(&mut mem, 1_000), CpuState::Normal);
        assert_eq!(cpu.reg(X0), 101);
    }

    #[test]
    fn unmapped_code_faults_instead_of_reading_low_memory() {
        let mut mem = Mem64::new();
        let mut cpu = Cpu64::new();
        cpu.set_pc(0x2_0000_0000);
        assert_eq!(cpu.step(&mut mem), CpuState::Error(CpuError::MemoryError));
    }

    #[test]
    fn stack_pointer_round_trips_beyond_four_gib() {
        let mut mem = Mem64::new();
        let mut cpu = boot(&mut mem, &[SPIN]);
        assert_eq!(cpu.sp(), 0x2_0000_0800);
        cpu.set_sp(0x3_0000_0000);
        assert_eq!(cpu.sp(), 0x3_0000_0000);
    }
}
