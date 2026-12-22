//! Host stack contexts for the experimental ARM64 guest pthread scheduler.
//!
//! The C++ wrapper contains the platform-specific `ucontext` code (and inert
//! stubs for targets without it). Keep this module tiny: the guest-thread
//! state machine lives in `arm64_session.rs`.

use std::ffi::c_void;

pub struct FiberContext {
    raw: *mut c_void,
}

impl FiberContext {
    pub fn new_host() -> Option<Self> {
        let raw = unsafe { PomeHLE_ctx_new_host() };
        if raw.is_null() {
            None
        } else {
            Some(Self { raw })
        }
    }

    pub fn new_fiber(
        stack_size: usize,
        entry: extern "C" fn(*mut c_void),
        arg: *mut c_void,
    ) -> Option<Self> {
        let raw = unsafe { PomeHLE_ctx_new_fiber(stack_size, entry, arg) };
        if raw.is_null() {
            None
        } else {
            Some(Self { raw })
        }
    }

    pub fn raw(&self) -> *mut c_void {
        self.raw
    }

    pub fn swap_raw(from: *mut c_void, to: *mut c_void) {
        if !from.is_null() && !to.is_null() {
            let _ = unsafe { PomeHLE_ctx_swap(from, to) };
        }
    }
}

impl Drop for FiberContext {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { PomeHLE_ctx_free(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

extern "C" {
    fn PomeHLE_ctx_new_host() -> *mut c_void;
    fn PomeHLE_ctx_new_fiber(
        stack_size: usize,
        entry: extern "C" fn(*mut c_void),
        arg: *mut c_void,
    ) -> *mut c_void;
    fn PomeHLE_ctx_free(context: *mut c_void);
    fn PomeHLE_ctx_swap(from: *mut c_void, to: *mut c_void) -> i32;
}
