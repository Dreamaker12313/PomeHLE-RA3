/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Rust bindings for the experimental AArch64 wrapper (`lib64.cpp`).
//!
//! The wrapper takes a bus vtable instead of a concrete memory type: the
//! 64-bit address space lives in the main crate, and this crate must not
//! depend on it.

// Allow the crate to have a non-snake-case name (PomeHLE).
#![allow(non_snake_case)]

use std::ffi::c_void;

/// Opaque wrapper type from C.
#[allow(non_camel_case_types)]
pub type PomeHLE_A64Wrapper = c_void;

/// Memory bus for the AArch64 JIT. Field order must match `struct A64Bus` in
/// `lib64.cpp`. Read callbacks set `*error = true` for unmapped memory; write
/// callbacks return `true` for unmapped memory.
#[repr(C)]
pub struct PomeHLE_A64Bus {
    pub ctx: *mut c_void,
    pub read8: Option<unsafe extern "C" fn(*mut c_void, u64, *mut bool) -> u8>,
    pub read16: Option<unsafe extern "C" fn(*mut c_void, u64, *mut bool) -> u16>,
    pub read32: Option<unsafe extern "C" fn(*mut c_void, u64, *mut bool) -> u32>,
    pub read64: Option<unsafe extern "C" fn(*mut c_void, u64, *mut bool) -> u64>,
    pub write8: Option<unsafe extern "C" fn(*mut c_void, u64, u8) -> bool>,
    pub write16: Option<unsafe extern "C" fn(*mut c_void, u64, u16) -> bool>,
    pub write32: Option<unsafe extern "C" fn(*mut c_void, u64, u32) -> bool>,
    pub write64: Option<unsafe extern "C" fn(*mut c_void, u64, u64) -> bool>,
}

extern "C" {
    pub fn PomeHLE_A64_new(processor_id: usize) -> *mut PomeHLE_A64Wrapper;
    pub fn PomeHLE_A64_new_with_page_table(
        processor_id: usize,
        page_table: *mut *mut u8,
    ) -> *mut PomeHLE_A64Wrapper;
    pub fn PomeHLE_A64_delete(cpu: *mut PomeHLE_A64Wrapper);
    pub fn PomeHLE_A64_set_tpidr(cpu: *mut PomeHLE_A64Wrapper, value: u64);
    pub fn PomeHLE_A64_get_tpidrro(cpu: *const PomeHLE_A64Wrapper) -> u64;

    pub fn PomeHLE_A64_get_registers(cpu: *const PomeHLE_A64Wrapper, out: *mut u64);
    pub fn PomeHLE_A64_set_registers(cpu: *mut PomeHLE_A64Wrapper, input: *const u64);
    pub fn PomeHLE_A64_get_register(cpu: *const PomeHLE_A64Wrapper, index: usize) -> u64;
    pub fn PomeHLE_A64_set_register(cpu: *mut PomeHLE_A64Wrapper, index: usize, value: u64);
    pub fn PomeHLE_A64_get_vector_register(
        cpu: *const PomeHLE_A64Wrapper,
        index: usize,
        out: *mut u64,
    );
    pub fn PomeHLE_A64_set_vector_register(
        cpu: *mut PomeHLE_A64Wrapper,
        index: usize,
        value: *const u64,
    );

    pub fn PomeHLE_A64_get_pc(cpu: *const PomeHLE_A64Wrapper) -> u64;
    pub fn PomeHLE_A64_set_pc(cpu: *mut PomeHLE_A64Wrapper, value: u64);
    pub fn PomeHLE_A64_get_sp(cpu: *const PomeHLE_A64Wrapper) -> u64;
    pub fn PomeHLE_A64_set_sp(cpu: *mut PomeHLE_A64Wrapper, value: u64);
    pub fn PomeHLE_A64_get_pstate(cpu: *const PomeHLE_A64Wrapper) -> u32;
    pub fn PomeHLE_A64_set_pstate(cpu: *mut PomeHLE_A64Wrapper, value: u32);
    pub fn PomeHLE_A64_get_fpcr(cpu: *const PomeHLE_A64Wrapper) -> u32;
    pub fn PomeHLE_A64_set_fpcr(cpu: *mut PomeHLE_A64Wrapper, value: u32);
    pub fn PomeHLE_A64_get_fpsr(cpu: *const PomeHLE_A64Wrapper) -> u32;
    pub fn PomeHLE_A64_set_fpsr(cpu: *mut PomeHLE_A64Wrapper, value: u32);

    pub fn PomeHLE_A64_invalidate_cache_range(cpu: *mut PomeHLE_A64Wrapper, start: u64, size: u64);

    pub fn PomeHLE_A64_run_or_step(
        cpu: *mut PomeHLE_A64Wrapper,
        bus: *const PomeHLE_A64Bus,
        ticks: *mut u64,
    ) -> i32;
}
