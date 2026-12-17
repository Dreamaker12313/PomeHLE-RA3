/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `dlfcn.h` (`dlopen()` and friends)

use crate::dyld::{export_c_func, FunctionExports};
use crate::mem::{ConstPtr, MutVoidPtr, Ptr};
use crate::Environment;

const RTLD_NEXT: MutVoidPtr = Ptr::from_bits(-1 as _);
const RTLD_DEFAULT: MutVoidPtr = Ptr::from_bits(-2 as _);
const RTLD_SELF: MutVoidPtr = Ptr::from_bits(-3 as _);
const RTLD_MAIN_ONLY: MutVoidPtr = Ptr::from_bits(-5 as _);

fn is_special_handle(handle: MutVoidPtr) -> bool {
    handle == RTLD_NEXT || handle == RTLD_DEFAULT || handle == RTLD_SELF || handle == RTLD_MAIN_ONLY
}

fn is_known_library(path: &str) -> bool {
    crate::dyld::DYLIB_LIST
        .iter()
        .any(|dylib| dylib.path == path || dylib.aliases.contains(&path))
}

fn dlopen(env: &mut Environment, path: ConstPtr<u8>, mode: i32) -> MutVoidPtr {
    if path.is_null() {
        return RTLD_DEFAULT;
    }
    // TODO: dlopen() support for real dynamic libraries.
    let path_str = env.mem.cstr_at_utf8(path).unwrap();
    if path_str == crate::frameworks::game_controller::DYLIB.path
        && !crate::frameworks::game_controller::available(env.options.effective_ios_version.version)
    {
        return Ptr::null();
    }
    if !is_known_library(path_str) {
        log!(
            "Warning: dlopen({:?}, {:#x}) for unknown library, returning NULL",
            path_str,
            mode
        );
        return Ptr::null();
    }
    // For convenience, use the path as the handle.
    // TODO: Find out whether the handle is truly opaque on iPhone OS, and if
    // not, where it points.
    path.cast_mut().cast()
}

fn dlsym(env: &mut Environment, handle: MutVoidPtr, symbol: ConstPtr<u8>) -> MutVoidPtr {
    if handle.is_null() {
        return Ptr::null();
    }
    assert!(
        is_special_handle(handle) || is_known_library(env.mem.cstr_at_utf8(handle.cast()).unwrap())
    );
    // For some reason, the symbols passed to dlsym() don't have the leading _.
    let symbol = format!("_{}", env.mem.cstr_at_utf8(symbol).unwrap());
    // TODO: Symbol lookup should be scoped to the specific library requested,
    // where appropriate!
    match env
        .dyld
        .create_proc_address(&mut env.mem, &mut env.cpu, &symbol)
    {
        Ok(addr) => Ptr::from_bits(addr.addr_with_thumb_bit()),
        Err(_) => {
            log!(
                "Warning: dlsym({:?}, {:?}) not found, returning NULL",
                handle,
                symbol
            );
            Ptr::null()
        }
    }
}

fn dlclose(env: &mut Environment, handle: MutVoidPtr) -> i32 {
    if handle.is_null() {
        return -1;
    }
    assert!(
        is_special_handle(handle) || is_known_library(env.mem.cstr_at_utf8(handle.cast()).unwrap())
    );
    0 // success
}

/// Реализация функции `dlerror` стандарта POSIX (man
/// 3 dlerror на Darwin).
///
/// Apple: "If no errors have occurred since initialization or since
/// `dlerror()` was last called, `dlerror()` returns NULL." Because our
/// `dlopen` / `dlsym` / `dlclose` never publish a per-thread error message
/// (they log internally and return NULL/-1 to the guest), the correct
/// POSIX-conforming reply is always `NULL`. Without this entry point the
/// dynamic linker installed a generic return-0 stub, which a few guests
/// (notably the iPhone OS port of `libstdc++`'s exception handling) treat
/// as "no error" but others (Bionic-style helpers) tried to call
/// `strlen()` on. Returning a real `NULL` pointer is unambiguous.
fn dlerror(_env: &mut Environment) -> ConstPtr<u8> {
    Ptr::null()
}

pub const FUNCTIONS: FunctionExports = &[
    export_c_func!(dlopen(_, _)),
    export_c_func!(dlsym(_, _)),
    export_c_func!(dlclose(_)),
    export_c_func!(dlerror()),
];
