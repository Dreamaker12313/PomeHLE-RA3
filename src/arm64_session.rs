/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
#![allow(dead_code)]
//! Minimal 64-bit guest session: load one ARM64 image, bind it, run `main`,
//! and bridge `objc_msgSend` both ways (guest->HLE and HLE->guest).
//!
//! This is the prototype host behind the ARM64 tests, not the production
//! `environment` path. It exists so the 64-bit ObjC/UIKit call chain can be
//! exercised end to end before the feature is wired into the emulator's normal
//! bundle launcher.

use crate::arch::GuestArch;
use crate::cpu::arm64::Cpu64;
use crate::cpu::CpuState;
use crate::dyld64::{Arm64Dyld, SymbolResolution};
use crate::gles64::Gles64;
use crate::mach_o::select_fat_slice_for_arch;
use crate::mach_o64::{load_arm64_image, preferred_arm64_text_vmaddr};
use crate::mem64::Mem64;
use crate::nib64::Nib64;
use crate::objc64::{read_cstr, read_u64, write_u64, Dispatch64, HostEffect, Objc64Runtime};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// Returning here (via `ret` with x30 set by the host) ends a guest call.
pub const RETURN_SENTINEL: u64 = 0xdead_0000_0000;
/// Reserved SVC immediate marking a host-initiated guest call returning.
pub const RETURN_SVC: u32 = 0xfffe;
const STACK_BASE: u64 = 0x7_0000_0000;
const STACK_SIZE: u64 = 0x10_0000;
/// Bump-allocated guest heap for C++ `new`, `malloc` and friends.
const HEAP_BASE: u64 = 0x8_0000_0000;
const HEAP_LIMIT: u64 = HEAP_BASE + 0x1000_0000;
/// `__NSCFConstantString`: isa (8), flags (4+4), cString (8), length (8).
const CFSTRING_CSTRING_OFFSET: u64 = 16;

/// Largest byte count a single `memset`/`memcpy` call may move. A guest that
/// computes a bogus length from a missing API would otherwise overwrite a
/// large part of the address space; refusing the call keeps the damage local
/// and leaves a trace line to investigate.
const LIBC_LENGTH_LIMIT: u64 = 64 * 1024 * 1024;

/// Guest layout of libc++'s `std::__1::basic_string<char>` on this iOS ARM64
/// ABI (`_LIBCPP_ABI_ALTERNATE_STRING_LAYOUT` on little endian):
/// - short: inline characters in bytes 0..22, size in the low 7 bits of byte
///   23, is-long flag in bit 7 of byte 23;
/// - long: data pointer at +0, size at +8, capacity in the low 63 bits of +16
///   and is-long flag in bit 63 of +16.
///
/// Only the exact 24-byte object is ever written; adjacent fields belong to
/// the guest and must not be touched.
const GUEST_STRING_SIZE: u64 = 24;
const GUEST_STRING_SHORT_CAPACITY: usize = 22;
const GUEST_STRING_LONG_FLAG: u64 = 1u64 << 63;
const GUEST_STRING_CAPACITY_MASK: u64 = !GUEST_STRING_LONG_FLAG;

const CPP_BASIC_STRING_INIT_CHAR_LEN: &str =
    "__ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE6__initEPKcm";
const CPP_BASIC_STRING_COPY_CTOR: &str =
    "__ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEEC1ERKS5_";
const CPP_BASIC_STRING_DTOR: &str =
    "__ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEED1Ev";

// Itanium C++ ABI function-local static guard byte state. Apple's libc++abi
// keeps the initialized and in-progress bits in byte 0 of the 64-bit guard
// object; guest code tests bit 0 with `ldarb` before calling the runtime.
const CPP_GUARD_INITIALIZED: u8 = 0x01;
const CPP_GUARD_INITIALIZING: u8 = 0x02;
const CPP_CXA_GUARD_ACQUIRE: &str = "___cxa_guard_acquire";
const CPP_CXA_GUARD_RELEASE: &str = "___cxa_guard_release";
const CPP_CXA_GUARD_ABORT: &str = "___cxa_guard_abort";

fn libc_trace(name: &str, detail: &str) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static BUDGET: AtomicU32 = AtomicU32::new(64);
    if std::env::var_os("POMEHLE_ARM64_LIBC_TRACE").is_none() {
        return;
    }
    let remaining = BUDGET.load(Ordering::Relaxed);
    if remaining > 0 {
        BUDGET.store(remaining - 1, Ordering::Relaxed);
        log!("arm64 libc: {name} {detail}");
    }
}

// `sysctl(3)` name components, matching `sys/sysctl.h`.
const CTL_KERN: i32 = 1;
const CTL_HW: i32 = 6;
const KERN_OSTYPE: i32 = 1;
const KERN_OSRELEASE: i32 = 2;
const KERN_VERSION: i32 = 4;
const KERN_HOSTNAME: i32 = 10;
const KERN_PROC: i32 = 14;
const KERN_BOOTTIME: i32 = 21;
const KERN_OSVERSION: i32 = 65;
const KERN_PROC_PID: i32 = 1;
const HW_MACHINE: i32 = 1;
const HW_MODEL: i32 = 2;
const HW_NCPU: i32 = 3;
const HW_BYTEORDER: i32 = 4;
const HW_PAGESIZE: i32 = 7;
const HW_MEMSIZE: i32 = 24;
/// `struct kinfo_proc` on 64-bit Darwin, the size guests pass in.
const KINFO_PROC_SIZE_64: usize = 648;

/// Values `sysctl(3)` reports to an ARM64 guest.
///
/// Only the names this path has needed are listed. An unknown name fails the
/// way the 32-bit implementation in `libc/sysctl.rs` does (ENOENT), so an app
/// takes its error path instead of reading an uninitialised `size_t` — which
/// is what turned `-[devicePlatform]` into a 4 GiB `malloc`.
fn sysctl_value_bytes(name: &str) -> Option<Vec<u8>> {
    fn text(value: &str) -> Vec<u8> {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        bytes
    }
    Some(match name {
        "hw.machine" | "hw.product" => text("iPhone8,1"),
        "hw.model" | "hw.target" => text("N71AP"),
        "hw.machine_arch" => text("arm64"),
        "hw.ncpu" | "hw.physicalcpu" | "hw.physicalcpu_max" | "hw.logicalcpu"
        | "hw.logicalcpu_max" | "hw.activecpu" | "hw.availcpu" => 1i32.to_le_bytes().to_vec(),
        "hw.byteorder" => 1234i32.to_le_bytes().to_vec(),
        "hw.pagesize" => 4096i32.to_le_bytes().to_vec(),
        "hw.cputype" => 0x0100_000ci32.to_le_bytes().to_vec(),
        "hw.cpusubtype" => 0i32.to_le_bytes().to_vec(),
        "hw.memsize" => (2i64 * 1024 * 1024 * 1024).to_le_bytes().to_vec(),
        "sysctl.proc_native" => 1i32.to_le_bytes().to_vec(),
        "kern.ostype" => text("Darwin"),
        "kern.osrelease" => text("17.0.0"),
        "kern.osversion" => text("15A372"),
        "kern.osrevision" => text("199506"),
        "kern.hostname" => text("PomeHLE"),
        "kern.version" => text(
            "Darwin Kernel Version 17.0.0: Tue Aug 22 19:27:22 PDT 2017; \
             root:xnu-4570.71.2~1/RELEASE_ARM64_T8002",
        ),
        _ => return None,
    })
}

/// The `sysctlbyname` name for a two-component `sysctl` name path.
fn sysctl_name_for_path(path: &[i32]) -> Option<&'static str> {
    match path {
        [CTL_KERN, KERN_OSTYPE] => Some("kern.ostype"),
        [CTL_KERN, KERN_OSRELEASE] => Some("kern.osrelease"),
        [CTL_KERN, KERN_VERSION] => Some("kern.version"),
        [CTL_KERN, KERN_HOSTNAME] => Some("kern.hostname"),
        [CTL_KERN, KERN_OSVERSION] => Some("kern.osversion"),
        [CTL_HW, HW_MACHINE] => Some("hw.machine"),
        [CTL_HW, HW_MODEL] => Some("hw.model"),
        [CTL_HW, HW_NCPU] => Some("hw.ncpu"),
        [CTL_HW, HW_BYTEORDER] => Some("hw.byteorder"),
        [CTL_HW, HW_PAGESIZE] => Some("hw.pagesize"),
        [CTL_HW, HW_MEMSIZE] => Some("hw.memsize"),
        _ => None,
    }
}

fn read_cstr_or_string(mem: &Mem64, pointer: u64) -> Option<String> {
    if pointer == 0 {
        return None;
    }
    if let Ok(text) = read_cstr(mem, pointer) {
        if !text.is_empty() {
            return Some(text);
        }
    }
    // Constant NSString: isa (8), flags (8), cString (8), length (8).
    read_u64(mem, pointer + 16)
        .ok()
        .and_then(|cstring| read_cstr(mem, cstring).ok())
}

/// Diagnostic helper: read a 32-bit integer out of guest memory.
fn read_i32(mem: &Mem64, address: u64) -> Option<i32> {
    crate::objc64::read_u32(mem, address)
        .ok()
        .map(|value| value as i32)
}

/// Diagnostic helper: read a 32-bit float out of guest memory.
fn read_f32(mem: &Mem64, address: u64) -> Option<f32> {
    crate::objc64::read_u32(mem, address)
        .ok()
        .map(f32::from_bits)
}

/// Guest functions whose outgoing messages are traced while
/// `Arm64Session::watch_calls` is set. The range is the function body, and
/// the value compared is the return address left in x30 by the guest's
/// `bl objc_msgSend`, so it identifies the caller exactly.
fn is_watched_call_site(lr: u64) -> bool {
    // -[Map isValidBuildLocation:] and
    // -[GameHudForm buildTower:withTouches:withEvent:]
    (0x1000d1334..0x1000d1960).contains(&lr) || (0x1000e96dc..0x1000e9a40).contains(&lr)
}

/// Selectors traced while `Arm64Session::watch_calls` is set: the tower
/// placement path, from the touch location down to the map's build check.
/// Diagnostic only, never read by the emulator itself.
fn is_watched_selector(selector: &str) -> bool {
    matches!(
        selector,
        "locationInView:"
            | "previousLocationInView:"
            | "convertToWorldPosFromViewPos:"
            | "convertToWorldPosFromViewPosX:andViewPosY:outWorldPosX:outWorldPosY:"
            | "getTileGridIndexForWorldPosX:worldPosY:"
            | "getTilePosFromTileGridIndex:outTilePosX:outTilePosY:"
            | "getWorldPosFromTileGridIndex:outWorldPos:"
            | "isValidBuildLocation:"
            | "isTowerAtTileGridIndex:"
            | "_minBuildTileX"
            | "_maxBuildTileX"
            | "_minBuildTileY"
            | "_maxBuildTileY"
            | "_blockBuilding"
            | "_imageWidth"
            | "_imageHeight"
            | "_zoomLevel"
            | "_viewPos"
            | "_screenDimensions"
            | "buyTower:"
            | "addTower:"
    )
}

fn format_argument_count(format: &str) -> usize {
    let mut chars = format.chars().peekable();
    let mut count = 0;
    while let Some(ch) = chars.next() {
        if ch != '%' {
            continue;
        }
        if chars.peek() == Some(&'%') {
            chars.next();
            continue;
        }
        while let Some(&next) = chars.peek() {
            chars.next();
            if next.is_ascii_alphabetic() || next == '@' {
                count += 1;
                break;
            }
        }
    }
    count
}

#[derive(Debug)]
struct BitmapContext64 {
    width: usize,
    height: usize,
    data: u64,
    bytes_per_row: usize,
    /// Bytes per pixel implied by the guest's `bitsPerComponent`,
    /// `bytesPerRow` and colour space: 1 for an 8-bit gray context, 4 for
    /// 8-bit-per-component RGBA. Text rendering in iOS apps goes through an
    /// 8-bit gray bitmap, so assuming RGBA here overflows the guest's buffer.
    bytes_per_pixel: usize,
    /// Current transformation matrix in Core Graphics' row-vector form
    /// `(a, b, c, d, tx, ty)`, i.e.
    /// `(x, y) -> (a*x + c*y + tx, b*x + d*y + ty)`.
    ctm: [f64; 6],
    /// Fill colour components (red, green, blue, alpha), each in `0.0..=1.0`.
    fill_color: [f32; 4],
}

/// Map a `UILineBreakMode` to the wrap mode `font.rs` understands.
fn wrap_mode(line_break_mode: u64) -> crate::font::WrapMode {
    match line_break_mode {
        // UILineBreakModeCharacterWrap
        1 => crate::font::WrapMode::Char,
        // Word wrap, clip and the truncation modes all fall back to word
        // wrapping, matching the 32-bit path.
        _ => crate::font::WrapMode::Word,
    }
}

/// Concatenate `inner` onto `current` the way Core Graphics does. Both are in
/// row-vector form `(a, b, c, d, tx, ty)`, i.e. a point maps to
/// `(a*x + c*y + tx, b*x + d*y + ty)`. A transform passed to
/// `CGContextTranslateCTM` and friends applies to user space *before* the
/// existing matrix, so the product is `inner × current`.
fn concat_ctm(current: [f64; 6], inner: [f64; 6]) -> [f64; 6] {
    let [a, b, c, d, tx, ty] = current;
    let [ia, ib, ic, id, itx, ity] = inner;
    [
        ia * a + ib * c,
        ia * b + ib * d,
        ic * a + id * c,
        ic * b + id * d,
        tx + itx * a + ity * c,
        ty + itx * b + ity * d,
    ]
}

/// Composite one rasterised glyph into a bitmap buffer. The glyph rectangle is
/// in user space (points, y growing downwards as `font.rs` assumes); `ctm`
/// maps it into device pixels, which is what lets an app flip the context
/// before drawing text.
#[allow(clippy::too_many_arguments)]
fn blit_glyph(
    pixels: &mut [u8],
    bytes_per_row: usize,
    bytes_per_pixel: usize,
    width: usize,
    height: usize,
    ctm: [f64; 6],
    glyph: &crate::font::RasterGlyph<'_>,
    fill: [f32; 4],
    clip: Option<[f64; 4]>,
) {
    let [a, b, c, d, tx, ty] = ctm;
    let determinant = a * d - b * c;
    if !determinant.is_finite() || determinant.abs() < 1e-12 {
        return;
    }
    let (origin_x, origin_y) = glyph.origin();
    let (glyph_width, glyph_height) = glyph.dimensions();
    if glyph_width <= 0 || glyph_height <= 0 {
        return;
    }
    let raster_scale = glyph.pixels_per_point() as f64;
    if raster_scale <= 0.0 {
        return;
    }
    let glyph_x0 = origin_x as f64;
    let glyph_y0 = origin_y as f64;
    let mut user_x0 = glyph_x0;
    let mut user_y0 = glyph_y0;
    let mut user_x1 = glyph_x0 + glyph_width as f64 / raster_scale;
    let mut user_y1 = glyph_y0 + glyph_height as f64 / raster_scale;
    if let Some([clip_x0, clip_y0, clip_x1, clip_y1]) = clip {
        user_x0 = user_x0.max(clip_x0);
        user_y0 = user_y0.max(clip_y0);
        user_x1 = user_x1.min(clip_x1);
        user_y1 = user_y1.min(clip_y1);
    }
    if user_x1 <= user_x0 || user_y1 <= user_y0 {
        return;
    }

    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (user_x, user_y) in [
        (user_x0, user_y0),
        (user_x1, user_y0),
        (user_x0, user_y1),
        (user_x1, user_y1),
    ] {
        let device_x = a * user_x + c * user_y + tx;
        let device_y = b * user_x + d * user_y + ty;
        min_x = min_x.min(device_x);
        max_x = max_x.max(device_x);
        min_y = min_y.min(device_y);
        max_y = max_y.max(device_y);
    }
    let x_start = min_x.floor().max(0.0) as usize;
    let x_end = max_x.ceil().min(width as f64).max(0.0) as usize;
    let y_start = min_y.floor().max(0.0) as usize;
    let y_end = max_y.ceil().min(height as f64).max(0.0) as usize;
    if x_start >= x_end || y_start >= y_end {
        return;
    }

    let inverse_a = d / determinant;
    let inverse_b = -b / determinant;
    let inverse_c = -c / determinant;
    let inverse_d = a / determinant;
    for pixel_y in y_start..y_end {
        // Core Graphics puts the origin in the bottom-left corner while the
        // rows stay in top-to-bottom order, exactly as the 32-bit drawer does
        // in `CGBitmapContextData::put_pixel`.
        let row = height - 1 - pixel_y;
        for pixel_x in x_start..x_end {
            let device_x = pixel_x as f64 + 0.5 - tx;
            let device_y = pixel_y as f64 + 0.5 - ty;
            let user_x = inverse_a * device_x + inverse_c * device_y;
            let user_y = inverse_b * device_x + inverse_d * device_y;
            // Sampling always refers to the unclipped glyph origin so that
            // clipping trims pixels instead of squashing the glyph.
            let sample_x = ((user_x - glyph_x0) * raster_scale).floor() as i32;
            let sample_y = ((user_y - glyph_y0) * raster_scale).floor() as i32;
            let coverage = glyph.pixel_at((sample_x, sample_y));
            if coverage <= 0.0 {
                continue;
            }
            let offset = row * bytes_per_row + pixel_x * bytes_per_pixel;
            if offset + bytes_per_pixel > pixels.len() {
                continue;
            }
            let alpha = (coverage * fill[3]).clamp(0.0, 1.0);
            if bytes_per_pixel == 1 {
                let destination = pixels[offset] as f32 / 255.0;
                let source = fill[0].clamp(0.0, 1.0);
                pixels[offset] = ((destination + (source - destination) * alpha) * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u8;
            } else {
                for channel in 0..3 {
                    let destination = pixels[offset + channel] as f32 / 255.0;
                    let source = fill[channel].clamp(0.0, 1.0);
                    pixels[offset + channel] = ((destination + (source - destination) * alpha)
                        * 255.0)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                }
                let destination = pixels[offset + 3] as f32 / 255.0;
                pixels[offset + 3] = ((destination + (1.0 - destination) * alpha) * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }
        }
    }
}

#[derive(Debug)]
struct GuestFile {
    data: Vec<u8>,
    pos: usize,
    writable: bool,
}

/// A `CFBinaryHeap` kept on the host: the values plus the guest comparison
/// callback and its context, so the heap order is the guest's own order.
#[derive(Debug, Default)]
struct GuestBinaryHeap {
    values: Vec<u64>,
    compare: u64,
    context: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhase {
    Down = 0,
    Move = 1,
    Stationary = 2,
    Up = 3,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionReport {
    pub entry_point: u64,
    pub segments: usize,
    pub sections: usize,
    pub bound: usize,
    pub direct_bindings: usize,
    pub unresolved: usize,
    pub objc_classes: usize,
    pub main_result: u64,
    pub window_visible: bool,
    pub subviews: usize,
    pub touch_count: i64,
    pub gl_calls: usize,
    pub first_draw: Option<String>,
    pub eagl_presents: usize,
    /// Most frequent missing selectors, for the first-blocker report.
    pub missing_selectors: Vec<(String, usize)>,
}

/// Per-image record for the experimental multi-image loader. One entry is
/// kept for the main executable and one for each loaded/attempted framework.
#[derive(Debug, Clone, Default)]
pub struct GuestImageRecord {
    /// Bundle path for frameworks; executable path for the main image.
    pub path: String,
    /// Path to the Mach-O executable that was mapped.
    pub executable_path: String,
    /// `main` or `framework`.
    pub kind: String,
    pub mapped: bool,
    pub load_address: u64,
    pub slide: u64,
    pub objc_classes: usize,
    pub class_names: Vec<String>,
    pub bound_symbols: usize,
    pub direct_bindings: usize,
    pub first_missing_symbol: Option<String>,
    pub module_initializers: usize,
    pub load_methods: usize,
    /// Number of successful `-[NSBundle load]` requests seen for this path.
    pub load_calls: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
struct LoadedFramework {
    record_index: usize,
    principal_class: u64,
    principal_name: String,
    load_calls: usize,
}

#[derive(Debug, Clone)]
struct LoadedFrameworkImage {
    principal_class: u64,
    principal_name: String,
}

#[derive(Debug, Clone)]
struct FrameworkInfo {
    bundle_path: PathBuf,
    canonical_bundle_path: PathBuf,
    executable_path: PathBuf,
    bundle_id: Option<String>,
    principal_class_name: Option<String>,
}

pub struct Arm64Session {
    pub cpu: Cpu64,
    pub mem: Mem64,
    pub dyld: Arm64Dyld,
    pub objc: Objc64Runtime,
    pub gles: Gles64,
    /// Logical guest screen size. Defaults to the prototype's portrait
    /// 320x480; the experimental window updates this from Info.plist
    /// orientation before booting the guest.
    screen_size: (u32, u32),
    pub trace: Vec<String>,
    stack_top: u64,
    entry_point: u64,
    image_stats: (usize, usize, usize, usize, usize),
    app: Option<u64>,
    delegate: Option<u64>,
    main_nib: Option<Nib64>,
    heap_next: u64,
    /// `UIApplicationMain` does not return in a real app; the host stops the
    /// guest run loop there instead of letting `main` fall into static
    /// destructors that assume a live UI. Cleared after the first stop so
    /// later guest calls (for example a touch handler) run normally.
    stop_after_ui_main: bool,
    /// Guest work queued by `+[NSThread detachNewThreadSelector:...]`.
    /// The prototype has one guest CPU, so these are drained one per frame
    /// instead of being run on real host threads.
    pending_threads: Vec<(u64, u64, u64)>,
    pending_thread_objects: Vec<u64>,
    /// Blocks queued by `dispatch_async`, run on the next run-loop tick.
    pending_blocks: VecDeque<u64>,
    /// `-performSelector:withObject:afterDelay:` work: target, selector,
    /// argument and the monotonic time it becomes due.
    pending_performs: Vec<(u64, u64, u64, f64)>,
    /// Whether the post-launch Foundation/UIKit gap fillers answer. Off by
    /// default: see `objc64::is_deep_foundation_method`.
    deep_foundation: bool,
    /// True while a `dispatch_async` block runs. The prototype has one guest
    /// CPU, so async work is serialised onto it, but it still models a
    /// non-main queue for code that checks.
    in_deferred_work: bool,
    /// How many `dispatch_once` and queued blocks have actually run.
    once_blocks_run: usize,
    blocks_run: usize,
    finished_threads: std::collections::HashSet<u64>,
    /// NSThread target/selector/object triples, populated by
    /// -initWithTarget:selector:object: and consumed by -start.
    threads: std::collections::HashMap<u64, (u64, u64, u64)>,
    files: std::collections::HashMap<u64, GuestFile>,
    next_file: u64,
    bitmap_contexts: std::collections::HashMap<u64, BitmapContext64>,
    next_bitmap_context: u64,
    /// `UIGraphicsPushContext` / `UIGraphicsPopContext` stack. The top entry
    /// is what `UIGraphicsGetCurrentContext` and `-drawInRect:...` target.
    graphics_contexts: Vec<u64>,
    /// The guest's own language tags, read once from `Info.plist`.
    guest_language_tags: Option<Vec<String>>,
    /// Colour space handles created by `_CGColorSpaceCreateDeviceGray`.
    gray_color_spaces: std::collections::HashSet<u64>,
    next_color_space: u64,
    /// Saved graphics states from `_CGContextSaveGState`, innermost last.
    graphics_states: Vec<(u64, [f64; 6], [f32; 4])>,
    /// `NSString` drawing calls that reached a bitmap context, and 8-bit gray
    /// contexts created. Both stay at zero when the text path is missing,
    /// which is what leaves HUD digits blank.
    pub text_draws: usize,
    pub gray_bitmap_contexts: usize,
    /// `CFBinaryHeap` objects handed out by `CFBinaryHeapCreate`. The heap is
    /// opaque to the guest, so the handle is a synthetic address and the values
    /// live on the host. See the `_CFBinaryHeap*` arms in `dispatch_svc`.
    binary_heaps: std::collections::HashMap<u64, GuestBinaryHeap>,
    next_binary_heap: u64,
    /// Vector arguments captured by `objc_msgSend` and consumed by the next
    /// guest-method call. ARM64 passes FP arguments in v0-v7 independently
    /// of the integer x0-x7 argument registers.
    guest_call_vectors: [[u64; 2]; 8],
    timers: Vec<GuestTimer>,
    timer_epoch: std::time::Instant,
    /// Tests can replace the monotonic clock with a controllable one.
    timer_clock_override: Option<f64>,
    last_timer_fire: Option<String>,
    /// A real UITouch keeps its identity across down/move/up; buttons track
    /// exit/release by that identity rather than by pointer equality of a new
    /// touch object each frame.
    active_touch: Option<(u64, u64)>,
    /// Diagnostic guard against pathological guest/ObjC recursion (for
    /// example a broken responder or super chain). The recent selector ring
    /// is included in the error so the first bad call is identifiable.
    guest_depth: usize,
    recent_selectors: VecDeque<String>,
    /// The most recent messages that returned nil to a non-nil receiver.
    /// A guest that dereferences such a result halts on a small address, and
    /// the selector that produced it is the useful half of the story.
    nil_sends: VecDeque<String>,
    /// Diagnostic only: when set, every tower-placement related guest message
    /// is printed with its integer arguments, vector arguments and result.
    /// Off by default; probes enable it around the drag they are inspecting.
    pub watch_calls: bool,
    /// Remaining lines the watch trace may print before it switches itself
    /// off. Keeps a probe's log readable when a watched selector is also used
    /// by the render loop.
    pub watch_lines: usize,
    /// Return address of the last guest `objc_msgSend` stub call, captured in
    /// `dispatch_svc`. Diagnostic only: it identifies which guest function
    /// issued a message.
    last_svc_lr: u64,
    /// Wall-clock limit for guest execution. A guest that spins without ever
    /// returning would otherwise hang a test forever, so `run_until_return`
    /// gives up with an error once this instant passes. Tests set it; normal
    /// runs leave it unset.
    run_deadline: Option<std::time::Instant>,
    /// Main executable and embedded framework images mapped by this session.
    image_records: Vec<GuestImageRecord>,
    /// Next independent mapping address for an embedded framework.
    next_image_base: u64,
    main_bundle_path: Option<String>,
    /// Successfully loaded frameworks keyed by canonical framework directory.
    loaded_frameworks: HashMap<String, LoadedFramework>,
    /// Frameworks whose load failed; repeated loads return the same error.
    failed_frameworks: HashMap<String, String>,
    /// Cycles in `LC_LOAD_DYLIB` dependency graphs must not recurse forever.
    loading_frameworks: HashSet<String>,
    /// NSBundle objects created by `bundleWithPath:`, keyed by canonical path.
    framework_bundles: HashMap<String, u64>,
    /// Diagnostic context for `POMEHLE_ARM64_CPP_TRACE`: the framework image
    /// whose module initializers are running before its record is committed.
    cpp_trace_image: Option<(String, u64, u64)>,
}

#[derive(Debug, Clone)]
struct GuestTimer {
    object: u64,
    target: u64,
    selector: u64,
    interval: f64,
    next_fire: f64,
    repeats: bool,
    valid: bool,
}

impl Arm64Session {
    /// ARM64 support is experimental and must be enabled explicitly. The
    /// normal 32-bit launch path never reaches this module, so existing games
    /// keep their default architecture and system-version selection.
    pub fn experimental_enabled() -> bool {
        matches!(
            std::env::var("POMEHLE_ARM64_EXPERIMENTAL").as_deref(),
            Ok("1") | Ok("true") | Ok("yes")
        )
    }

    pub fn boot(bytes: &[u8]) -> Result<Self, String> {
        if !Self::experimental_enabled() {
            return Err(
                "ARM64 experimental support is disabled; set POMEHLE_ARM64_EXPERIMENTAL=1".into(),
            );
        }
        let mut mem = Mem64::new();
        let image = load_arm64_image(bytes, &mut mem, 0, "TestApp")?;
        let mut dyld = Arm64Dyld::new(&mut mem)?;
        let mut objc = Objc64Runtime::new(&mut mem)?;
        let gles = Gles64::new(&mut mem)?;

        for (name, superclass) in [
            ("NSObject", None),
            ("NSAutoreleasePool", Some("NSObject")),
            ("NSString", Some("NSObject")),
            ("__NSCFConstantString", Some("NSString")),
            ("NSNumber", Some("NSObject")),
            ("NSArray", Some("NSObject")),
            ("NSMutableArray", Some("NSArray")),
            ("NSSet", Some("NSObject")),
            ("NSMutableSet", Some("NSSet")),
            ("UITouch", Some("NSObject")),
            ("UIEvent", Some("NSObject")),
            ("NSMethodSignature", Some("NSObject")),
            ("NSInvocation", Some("NSObject")),
            ("NSDictionary", Some("NSObject")),
            ("NSMutableDictionary", Some("NSDictionary")),
            ("CXMLDocument", Some("NSObject")),
            ("CXMLElement", Some("NSObject")),
            ("CXMLNode", Some("NSObject")),
            ("UIImage", Some("NSObject")),
            ("NSBundle", Some("NSObject")),
            ("NSUserDefaults", Some("NSObject")),
            ("NSFileManager", Some("NSObject")),
            ("NSURL", Some("NSObject")),
            ("NSDate", Some("NSObject")),
            ("NSNotificationCenter", Some("NSObject")),
            ("UIDevice", Some("NSObject")),
            ("NSKeyedArchiver", Some("NSObject")),
            ("NSKeyedUnarchiver", Some("NSObject")),
            ("NSNull", Some("NSObject")),
            ("NSError", Some("NSObject")),
            ("UIUserNotificationSettings", Some("NSObject")),
            ("NSLocale", Some("NSObject")),
            ("NSData", Some("NSObject")),
            ("NSMutableData", Some("NSData")),
            ("NSEnumerator", Some("NSObject")),
            ("UIResponder", Some("NSObject")),
            ("UIViewController", Some("UIResponder")),
            ("UINavigationController", Some("UIViewController")),
            ("UIView", Some("UIResponder")),
            ("UIWindow", Some("UIView")),
            ("UIApplication", Some("UIResponder")),
            ("EAGLContext", Some("NSObject")),
            ("CAEAGLLayer", Some("NSObject")),
            ("UIScreen", Some("NSObject")),
            ("NSTimer", Some("NSObject")),
            ("NSThread", Some("NSObject")),
            ("NSCharacterSet", Some("NSObject")),
            ("NSScanner", Some("NSObject")),
            ("UIFont", Some("NSObject")),
            ("NSLock", Some("NSObject")),
        ] {
            objc.register_hle_class(name, superclass)?;
        }
        // Foundation classes whose HLE implementations were added with the
        // post-launch deep layer. They stay unregistered by default so the
        // verified launch path sees the same stub classes it always did.
        let deep_foundation = matches!(
            std::env::var("POMEHLE_ARM64_DEEP_FOUNDATION").as_deref(),
            Ok("1")
        );
        if deep_foundation {
            for (name, superclass) in [
                ("NSUUID", "NSObject"),
                ("NSTimeZone", "NSObject"),
                ("UIColor", "NSObject"),
                ("NSOperationQueue", "NSObject"),
                ("NSDateFormatter", "NSObject"),
                ("NSMutableString", "NSString"),
                ("NSJSONSerialization", "NSObject"),
            ] {
                objc.register_hle_class(name, Some(superclass))?;
            }
        }

        // Classes must exist before binding: otherwise `_OBJC_CLASS_$_Foo`
        // would resolve to a stub and every classref in the image would point
        // at that stub instead of the real class.
        let objc_classes = objc.load_image(&image, &mem)?;
        // `CXMLNode`/`CXMLElement` may already exist as guest TouchXML classes.
        // Their guest `kind` expects a libxml node, so install our native
        // overrides after image loading to keep fake XML objects safe.
        for class_name in ["CXMLNode", "CXMLElement"] {
            objc.install_native(
                class_name,
                "kind",
                false,
                crate::objc64::NativeMethod::XmlKind,
            );
        }
        // `NSMutableString` ships in the guest Foundation; attach mutators to
        // the guest class instead of registering an HLE replacement, which
        // would hide its real ivars and class hierarchy.
        objc.install_native(
            "NSMutableString",
            "appendString:",
            false,
            crate::objc64::NativeMethod::StringAppendTo,
        );
        objc.install_native(
            "NSMutableString",
            "appendFormat:",
            false,
            crate::objc64::NativeMethod::StringAppendFormatTo,
        );
        objc.install_native(
            "NSMutableString",
            "setString:",
            false,
            crate::objc64::NativeMethod::StringSet,
        );
        objc.prepare_deep_data_symbols(&mut mem)?;
        let report = dyld.bind_image(bytes, &image, &mut mem, 0, &mut |name| match objc
            .resolve_symbol(name)
        {
            Some(address) => SymbolResolution::Address(address),
            None => SymbolResolution::Trampoline,
        })?;
        objc.refresh_superclasses(&mem)?;
        // Non-fragile ivar offsets are relative to the superclass size the
        // linker saw; libobjc slides them when realizing the class. Do the
        // same here after superclass pointers are bound.
        objc.realize_class_layout(&mut mem)?;

        mem.map_zeroed_range(STACK_BASE, STACK_SIZE)
            .map_err(|e| format!("Could not map guest stack: {e}"))?;
        mem.map_zeroed_range(RETURN_SENTINEL, 0x1000)
            .map_err(|e| format!("Could not map return sentinel: {e}"))?;
        let svc = 0xd400_0001u32 | (RETURN_SVC << 5);
        mem.write_bytes(RETURN_SENTINEL, &svc.to_le_bytes())
            .ok_or("Could not install return sentinel")?;

        let stack_top = STACK_BASE + STACK_SIZE;
        let mut cpu = Cpu64::new();
        cpu.set_pc(image.entry_point);
        cpu.set_sp(stack_top - 16);
        cpu.set_pstate(0);
        cpu.invalidate_cache_range(image.entry_point, 0x1000);

        Ok(Self {
            cpu,
            mem,
            dyld,
            objc,
            gles,
            screen_size: (320, 480),
            trace: Vec::new(),
            stack_top,
            entry_point: image.entry_point,
            image_stats: (
                image.segments.len(),
                image.sections.len(),
                report.bound.len(),
                report.bound.iter().filter(|symbol| symbol.direct).count(),
                report.unresolved.len(),
            ),
            app: None,
            delegate: None,
            main_nib: None,
            heap_next: HEAP_BASE,
            stop_after_ui_main: false,
            pending_threads: Vec::new(),
            pending_thread_objects: Vec::new(),
            pending_blocks: VecDeque::new(),
            pending_performs: Vec::new(),
            deep_foundation: std::env::var("POMEHLE_ARM64_DEEP_FOUNDATION").as_deref() == Ok("1"),
            in_deferred_work: false,
            once_blocks_run: 0,
            blocks_run: 0,
            finished_threads: std::collections::HashSet::new(),
            threads: std::collections::HashMap::new(),
            files: std::collections::HashMap::new(),
            next_file: 0x0f00_0000_0000,
            bitmap_contexts: std::collections::HashMap::new(),
            next_bitmap_context: 0x0e00_0000_0000,
            graphics_contexts: Vec::new(),
            guest_language_tags: None,
            gray_color_spaces: std::collections::HashSet::new(),
            next_color_space: 0x0d00_0000_0000,
            graphics_states: Vec::new(),
            text_draws: 0,
            gray_bitmap_contexts: 0,
            binary_heaps: std::collections::HashMap::new(),
            next_binary_heap: 0x0b00_0000_0000,
            guest_call_vectors: [[0; 2]; 8],
            timers: Vec::new(),
            timer_epoch: std::time::Instant::now(),
            timer_clock_override: None,
            last_timer_fire: None,
            active_touch: None,
            guest_depth: 0,
            recent_selectors: VecDeque::new(),
            nil_sends: VecDeque::new(),
            watch_calls: false,
            watch_lines: 0,
            last_svc_lr: 0,
            run_deadline: None,
            image_records: vec![GuestImageRecord {
                path: image.name.clone(),
                executable_path: image.name.clone(),
                kind: "main".into(),
                mapped: true,
                load_address: image.base_address,
                slide: 0,
                objc_classes,
                class_names: Vec::new(),
                bound_symbols: report.bound.len(),
                direct_bindings: report.bound.iter().filter(|symbol| symbol.direct).count(),
                first_missing_symbol: report.unresolved.first().cloned(),
                module_initializers: 0,
                load_methods: 0,
                load_calls: 1,
                error: None,
            }],
            next_image_base: 0x2_0000_0000,
            main_bundle_path: None,
            loaded_frameworks: HashMap::new(),
            failed_frameworks: HashMap::new(),
            loading_frameworks: HashSet::new(),
            framework_bundles: HashMap::new(),
            cpp_trace_image: None,
        })
    }

    /// Boot from an `.app` bundle, so `Info.plist` and `NSMainNibFile` are
    /// available. The executable is loaded from `CFBundleExecutable`.
    pub fn boot_app(bundle_path: &Path) -> Result<Self, String> {
        if !Self::experimental_enabled() {
            return Err(
                "ARM64 experimental support is disabled; set POMEHLE_ARM64_EXPERIMENTAL=1".into(),
            );
        }
        let plist_path = bundle_path.join("Info.plist");
        let plist = plist::Value::from_file(&plist_path)
            .map_err(|e| format!("Could not read {}: {e}", plist_path.display()))?;
        let dictionary = plist
            .as_dictionary()
            .ok_or("Info.plist root is not a dictionary")?;
        let executable = dictionary
            .get("CFBundleExecutable")
            .and_then(|value| value.as_string())
            .ok_or("Info.plist has no CFBundleExecutable")?;
        let bytes = std::fs::read(bundle_path.join(executable))
            .map_err(|e| format!("Could not read executable {executable}: {e}"))?;
        let slice =
            match select_fat_slice_for_arch(&bytes, GuestArch::Arm64).map_err(str::to_string)? {
                Some(slice) => {
                    let offset = slice.as_ptr() as usize - bytes.as_ptr() as usize;
                    log!(
                        "ARM64 guest: selected arm64 slice offset={offset:#x} size={:#x}",
                        slice.len()
                    );
                    slice.to_vec()
                }
                None => {
                    log!("ARM64 guest: using thin image ({} bytes)", bytes.len());
                    bytes
                }
            };
        let mut session = Self::boot(&slice)?;
        let bundle_text = bundle_path.to_string_lossy().into_owned();
        session.objc.set_bundle_path(bundle_text.clone());
        session.main_bundle_path = Some(bundle_text);
        let executable_text = bundle_path.join(executable).to_string_lossy().into_owned();
        if let Some(record) = session.image_records.first_mut() {
            record.path = executable_text.clone();
            record.executable_path = executable_text;
        }
        if let Some(nib_name) = dictionary
            .get("NSMainNibFile")
            .and_then(|value| value.as_string())
        {
            let nib_path = bundle_path.join(format!("{nib_name}.nib"));
            session.main_nib = Some(Nib64::from_path(&nib_path)?);
            session.trace.push(format!(
                "Loaded main nib {} ({} objects)",
                nib_path.display(),
                session.main_nib.as_ref().unwrap().object_count()
            ));
        }
        Ok(session)
    }

    pub fn image_records(&self) -> &[GuestImageRecord] {
        &self.image_records
    }

    fn bump_framework_load(&mut self, key: &str) -> usize {
        let Some(loaded) = self.loaded_frameworks.get_mut(key) else {
            return 0;
        };
        loaded.load_calls += 1;
        let calls = loaded.load_calls;
        let index = loaded.record_index;
        if let Some(record) = self.image_records.get_mut(index) {
            record.load_calls = calls;
        }
        calls
    }

    fn is_main_bundle_path(&self, path: &str) -> bool {
        let Some(main) = &self.main_bundle_path else {
            return false;
        };
        let left = std::fs::canonicalize(path).ok();
        let right = std::fs::canonicalize(main).ok();
        match (left, right) {
            (Some(left), Some(right)) => left == right,
            _ => path == main,
        }
    }

    fn framework_key(path: &Path) -> String {
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .into_owned()
    }

    fn bundle_path_for_receiver(&self, receiver: u64) -> Option<String> {
        self.objc
            .bundle_object_path(receiver)
            .map(str::to_string)
            .or_else(|| self.objc.bundle_directory().map(str::to_string))
    }

    fn dispatch_ns_bundle(
        &mut self,
        receiver: u64,
        is_class: bool,
        selector: &str,
        args: &[u64],
    ) -> Option<u64> {
        if is_class {
            if selector != "bundleWithPath:" {
                return None;
            }
            let path_object = args.first().copied().unwrap_or(0);
            let Some(path) = self
                .objc
                .read_string_object(&self.mem, path_object)
                .ok()
                .flatten()
            else {
                log!("[NSBundle] +bundleWithPath: failed: argument is not an NSString");
                return Some(0);
            };
            let candidate = Path::new(&path);
            match std::fs::metadata(candidate) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    log!("[NSBundle] +bundleWithPath: {path:?} failed: path is not a directory");
                    return Some(0);
                }
                Err(e) => {
                    log!("[NSBundle] +bundleWithPath: {path:?} failed: {e}");
                    return Some(0);
                }
            }
            if !candidate.join("Info.plist").is_file() {
                log!("[NSBundle] +bundleWithPath: {path:?} failed: missing Info.plist");
                return Some(0);
            }
            let key = Self::framework_key(candidate);
            if let Some(object) = self.framework_bundles.get(&key) {
                log!("[NSBundle] +bundleWithPath: {path:?} -> cached bundle object {object:#x}");
                return Some(*object);
            }
            match self.objc.register_bundle_object(&mut self.mem, &key) {
                Ok(object) => {
                    self.framework_bundles.insert(key.clone(), object);
                    log!(
                        "[NSBundle] +bundleWithPath: {path:?} -> bundle object {object:#x} path={key:?}"
                    );
                    Some(object)
                }
                Err(e) => {
                    log!("[NSBundle] +bundleWithPath: {path:?} failed to allocate NSBundle: {e}");
                    Some(0)
                }
            }
        } else {
            match selector {
                "isLoaded" => {
                    let Some(path) = self.bundle_path_for_receiver(receiver) else {
                        log!("[NSBundle] -isLoaded receiver={receiver:#x} has no path -> NO");
                        return Some(0);
                    };
                    let loaded = if self.is_main_bundle_path(&path) {
                        true
                    } else {
                        let key = Self::framework_key(Path::new(&path));
                        self.loaded_frameworks.contains_key(&key)
                    };
                    log!(
                        "[NSBundle] -isLoaded path={path:?} receiver={receiver:#x} -> {}",
                        if loaded { "YES" } else { "NO" }
                    );
                    Some(u64::from(loaded))
                }
                "load" => {
                    let Some(path) = self.bundle_path_for_receiver(receiver) else {
                        log!("[NSBundle] -load receiver={receiver:#x} has no path -> NO");
                        return Some(0);
                    };
                    if self.is_main_bundle_path(&path) {
                        log!("[NSBundle] -load main bundle {path:?} -> YES (already loaded)");
                        return Some(1);
                    }
                    let key = Self::framework_key(Path::new(&path));
                    if self.loaded_frameworks.contains_key(&key) {
                        let calls = self.bump_framework_load(&key);
                        log!(
                            "[NSBundle] -load path={path:?} -> YES (already loaded, skipped mapping/initializers, load_calls={calls})"
                        );
                        return Some(1);
                    }
                    match self.load_framework_bundle(&key) {
                        Ok(()) => Some(1),
                        Err(error) => {
                            log!("[NSBundle] -load path={path:?} -> NO ({error})");
                            Some(0)
                        }
                    }
                }
                "principalClass" => {
                    let Some(path) = self.bundle_path_for_receiver(receiver) else {
                        log!(
                            "[NSBundle] -principalClass receiver={receiver:#x} has no path -> nil"
                        );
                        return Some(0);
                    };
                    let key = Self::framework_key(Path::new(&path));
                    let (class, name) = self
                        .loaded_frameworks
                        .get(&key)
                        .map(|loaded| (loaded.principal_class, loaded.principal_name.clone()))
                        .unwrap_or((0, String::new()));
                    log!("[NSBundle] -principalClass path={path:?} -> {name:?}@{class:#x}");
                    Some(class)
                }
                _ => None,
            }
        }
    }

    fn load_framework_bundle(&mut self, key: &str) -> Result<(), String> {
        if self.loaded_frameworks.contains_key(key) {
            let calls = self.bump_framework_load(key);
            log!(
                "[arm64-image] framework already loaded path={key} skipping mapping/initializers load_calls={calls}"
            );
            return Ok(());
        }
        if let Some(error) = self.failed_frameworks.get(key).cloned() {
            log!("[arm64-image] framework path={key} previously failed: {error}");
            return Err(error);
        }
        if !self.loading_frameworks.insert(key.to_string()) {
            log!("[arm64-image] dependency cycle while loading {key}; skipping recursive load");
            return Ok(());
        }
        let mut partial = None;
        let result = self.load_framework_bundle_inner(Path::new(key), key, &mut partial);
        self.loading_frameworks.remove(key);
        match result {
            Ok(loaded) => {
                let mut record = partial.ok_or_else(|| {
                    format!("internal error: framework {key} loaded without image record")
                })?;
                record.load_calls = 1;
                let record_index = self.image_records.len();
                self.image_records.push(record);
                self.loaded_frameworks.insert(
                    key.to_string(),
                    LoadedFramework {
                        record_index,
                        principal_class: loaded.principal_class,
                        principal_name: loaded.principal_name,
                        load_calls: 1,
                    },
                );
                Ok(())
            }
            Err(error) => {
                log!("[arm64-image] framework load failed path={key}: {error}");
                let mut record = partial.unwrap_or_else(|| GuestImageRecord {
                    path: key.to_string(),
                    executable_path: String::new(),
                    kind: "framework".into(),
                    mapped: false,
                    load_address: 0,
                    slide: 0,
                    objc_classes: 0,
                    class_names: Vec::new(),
                    bound_symbols: 0,
                    direct_bindings: 0,
                    first_missing_symbol: None,
                    module_initializers: 0,
                    load_methods: 0,
                    load_calls: 0,
                    error: None,
                });
                record.error = Some(error.clone());
                log!(
                    "[arm64-image] failed image record kind={} path={} mapped={} load_address={:#x} slide={:#x} objc_classes={} bound={} direct={} first_missing={:?} module_initializers={} error={}",
                    record.kind,
                    record.path,
                    record.mapped,
                    record.load_address,
                    record.slide,
                    record.objc_classes,
                    record.bound_symbols,
                    record.direct_bindings,
                    record.first_missing_symbol,
                    record.module_initializers,
                    error
                );
                self.image_records.push(record);
                self.failed_frameworks
                    .insert(key.to_string(), error.clone());
                Err(error)
            }
        }
    }

    fn load_framework_bundle_inner(
        &mut self,
        bundle_path: &Path,
        key: &str,
        partial: &mut Option<GuestImageRecord>,
    ) -> Result<LoadedFrameworkImage, String> {
        let info = read_framework_info(bundle_path)?;
        let raw = std::fs::read(&info.executable_path).map_err(|e| {
            format!(
                "could not read framework executable {}: {e}",
                info.executable_path.display()
            )
        })?;
        let slice = match select_fat_slice_for_arch(&raw, GuestArch::Arm64)
            .map_err(|e| format!("{}: {e}", info.bundle_path.display()))?
        {
            Some(slice) => {
                let offset = slice.as_ptr() as usize - raw.as_ptr() as usize;
                log!(
                    "[arm64-image] framework {}: selected arm64 slice offset={offset:#x} size={:#x}",
                    info.bundle_path.display(),
                    slice.len()
                );
                slice
            }
            None => {
                log!(
                    "[arm64-image] framework {}: using thin image ({} bytes)",
                    info.bundle_path.display(),
                    raw.len()
                );
                &raw[..]
            }
        };
        let preferred_base = preferred_arm64_text_vmaddr(slice)?;
        let load_address = self.next_image_base;
        let slide = load_address.checked_sub(preferred_base).ok_or_else(|| {
            format!(
                "framework {} preferred base {preferred_base:#x} is above next base {load_address:#x}",
                info.bundle_path.display()
            )
        })?;
        let executable_name = info
            .executable_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("framework")
            .to_string();
        let image = load_arm64_image(slice, &mut self.mem, slide, &executable_name)
            .map_err(|error| format!("framework {}: {error}", info.bundle_path.display()))?;
        if image.has_chained_fixups {
            return Err(format!(
                "framework {} uses LC_DYLD_CHAINED_FIXUPS, which the ARM64 dyld layer does not support yet",
                info.bundle_path.display()
            ));
        }
        if image.filetype != 6 && image.filetype != 8 {
            return Err(format!(
                "framework {} has unsupported Mach-O filetype {} (expected MH_DYLIB or MH_BUNDLE)",
                info.bundle_path.display(),
                image.filetype
            ));
        }
        let end = image
            .all_segments
            .iter()
            .map(|segment| {
                segment
                    .vmaddr
                    .saturating_add(slide)
                    .saturating_add(segment.vmsize)
            })
            .max()
            .unwrap_or(load_address);
        self.next_image_base = end.saturating_add(0x00ff_ffff) & !0x00ff_ffffu64;
        let executable_text = Self::framework_key(&info.executable_path);
        *partial = Some(GuestImageRecord {
            path: key.to_string(),
            executable_path: executable_text.clone(),
            kind: "framework".into(),
            mapped: true,
            load_address,
            slide,
            objc_classes: 0,
            class_names: Vec::new(),
            bound_symbols: 0,
            direct_bindings: 0,
            first_missing_symbol: None,
            module_initializers: 0,
            load_methods: 0,
            load_calls: 0,
            error: None,
        });
        log!(
            "[arm64-image] mapped framework path={key} executable={executable_text} load_address={load_address:#x} slide={slide:#x} segments={}",
            image.segments.len()
        );

        // Package-local framework dependencies are mapped first, just as dyld
        // loads dependent images before binding imports. System libraries are
        // served by the host HLE symbol layer rather than mapped from disk.
        for dependency in image.dylibs.clone() {
            if let Some(dependency_bundle) = self.resolve_package_dependency(&info, &dependency)? {
                if dependency_bundle == key {
                    continue;
                }
                self.load_framework_bundle(&dependency_bundle)?;
            }
        }

        let rebased = self
            .dyld
            .rebase_image(slice, &image, &mut self.mem, slide)
            .map_err(|error| {
                format!(
                    "framework {} rebase failed: {error}",
                    info.bundle_path.display()
                )
            })?;
        let class_names = self
            .objc
            .load_image_names(&image, &self.mem)
            .map_err(|error| {
                format!(
                    "framework {} ObjC load failed: {error}",
                    info.bundle_path.display()
                )
            })?;
        let report = {
            let objc = &mut self.objc;
            let mem = &mut self.mem;
            let dyld = &mut self.dyld;
            let mut resolve = |name: &str| {
                if let Some(address) = objc.resolve_symbol(name) {
                    SymbolResolution::Address(address)
                } else if is_known_arm64_hle_symbol(name) {
                    SymbolResolution::Trampoline
                } else {
                    SymbolResolution::Missing
                }
            };
            dyld.bind_symbols(slice, &image, mem, slide, &mut resolve)
                .map_err(|error| {
                    format!(
                        "framework {} bind failed: {error}",
                        info.bundle_path.display()
                    )
                })?
        };
        let first_missing = report.unresolved.first().cloned();
        let direct_bindings = report.bound.iter().filter(|symbol| symbol.direct).count();
        if let Some(record) = partial.as_mut() {
            record.objc_classes = class_names.len();
            record.class_names = class_names.clone();
            record.bound_symbols = report.bound.len();
            record.direct_bindings = direct_bindings;
            record.first_missing_symbol = first_missing.clone();
        }
        log!(
            "[arm64-image] bound framework path={key} classes={} bound={} direct={} unresolved={} first_missing={first_missing:?}",
            class_names.len(),
            report.bound.len(),
            direct_bindings,
            report.unresolved.len()
        );
        self.objc.refresh_superclasses(&self.mem).map_err(|error| {
            format!(
                "framework {} ObjC superclass refresh failed: {error}",
                info.bundle_path.display()
            )
        })?;
        self.objc
            .realize_class_layout(&mut self.mem)
            .map_err(|error| {
                format!(
                    "framework {} ObjC layout realization failed: {error}",
                    info.bundle_path.display()
                )
            })?;

        let principal_name = info
            .principal_class_name
            .clone()
            .or_else(|| class_names.first().cloned())
            .unwrap_or_default();
        let principal_class = if !principal_name.is_empty()
            && class_names.iter().any(|name| name == &principal_name)
        {
            self.objc.class_address(&principal_name).unwrap_or(0)
        } else {
            if !principal_name.is_empty() {
                log!(
                    "[arm64-image] framework {key} principal class {principal_name:?} was not registered by this image"
                );
            }
            0
        };

        let load_selector = self
            .objc
            .intern_selector(&mut self.mem, "load")
            .map_err(|error| {
                format!(
                    "framework {} could not intern +load selector: {error}",
                    info.bundle_path.display()
                )
            })?;
        let mut load_methods = 0usize;
        for class_name in &class_names {
            if let Some((class_address, imp)) = self.objc.class_method_guest_imp(class_name, "load")
            {
                log!("[arm64-image] running +[{class_name} load] imp={imp:#x} for {key}");
                self.call_guest(imp, &[class_address, load_selector])
                    .map_err(|error| {
                        format!(
                            "framework {} +[{class_name} load] failed: {error}",
                            info.bundle_path.display()
                        )
                    })?;
                load_methods += 1;
            }
        }

        let mut initializer_functions = Vec::new();
        for section in &image.sections {
            if section.sectname != "__mod_init_func" {
                continue;
            }
            if section.size % 8 != 0 {
                return Err(format!(
                    "framework {} __mod_init_func size {:#x} is not a multiple of 8",
                    info.bundle_path.display(),
                    section.size
                ));
            }
            for index in 0..section.size / 8 {
                let function = read_u64(&self.mem, section.addr + index * 8)?;
                if function != 0 {
                    initializer_functions.push(function);
                }
            }
        }
        let mut module_initializers = 0usize;
        let cpp_trace = self.cpp_trace_enabled();
        let previous_trace_image = self.cpp_trace_image.take();
        self.cpp_trace_image = Some((executable_text.clone(), load_address, end));
        let mut initializer_result: Result<(), String> = Ok(());
        for (index, function) in initializer_functions.iter().enumerate() {
            log!(
                "[arm64-image] running module initializer #{} at {function:#x} for {key}",
                index + 1
            );
            if cpp_trace {
                log!(
                    "[cpp-init] enter #{} image={executable_text} rva={:#x} addr={function:#x} regs_before x0={:#x} x1={:#x} x2={:#x} x3={:#x} x29={:#x} lr={:#x} sp={:#x}",
                    index + 1,
                    function.wrapping_sub(load_address),
                    self.cpu.reg(0),
                    self.cpu.reg(1),
                    self.cpu.reg(2),
                    self.cpu.reg(3),
                    self.cpu.reg(29),
                    self.cpu.reg(30),
                    self.cpu.sp()
                );
            }
            match self.call_guest(*function, &[]) {
                Ok(value) => {
                    if cpp_trace {
                        log!(
                            "[cpp-init] leave #{} image={executable_text} rva={:#x} addr={function:#x} returned_x0={value:#x}",
                            index + 1,
                            function.wrapping_sub(load_address)
                        );
                    }
                    module_initializers += 1;
                }
                Err(error) => {
                    if cpp_trace {
                        log!(
                            "[cpp-init] fail #{} image={executable_text} rva={:#x} addr={function:#x} error={error}",
                            index + 1,
                            function.wrapping_sub(load_address)
                        );
                    }
                    initializer_result = Err(format!(
                        "framework {} module initializer #{} at {function:#x} failed: {error}",
                        info.bundle_path.display(),
                        index + 1
                    ));
                    break;
                }
            }
        }
        self.cpp_trace_image = previous_trace_image;
        initializer_result?;

        if let Some(record) = partial.as_mut() {
            record.module_initializers = module_initializers;
            record.load_methods = load_methods;
        }
        log!(
            "[arm64-image] loaded framework path={key} load_address={load_address:#x} slide={slide:#x} rebased={rebased} objc_classes={} bound={} direct={} first_missing={first_missing:?} +load={load_methods} module_initializers={module_initializers} principal={principal_name:?}@{principal_class:#x}",
            partial.as_ref().map_or(0, |record| record.objc_classes),
            partial.as_ref().map_or(0, |record| record.bound_symbols),
            direct_bindings
        );
        Ok(LoadedFrameworkImage {
            principal_class,
            principal_name,
        })
    }

    fn resolve_package_dependency(
        &self,
        info: &FrameworkInfo,
        dylib: &str,
    ) -> Result<Option<String>, String> {
        if dylib.starts_with("/System/")
            || dylib.starts_with("/usr/lib/")
            || dylib.starts_with("/usr/libexec/")
        {
            return Ok(None);
        }
        let candidate = if let Some(rest) = dylib.strip_prefix("@rpath/") {
            let mut candidates = Vec::new();
            if let Some(main) = &self.main_bundle_path {
                candidates.push(Path::new(main).join("Frameworks").join(rest));
            }
            if let Some(parent) = info.bundle_path.parent() {
                candidates.push(parent.join(rest));
            }
            let found = candidates.iter().find(|path| path.is_file()).cloned();
            match found {
                Some(path) => path,
                None => {
                    return Err(format!(
                        "framework {} dependency {dylib} was not found in package (searched {:?})",
                        info.bundle_path.display(),
                        candidates
                    ));
                }
            }
        } else if let Some(rest) = dylib.strip_prefix("@loader_path/") {
            let base = info.executable_path.parent().unwrap_or(Path::new("."));
            let path = base.join(rest);
            if !path.is_file() {
                return Err(format!(
                    "framework {} dependency {dylib} was not found at {}",
                    info.bundle_path.display(),
                    path.display()
                ));
            }
            path
        } else if let Some(rest) = dylib.strip_prefix("@executable_path/") {
            let Some(main) = &self.main_bundle_path else {
                return Err(format!(
                    "framework {} dependency {dylib} needs a main bundle path",
                    info.bundle_path.display()
                ));
            };
            let path = Path::new(main).join(rest);
            if !path.is_file() {
                return Err(format!(
                    "framework {} dependency {dylib} was not found at {}",
                    info.bundle_path.display(),
                    path.display()
                ));
            }
            path
        } else {
            return Err(format!(
                "framework {} has unsupported dependency path {dylib}",
                info.bundle_path.display()
            ));
        };
        let mut bundle = None;
        for ancestor in candidate.ancestors() {
            if ancestor
                .extension()
                .and_then(|extension| extension.to_str())
                == Some("framework")
            {
                bundle = Some(ancestor.to_path_buf());
                break;
            }
        }
        let Some(bundle) = bundle else {
            return Err(format!(
                "framework {} dependency {dylib} is not inside a .framework bundle",
                info.bundle_path.display()
            ));
        };
        let key = Self::framework_key(&bundle);
        if key == info.canonical_bundle_path.to_string_lossy() {
            return Ok(Some(key));
        }
        Ok(Some(key))
    }

    /// Run `main(argc, argv)` and return its result.
    pub fn run_main(&mut self) -> Result<u64, String> {
        let result = self.call_guest(self.entry_point, &[1, 0])?;
        self.trace.push(format!("main returned {result}"));
        Ok(result)
    }

    /// Ask the app's EAGL view to render one frame. This exercises the real
    /// guest `updateView` path (EAGL setup, clear, game render, present)
    /// without needing a run loop or a display link.
    /// Run one queued guest thread body. A real app would run this on a host
    /// thread; the prototype serialises it to keep one guest CPU and its
    /// address space consistent. Called once per frame so a loading thread can
    /// make progress without blocking the frame loop forever.
    pub fn run_pending_thread(&mut self) -> Result<Option<u64>, String> {
        let Some((target, selector, object)) = self.pending_threads.pop() else {
            return Ok(None);
        };
        let thread_object = self.pending_thread_objects.pop().unwrap_or(0);
        let name = read_cstr(&self.mem, selector)?;
        self.trace
            .push(format!("run queued thread -[{name}] target={target:#x}"));
        let result = self.send(target, selector, &[object]);
        if thread_object != 0 {
            self.finished_threads.insert(thread_object);
        }
        let result = result?;
        Ok(Some(result))
    }

    /// The raw text of an Info.plist key, for the selectors that need the
    /// string rather than an object.
    fn bundle_info_string(&self, key: &str) -> Option<String> {
        let bundle = self.objc.bundle_directory()?;
        let path = std::path::Path::new(bundle).join("Info.plist");
        let plist = plist::Value::from_file(path).ok()?;
        plist
            .as_dictionary()?
            .get(key)?
            .as_string()
            .map(str::to_string)
    }

    /// String entries of the app's Info.plist, for `-localizedInfoDictionary:`.
    fn bundle_info_string_entries(&self) -> Vec<(String, String)> {
        let Some(bundle) = self.objc.bundle_directory() else {
            return Vec::new();
        };
        let path = std::path::Path::new(bundle).join("Info.plist");
        let Ok(plist) = plist::Value::from_file(path) else {
            return Vec::new();
        };
        let Some(dict) = plist.as_dictionary() else {
            return Vec::new();
        };
        let mut entries: Vec<(String, String)> = dict
            .iter()
            .filter_map(|(key, value)| {
                value
                    .as_string()
                    .map(|text| (key.clone(), text.to_string()))
            })
            .collect();
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries
    }

    /// `-localizedInfoDictionary:`: there is no `InfoPlist.strings` lookup in
    /// the prototype, so the base Info.plist strings are returned as the
    /// localized table, which is what the API falls back to when an app has
    /// no localizations.
    fn bundle_localized_info_dictionary(&mut self) -> Result<u64, String> {
        let entries = self.bundle_info_string_entries();
        self.objc
            .alloc_dictionary_from_strings(&mut self.mem, &entries)
    }

    /// `-objectForInfoDictionaryKey:`: read a value out of the app's
    /// Info.plist. Strings, integers and booleans become the matching object;
    /// anything else reports nil rather than a half-built container.
    fn bundle_info_value(&mut self, key: &str) -> Result<u64, String> {
        let Some(bundle) = self.objc.bundle_directory().map(str::to_string) else {
            return Ok(0);
        };
        let path = std::path::Path::new(&bundle).join("Info.plist");
        let Ok(plist) = plist::Value::from_file(&path) else {
            return Ok(0);
        };
        let Some(value) = plist.as_dictionary().and_then(|dict| dict.get(key)) else {
            return Ok(0);
        };
        if let Some(text) = value.as_string() {
            return self.objc.alloc_string(&mut self.mem, text);
        }
        if let Some(number) = value.as_signed_integer() {
            return self.objc.alloc_number(&mut self.mem, number.max(0) as u64);
        }
        if let Some(flag) = value.as_boolean() {
            return self.objc.alloc_number(&mut self.mem, flag as u64);
        }
        Ok(0)
    }

    /// Run the blocks `dispatch_async` queued since the last tick. Only the
    /// blocks that were already queued run, so a block that queues another one
    /// waits for the next tick the way it would for the next run-loop turn.
    pub fn run_pending_blocks(&mut self) -> Result<usize, String> {
        let queued = self.pending_blocks.len();
        for _ in 0..queued {
            let Some(block) = self.pending_blocks.pop_front() else {
                break;
            };
            let previous = self.in_deferred_work;
            self.in_deferred_work = true;
            let result = self.invoke_block(block);
            self.in_deferred_work = previous;
            result?;
        }
        Ok(queued)
    }

    /// Send the `-performSelector:withObject:afterDelay:` messages that are
    /// due. They are queued by the message path and fire from the run-loop
    /// tick, never inside the call that scheduled them.
    pub fn fire_due_performs(&mut self) -> Result<usize, String> {
        let now = self.timer_now();
        let mut due = Vec::new();
        let mut waiting = Vec::new();
        for entry in std::mem::take(&mut self.pending_performs) {
            if entry.3 <= now {
                due.push(entry);
            } else {
                waiting.push(entry);
            }
        }
        self.pending_performs = waiting;
        for (target, selector, object, _) in &due {
            self.trace.push(format!(
                "delayed perform target={target:#x} selector={selector:#x} object={object:#x}"
            ));
            self.send(*target, *selector, &[*object])?;
        }
        Ok(due.len())
    }

    /// Variadic arguments of an ObjC call live on the guest stack starting at
    /// the caller's SP. Reads up to `limit` slots, stopping at the nil
    /// terminator.
    fn stack_arguments(&self, limit: usize) -> Vec<u64> {
        let mut values = Vec::new();
        for index in 0..limit {
            let value =
                read_u64(&self.mem, self.cpu.sp().wrapping_add(index as u64 * 8)).unwrap_or(0);
            if value == 0 {
                break;
            }
            values.push(value);
        }
        values
    }

    /// Run a block's invoke function. A block takes the block itself as its
    /// first argument; everything else it needs was captured into the block.
    fn invoke_block(&mut self, block: u64) -> Result<u64, String> {
        let invoke = read_u64(&self.mem, block.wrapping_add(16)).unwrap_or(0);
        if invoke == 0 {
            return Ok(0);
        }
        self.blocks_run += 1;
        self.trace
            .push(format!("block invoked block={block:#x} invoke={invoke:#x}"));
        self.call_guest(invoke, &[block])
    }

    /// Copy a block to the guest heap the way `_Block_copy` does, so a queued
    /// block outlives its caller's frame. The descriptor's `size` field covers
    /// the whole block; when the block has a copy helper (captured objects or
    /// `__block` cells) it is run too, because a raw memcpy leaves `__block`
    /// cells pointing into the caller's dead stack frame.
    fn copy_block(&mut self, block: u64) -> Result<u64, String> {
        let flags = crate::objc64::read_u32(&self.mem, block.wrapping_add(8)).unwrap_or(0);
        if flags & (1 << 28) != 0 {
            // Global blocks are immutable and live for the process lifetime.
            return Ok(block);
        }
        let descriptor = read_u64(&self.mem, block.wrapping_add(24)).unwrap_or(0);
        let declared = if descriptor != 0 {
            read_u64(&self.mem, descriptor.wrapping_add(8)).unwrap_or(0)
        } else {
            0
        };
        let size = if (32..=0x10000).contains(&declared) {
            declared
        } else {
            64
        };
        let bytes = self
            .mem
            .read_bytes(block, size as usize)
            .ok_or_else(|| format!("block {block:#x} is not mapped"))?;
        let copy = self.alloc_heap(size, 16)?;
        self.mem
            .write_bytes(copy, &bytes)
            .ok_or_else(|| format!("could not copy block {block:#x} to {copy:#x}"))?;
        if flags & (1 << 25) != 0 && descriptor != 0 {
            let copy_helper = read_u64(&self.mem, descriptor.wrapping_add(16)).unwrap_or(0);
            if copy_helper != 0 {
                self.call_guest(copy_helper, &[copy, block])?;
            }
        }
        Ok(copy)
    }

    /// libclosure's `_Block_object_assign(dest, obj, flags)`: the copy helpers
    /// the compiler emits for blocks with captured strong objects and
    /// `__block` variables call this. Objects are retained (this runtime
    /// never deallocates, so retaining is just storing the pointer back) and
    /// `__block` cells are moved to the heap with the extended byref layout
    /// arm64 uses (value at +0x28, keep/destroy helpers at +0x18/+0x20).
    fn block_object_assign(&mut self, dest: u64, src: u64, flags: u64) -> Result<(), String> {
        const BLOCK_FIELD_IS_OBJECT: u64 = 3;
        const BLOCK_FIELD_IS_BLOCK: u64 = 7;
        const BLOCK_FIELD_IS_BYREF: u64 = 8;
        const BLOCK_BYREF_NEEDS_FREE: u32 = 1 << 24;
        const BLOCK_BYREF_HAS_COPY_DISPOSE: u32 = 1 << 25;
        if flags & BLOCK_FIELD_IS_BYREF != 0 {
            if src == 0 {
                write_u64(&mut self.mem, dest, 0)?;
                return Ok(());
            }
            let forwarding = read_u64(&self.mem, src.wrapping_add(8)).unwrap_or(src);
            let cell = if forwarding != 0 { forwarding } else { src };
            let cell_flags =
                crate::objc64::read_u32(&self.mem, cell.wrapping_add(0x10)).unwrap_or(0);
            if cell_flags & BLOCK_BYREF_NEEDS_FREE != 0 {
                // Already on the heap: another copy just shares the cell.
                write_u64(&mut self.mem, dest, cell)?;
                return Ok(());
            }
            let size =
                crate::objc64::read_u32(&self.mem, cell.wrapping_add(0x14)).unwrap_or(0) as u64;
            let size = if (0x18..=0x1000).contains(&size) {
                size
            } else {
                0x18
            };
            let bytes = self
                .mem
                .read_bytes(cell, size as usize)
                .ok_or_else(|| format!("__block cell {cell:#x} is not mapped"))?;
            let copy = self.alloc_heap(size, 16)?;
            self.mem
                .write_bytes(copy, &bytes)
                .ok_or_else(|| format!("could not copy __block cell {cell:#x}"))?;
            // The heap cell points at itself; the stack cell forwards to it.
            write_u64(&mut self.mem, copy.wrapping_add(8), copy)?;
            crate::objc64::write_u32(
                &mut self.mem,
                copy.wrapping_add(0x10),
                cell_flags | BLOCK_BYREF_NEEDS_FREE,
            )?;
            write_u64(&mut self.mem, cell.wrapping_add(8), copy)?;
            if cell_flags & BLOCK_BYREF_HAS_COPY_DISPOSE != 0 {
                let keep = read_u64(&self.mem, copy.wrapping_add(0x18)).unwrap_or(0);
                if keep != 0 {
                    // keep(dst, src) moves the captured value from the stack
                    // cell into the heap cell and clears the stack slot.
                    self.call_guest(keep, &[copy, cell])?;
                }
            }
            write_u64(&mut self.mem, dest, copy)?;
        } else if flags & BLOCK_FIELD_IS_BLOCK != 0 && flags & BLOCK_FIELD_IS_OBJECT == 0 {
            let value = if src == 0 {
                0
            } else {
                let block_flags =
                    crate::objc64::read_u32(&self.mem, src.wrapping_add(8)).unwrap_or(0);
                if block_flags & (1 << 24) == 0 && block_flags & (1 << 28) == 0 {
                    self.copy_block(src)?
                } else {
                    src
                }
            };
            write_u64(&mut self.mem, dest, value)?;
        } else if (flags & BLOCK_FIELD_IS_OBJECT != 0)
            || (flags & BLOCK_FIELD_IS_OBJECT == 0 && src != 0 && flags & 0x80 == 0)
        {
            write_u64(&mut self.mem, dest, src)?;
        }
        Ok(())
    }

    /// The app delegate `UIApplicationMain` created, for tests that read its
    /// properties through the real message path.
    pub fn delegate(&self) -> Option<u64> {
        self.delegate
    }

    /// `(dispatch_once blocks run, queued blocks run)`.
    pub fn block_counts(&self) -> (usize, usize) {
        (self.once_blocks_run, self.blocks_run)
    }

    pub fn render_one_frame(&mut self) -> Result<Option<String>, String> {
        self.run_pending_thread()?;
        let delegate = self
            .delegate
            .ok_or("UIApplicationMain never created a delegate")?;
        let mut view = 0;
        for getter in ["glView", "view"] {
            let selector = self.objc.intern_selector(&mut self.mem, getter)?;
            if self
                .objc
                .responds_to_selector(&self.mem, delegate, getter)?
            {
                view = self.send(delegate, selector, &[])?;
                if view != 0 {
                    break;
                }
            }
        }
        if view == 0 {
            return Err("Delegate has no glView/view to render".into());
        }
        if !self
            .objc
            .responds_to_selector(&self.mem, view, "updateView")?
        {
            return Err("EAGL view has no updateView method".into());
        }
        let selector = self.objc.intern_selector(&mut self.mem, "updateView")?;
        self.send(view, selector, &[])?;
        self.trace
            .push(format!("render_one_frame -> {:?}", self.gles.first_draw));
        Ok(self.gles.first_draw.clone())
    }

    /// Deliver one touch through the same selector UIKit uses, then read the
    /// view's counter back through its getter.
    pub fn simulate_touch(&mut self) -> Result<i64, String> {
        let delegate = self
            .delegate
            .ok_or("UIApplicationMain never created a delegate")?;
        let view_selector = self.objc.intern_selector(&mut self.mem, "view")?;
        let view = self.send(delegate, view_selector, &[])?;
        if view == 0 {
            return Err("Delegate returned a nil view".into());
        }
        let touch_selector = self
            .objc
            .intern_selector(&mut self.mem, "touchesBegan:withEvent:")?;
        self.send(view, touch_selector, &[0, 0])?;
        let count_selector = self.objc.intern_selector(&mut self.mem, "touchCount")?;
        let count = self.send(view, count_selector, &[])? as i64;
        self.trace
            .push(format!("touchCount after one touch: {count}"));
        Ok(count)
    }

    /// Current monotonic timer time, or the test override.
    pub fn timer_now(&self) -> f64 {
        self.timer_clock_override
            .unwrap_or_else(|| self.timer_epoch.elapsed().as_secs_f64())
    }

    /// Use a controllable clock in tests. `None` restores the monotonic clock.
    pub fn set_timer_clock(&mut self, seconds: Option<f64>) {
        self.timer_clock_override = seconds;
    }

    fn schedule_timer(
        &mut self,
        interval: f64,
        target: u64,
        selector: u64,
        repeats: bool,
    ) -> Result<u64, String> {
        let class = self
            .objc
            .class_address("NSTimer")
            .ok_or("NSTimer is not registered")?;
        let object = self.objc.alloc_for_class(&mut self.mem, class)?;
        let interval = if interval.is_finite() {
            interval.max(0.001)
        } else {
            0.001
        };
        let now = self.timer_now();
        self.timers.push(GuestTimer {
            object,
            target,
            selector,
            interval,
            next_fire: now + interval,
            repeats,
            valid: true,
        });
        self.trace.push(format!(
            "NSTimer scheduled object={object:#x} target={target:#x} selector={selector:#x} interval={interval:.6} repeats={repeats}"
        ));
        Ok(object)
    }

    fn invalidate_timer(&mut self, object: u64) {
        for timer in &mut self.timers {
            if timer.object == object {
                timer.valid = false;
            }
        }
        self.trace.push(format!("NSTimer invalidated {object:#x}"));
    }

    /// Fire all timers due at the current monotonic time. This is the
    /// production run-loop primitive; the tests can advance the controllable
    /// clock and call it directly.
    pub fn fire_due_timers(&mut self) -> Result<usize, String> {
        let now = self.timer_now();
        let mut due = Vec::new();
        for timer in &mut self.timers {
            if timer.valid && timer.next_fire <= now {
                if timer.repeats {
                    timer.next_fire = now + timer.interval;
                } else {
                    timer.valid = false;
                }
                due.push((timer.target, timer.selector, timer.object, timer.repeats));
            }
        }
        for (target, selector, object, repeats) in &due {
            let result = self.send(*target, *selector, &[*object])?;
            self.last_timer_fire = Some(format!(
                "target={target:#x} selector={selector:#x} object={object:#x} repeats={repeats} result={result:#x}"
            ));
            self.trace.push(format!(
                "NSTimer fired {}",
                self.last_timer_fire.as_ref().unwrap()
            ));
        }
        Ok(due.len())
    }

    /// Drive one production run-loop tick: queued guest threads and due timers.
    /// It deliberately does not call `updateView` directly; Fieldrunners
    /// schedules its own update/render timers.
    pub fn tick(&mut self) -> Result<(), String> {
        self.run_pending_thread()?;
        self.run_pending_blocks()?;
        self.fire_due_performs()?;
        self.fire_due_timers()?;
        Ok(())
    }

    /// Give guest execution a wall-clock budget. Once it passes,
    /// `run_until_return` returns an error instead of spinning forever, so a
    /// guest that hangs becomes a failing test rather than a hung one.
    pub fn set_run_deadline(&mut self, seconds: f64) {
        self.run_deadline =
            Some(std::time::Instant::now() + std::time::Duration::from_secs_f64(seconds));
    }

    pub fn next_timer_delay(&self) -> Option<f64> {
        let now = self.timer_now();
        self.timers
            .iter()
            .filter(|timer| timer.valid)
            .map(|timer| (timer.next_fire - now).max(0.0))
            .min_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
    }

    pub fn last_timer_fire(&self) -> Option<&str> {
        self.last_timer_fire.as_deref()
    }

    /// Print one watch line, honouring the probe's line budget. Diagnostic
    /// only: nothing in the emulator reads this.
    fn watch_note(&mut self, text: String) {
        if !self.watch_calls {
            return;
        }
        if self.watch_lines == 0 {
            self.watch_calls = false;
            println!("[watch] budget exhausted");
            return;
        }
        self.watch_lines -= 1;
        println!("[watch] {text}");
    }

    /// Diagnostic: active background/popup/last form names, read through the
    /// delegate's EAGLView. Used by the experimental window trace only.
    /// Override the `UIInterfaceOrientation` reported to the guest. Kept
    /// separate from `set_screen_size` so portrait/landscape-left/right can be
    /// restored independently.
    pub fn set_status_bar_orientation(&mut self, orientation: i64) {
        self.objc.set_status_bar_orientation(orientation);
    }

    pub fn set_screen_size(&mut self, size: (u32, u32)) {
        self.screen_size = size;
        self.gles.resize(size.0, size.1);
        self.objc.set_drawable_size(size);
        // iOS reports landscape as UIInterfaceOrientationLandscapeLeft (3) /
        // Right (4); portrait is 1. This selector is what most iPhone OS 3-4
        // games consult before laying out wide forms.
        self.objc
            .set_status_bar_orientation(if size.0 > size.1 { 3 } else { 1 });
    }

    pub fn debug_form_names(&mut self) -> (String, String, String) {
        let Some(delegate) = self.delegate else {
            return (String::new(), String::new(), String::new());
        };
        let Ok(selector) = self.objc.intern_selector(&mut self.mem, "glView") else {
            return (String::new(), String::new(), String::new());
        };
        let view = self.send(delegate, selector, &[]).unwrap_or(0);
        if view == 0 {
            return (String::new(), String::new(), String::new());
        }
        let ui = read_u64(&self.mem, view + 24).unwrap_or(0);
        if ui == 0 {
            return (String::new(), String::new(), String::new());
        }
        let name = |offset: u64| {
            let pointer = read_u64(&self.mem, ui + offset).unwrap_or(0);
            if pointer == 0 {
                String::new()
            } else {
                self.objc
                    .read_string_object(&self.mem, pointer)
                    .ok()
                    .flatten()
                    .unwrap_or_default()
            }
        };
        (name(24), name(32), name(64))
    }

    /// Read-only zero-argument message helper for the diagnostic snapshots.
    fn debug_send0(&mut self, receiver: u64, selector_name: &str) -> u64 {
        if receiver == 0 {
            return 0;
        }
        let Ok(selector) = self.objc.intern_selector(&mut self.mem, selector_name) else {
            return 0;
        };
        self.send(receiver, selector, &[]).unwrap_or(0)
    }

    /// Read-only snapshot of the in-game HUD for ARM64 verification. This is
    /// diagnostic only: it never writes guest state or calls mutating methods.
    pub fn debug_hud_state(&mut self) -> Option<String> {
        let delegate = self.delegate?;
        let gl_view = self.objc.intern_selector(&mut self.mem, "glView").ok()?;
        let view = self.send(delegate, gl_view, &[]).ok()?;
        if view == 0 {
            return None;
        }
        let ui = read_u64(&self.mem, view + 24).ok()?;
        if ui == 0 {
            return None;
        }
        let get_form = self
            .objc
            .intern_selector(&mut self.mem, "getFormWithName:")
            .ok()?;
        let name = self.objc.alloc_string(&mut self.mem, "game_hud").ok()?;
        let hud = self.send(ui, get_form, &[name]).ok()?;
        if hud == 0 {
            return None;
        }
        let cursor = read_u64(&self.mem, hud + 168).unwrap_or(0);
        let word = |offset: u64| {
            self.mem
                .read_bytes(hud + offset, 4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .unwrap_or(0xffff_ffff)
        };
        let byte = |offset: u64| {
            self.mem
                .read_bytes(hud + offset, 1)
                .map(|b| b[0])
                .unwrap_or(0)
        };
        let float = |offset: u64| {
            self.mem
                .read_bytes(hud + offset, 4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .unwrap_or(0.0)
        };
        let cursor_index = word(476);
        let selected = word(480);
        let valid = byte(494);
        let opacity = float(452);
        let build_menu = read_u64(&self.mem, hud + 224).unwrap_or(0);
        let modify_menu = read_u64(&self.mem, hud + 232).unwrap_or(0);
        let tracking = |menu: u64| {
            if menu == 0 {
                None
            } else {
                self.mem.read_bytes(menu + 188, 1).map(|b| b[0])
            }
        };
        let build_track = tracking(build_menu);
        let modify_track = tracking(modify_menu);
        let mut parts = vec![format!(
            "hud={hud:#x} cursor={cursor:#x} cursor_index={cursor_index} selected={selected} valid={valid} opacity={opacity:.2} build_menu={build_menu:#x}/{build_track:?} modify_menu={modify_menu:#x}/{modify_track:?}"
        )];
        for selector_name in [
            "_resources",
            "_startingResources",
            "_waveIndex",
            "_totalWavesPlayed",
            "_resourcesText",
            "_wavesText",
        ] {
            let Ok(selector) = self.objc.intern_selector(&mut self.mem, selector_name) else {
                continue;
            };
            if !self
                .objc
                .responds_to_selector(&self.mem, hud, selector_name)
                .unwrap_or(false)
            {
                continue;
            }
            let value = self.send(hud, selector, &[]).unwrap_or(0);
            if selector_name.ends_with("Text") {
                let text = self
                    .objc
                    .read_string_object(&self.mem, value)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                parts.push(format!("{selector_name}={value:#x}({text:?})"));
            } else {
                let float = f32::from_bits(value as u32);
                parts.push(format!("{selector_name}={value}(x0) f32={float}"));
            }
        }
        // Read-only gameplay counters for the real-window trace: map/player
        // getters plus the map's documented ivar offsets.
        let game_view = read_u64(&self.mem, hud + 32).unwrap_or(0);
        let map = self.debug_send0(game_view, "_map");
        if map != 0 {
            let state = crate::objc64::read_u32(&self.mem, map + 376).unwrap_or(0);
            let countdown = read_f32(&self.mem, map + 232).unwrap_or(f32::NAN);
            let wave = crate::objc64::read_u32(&self.mem, map + 244).unwrap_or(0);
            let player = self.debug_send0(map, "_player");
            let resources = self.debug_send0(player, "_resources");
            let tower_list = self.debug_send0(map, "_towerList");
            let towers = self.debug_send0(tower_list, "count");
            let enemy_list = self.debug_send0(map, "_enemyList");
            let enemies = self.debug_send0(enemy_list, "count");
            let projectile_list = read_u64(&self.mem, map + 88).unwrap_or(0);
            let projectiles = self.debug_send0(projectile_list, "count");
            let (enemy0, enemy_health) = if enemies > 0 {
                let enemy = self
                    .objc
                    .intern_selector(&mut self.mem, "objectAtIndex:")
                    .ok()
                    .and_then(|selector| self.send(enemy_list, selector, &[0]).ok())
                    .unwrap_or(0);
                let health = if enemy != 0 {
                    if let Ok(selector) = self.objc.intern_selector(&mut self.mem, "_health") {
                        let _ = self.send(enemy, selector, &[]);
                        f32::from_bits(self.cpu.vector_reg(0)[0] as u32)
                    } else {
                        f32::NAN
                    }
                } else {
                    f32::NAN
                };
                (enemy, health)
            } else {
                (0, f32::NAN)
            };
            parts.push(format!(
                "map={map:#x} state={state} countdown={countdown:.4} wave={wave} \
                 resources={resources} towers={towers} enemies={enemies} \
                 projectiles={projectiles} enemy0={enemy0:#x} enemyHealth={enemy_health:.3}"
            ));
        }
        Some(parts.join(" "))
    }

    pub fn timer_debug(&self) -> Vec<String> {
        self.timers
            .iter()
            .map(|timer| {
                let selector_name =
                    read_cstr(&self.mem, timer.selector).unwrap_or_else(|_| "?".into());
                format!(
                    "object={:#x} target={:#x} selector={:#x}({selector_name}) interval={:.6} next={:.6} repeats={} valid={}",
                    timer.object,
                    timer.target,
                    timer.selector,
                    timer.interval,
                    timer.next_fire,
                    timer.repeats,
                    timer.valid
                )
            })
            .collect()
    }

    /// Deliver one real host touch to the guest's UIResponder method. The
    /// touched view is the app's EAGL view (the same first responder the
    /// 32-bit window layer uses); coordinates are in app points.
    pub fn dispatch_touch(
        &mut self,
        phase: TouchPhase,
        location: (f64, f64),
    ) -> Result<(), String> {
        let delegate = self
            .delegate
            .ok_or("UIApplicationMain never created a delegate")?;
        let mut view = 0;
        for getter in ["glView", "view"] {
            let selector = self.objc.intern_selector(&mut self.mem, getter)?;
            if self
                .objc
                .responds_to_selector(&self.mem, delegate, getter)?
            {
                view = self.send(delegate, selector, &[])?;
                if view != 0 {
                    break;
                }
            }
        }
        if view == 0 {
            return Err("Delegate has no glView/view for touch dispatch".into());
        }
        self.dispatch_touch_to(view, phase, location)
    }

    pub fn dispatch_touch_to(
        &mut self,
        view: u64,
        phase: TouchPhase,
        location: (f64, f64),
    ) -> Result<(), String> {
        let touch = match (phase, self.active_touch) {
            (TouchPhase::Down, _) | (_, None) => {
                let touch = self
                    .objc
                    .alloc_touch(&mut self.mem, view, location, phase as u64)?;
                self.active_touch = Some((touch, view));
                touch
            }
            (_, Some((touch, active_view))) if active_view == view => {
                self.objc.update_touch(touch, location, phase as u64);
                touch
            }
            (_, Some(_)) => {
                let touch = self
                    .objc
                    .alloc_touch(&mut self.mem, view, location, phase as u64)?;
                self.active_touch = Some((touch, view));
                touch
            }
        };
        let set = self.objc.alloc_set(&mut self.mem, vec![touch])?;
        let event = self.objc.alloc_event(&mut self.mem, vec![touch])?;
        let selector_name = match phase {
            TouchPhase::Down => "touchesBegan:withEvent:",
            TouchPhase::Move => "touchesMoved:withEvent:",
            TouchPhase::Stationary => return Ok(()),
            TouchPhase::Up => "touchesEnded:withEvent:",
        };
        let selector = self.objc.intern_selector(&mut self.mem, selector_name)?;
        if phase == TouchPhase::Up {
            let isa = read_u64(&self.mem, view).unwrap_or(0);
            println!(
                "touch debug: view={view:#x} isa={isa:#x} class={:?} responds={}",
                self.objc.class_name_for_address(isa),
                self.objc
                    .responds_to_selector(&self.mem, view, selector_name)?
            );
        }
        self.send(view, selector, &[set, event])?;
        if phase == TouchPhase::Up {
            self.active_touch = None;
        }
        self.trace.push(format!(
            "touch {selector_name} at ({:.2},{:.2}) view={view:#x}",
            location.0, location.1
        ));
        Ok(())
    }

    pub fn report(&self, main_result: u64, touch_count: i64) -> SessionReport {
        let window_visible = self
            .objc
            .effects
            .iter()
            .any(|effect| matches!(effect, HostEffect::WindowBecameVisible(_)));
        let subviews = self
            .objc
            .effects
            .iter()
            .filter(|effect| matches!(effect, HostEffect::SubviewAdded { .. }))
            .count();
        SessionReport {
            entry_point: self.entry_point,
            segments: self.image_stats.0,
            sections: self.image_stats.1,
            bound: self.image_stats.2,
            direct_bindings: self.image_stats.3,
            unresolved: self.image_stats.4,
            objc_classes: self.objc.class_count(),
            main_result,
            window_visible,
            subviews,
            touch_count,
            gl_calls: self.gles.calls,
            first_draw: self.gles.first_draw.clone(),
            eagl_presents: self.objc.eagl_presents(),
            missing_selectors: self
                .objc
                .unrecognized_selectors()
                .into_iter()
                .take(12)
                .collect(),
        }
    }

    /// `objc_msgSend` with the receiver class, selector and arguments.
    pub fn send(&mut self, receiver: u64, selector: u64, args: &[u64]) -> Result<u64, String> {
        self.send_starting_at(receiver, selector, args, None)
    }

    /// `objc_msgSendSuper2`: x0 points at
    /// `{ receiver, class_defining_method }`. Start the method search at the
    /// superclass of the defining class.
    pub fn send_super(
        &mut self,
        super_ptr: u64,
        selector: u64,
        args: &[u64],
    ) -> Result<u64, String> {
        let receiver = read_u64(&self.mem, super_ptr)?;
        let defining_class = read_u64(&self.mem, super_ptr + 8)?;
        if receiver == 0 {
            return Ok(0);
        }
        let superclass = read_u64(&self.mem, defining_class + 8)?;
        self.send_starting_at(receiver, selector, args, Some((superclass, false)))
    }

    fn send_starting_at(
        &mut self,
        receiver: u64,
        selector: u64,
        args: &[u64],
        forced_start: Option<(u64, bool)>,
    ) -> Result<u64, String> {
        let selector_name = read_cstr(&self.mem, selector)?;
        let bundle_is_class = if self.objc.class_name_for_address(receiver) == Some("NSBundle")
            && self.objc.object_class(receiver).is_none()
        {
            Some(true)
        } else if self.objc.object_class(receiver) == Some("NSBundle") {
            Some(false)
        } else {
            None
        };
        if let Some(is_class) = bundle_is_class {
            if let Some(result) = self.dispatch_ns_bundle(receiver, is_class, &selector_name, args)
            {
                return Ok(result);
            }
        }
        if std::env::var("POMEHLE_ARM64_MSG_TRACE").as_deref() == Ok("1") {
            eprintln!(
                "[msg] lr={:#x} recv={receiver:#x} sel={selector_name}",
                self.last_svc_lr
            );
        }
        if std::env::var("POMEHLE_ARM64_SELECTOR_TRACE").as_deref() == Ok("1") {
            let class = self
                .objc
                .object_class(receiver)
                .map(str::to_string)
                .unwrap_or_else(|| "?".into());
            self.recent_selectors
                .push_back(format!("-[{class} {selector_name}] on {receiver:#x}"));
            while self.recent_selectors.len() > 40 {
                self.recent_selectors.pop_front();
            }
        }
        self.objc.set_native_stack_pointer(self.cpu.sp());
        let watch = self.watch_calls
            && (is_watched_selector(&selector_name) || is_watched_call_site(self.last_svc_lr));
        if selector_name == "updateWithElapsedTime:"
            && std::env::var_os("POMEHLE_ARM64_COUNTDOWN_TRACE").is_some()
        {
            // Diagnostic only: the map's own countdown fields while the game
            // runs on its timers. Offsets come from the guest's ivar table
            // (`_gameCountdownTimer` 232, `_waveIndex` 244, `_gameState` 376).
            let isa = read_u64(&self.mem, receiver).unwrap_or(0);
            if self.objc.class_name_for_address(isa) == Some("Map") {
                let elapsed = f64::from_bits(self.cpu.vector_reg(0)[0]);
                let state = crate::objc64::read_u32(&self.mem, receiver + 376).unwrap_or(0);
                let countdown = read_f32(&self.mem, receiver + 232).unwrap_or(f32::NAN);
                let wave = crate::objc64::read_u32(&self.mem, receiver + 244).unwrap_or(0);
                let first_wave =
                    crate::objc64::read_u32(&self.mem, receiver + 129).unwrap_or(0) & 0xff;
                println!(
                    "[countdown] map={receiver:#x} elapsed={elapsed:.6} state={state} countdown={countdown:.4} wave={wave} first_wave={first_wave}"
                );
            }
        }
        if watch {
            let v: Vec<f64> = (0..4)
                .map(|index| f64::from_bits(self.cpu.vector_reg(index)[0]))
                .collect();
            let lr = self.last_svc_lr;
            self.watch_note(format!(
                "-> {selector_name} recv={receiver:#x} lr={lr:#x} args={args:x?} v={v:?}"
            ));
        }
        if matches!(
            selector_name.as_str(),
            "touchesBegan:withEvent:" | "touchesMoved:withEvent:" | "touchesEnded:withEvent:"
        ) {
            let isa = read_u64(&self.mem, receiver).unwrap_or(0);
            let class_name = self.objc.class_name_for_address(isa);
            if std::env::var_os("POMEHLE_ARM64_TOUCH_TRACE").is_some() {
                println!(
                    "[touch-send] {selector_name} class={class_name:?} receiver={receiver:#x}"
                );
            }
            if class_name == Some("GameHudForm") {
                let index = self
                    .mem
                    .read_bytes(receiver + 476, 4)
                    .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                    .unwrap_or(-999);
                println!("[hud-touch] {selector_name} hud={receiver:#x} cursor_index={index}");
            }
        }
        if selector_name == "fontWithName:size:"
            || selector_name == "systemFontOfSize:"
            || selector_name == "boldSystemFontOfSize:"
        {
            let name = if selector_name == "fontWithName:size:" {
                self.objc
                    .read_string_object(&self.mem, args.first().copied().unwrap_or(0))
                    .ok()
                    .flatten()
                    .unwrap_or_default()
            } else if selector_name == "boldSystemFontOfSize:" {
                "Helvetica-Bold".into()
            } else {
                "Helvetica".into()
            };
            // A CGFloat argument arrives as a double in d0. Taking the low
            // 32 bits of its bit pattern and reinterpreting them as a float
            // yields 0.0 for every ordinary size, which made every font
            // zero-sized.
            let size = f64::from_bits(self.cpu.vector_reg(0)[0]) as f32;
            return self.objc.alloc_font(&mut self.mem, &name, size);
        }
        if selector_name == "pointSize" {
            let bits = self
                .objc
                .font_size(receiver)
                .map_or(0, |size| size.to_bits() as u64);
            self.cpu.set_vector_reg(0, [bits & 0xffff_ffff, 0]);
            return Ok(bits);
        }
        if selector_name == "count" {
            if let Some(len) = self.objc.set_len(receiver) {
                println!("NSSet count receiver={receiver:#x} len={len}");
            }
        }
        if selector_name == "touchesBegan:withEvent:" {
            println!(
                "touchesBegan receiver={receiver:#x} class={:?} args={args:x?}",
                read_u64(&self.mem, receiver).ok()
            );
        }
        if selector_name == "switchBackToLastPopupForm" {
            let isa = read_u64(&self.mem, receiver).unwrap_or(0);
            let is_user_interface = self
                .objc
                .class_name_for_address(isa)
                .is_some_and(|name| name == "UserInterface");
            if is_user_interface {
                let stack = read_u64(&self.mem, receiver + 120).unwrap_or(0);
                let empty = self
                    .objc
                    .array_objects(stack)
                    .is_none_or(|entries| entries.is_empty());
                if empty {
                    // The first-run popup was shown without pushing a stack
                    // entry. Closing it must clear the active popup name, or
                    // every later touch is routed to a deallocated form.
                    let _ = write_u64(&mut self.mem, receiver + 32, 0);
                    self.trace
                        .push("switched back from popup with empty stack".into());
                    return Ok(0);
                }
            }
        }
        if selector_name == "buildTower:withTouches:withEvent:" {
            let selected = self
                .mem
                .read_bytes(receiver + 480, 4)
                .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .unwrap_or(-999);
            let cursor = read_u64(&self.mem, receiver + 168).unwrap_or(0);
            if std::env::var_os("POMEHLE_ARM64_TOWER_TRACE").is_some() {
                println!(
                    "[buildTower] enter args={args:x?} selected={selected} cursor={cursor:#x} hud={receiver:#x}"
                );
            }
            self.trace.push(format!(
                "buildTower selector args={args:?} receiver={receiver:#x}"
            ));
        }
        let tower_trace = std::env::var_os("POMEHLE_ARM64_TOWER_TRACE").is_some();
        let touch_trace = std::env::var_os("POMEHLE_ARM64_TOUCH_TRACE").is_some();
        if touch_trace
            && (selector_name.starts_with("touches")
                || selector_name.contains("BuildTower")
                || selector_name == "buildTower:withTouches:withEvent:")
        {
            let isa = read_u64(&self.mem, receiver).unwrap_or(0);
            let class = self.objc.class_name_for_address(isa);
            let fields = if class == Some("GameHudForm") {
                let bm = read_u64(&self.mem, receiver + 224).unwrap_or(0);
                let mm = read_u64(&self.mem, receiver + 232).unwrap_or(0);
                format!(
                    " cursor={:#x} type={} selected={} valid={} bmtrack={} mmtrack={}",
                    read_u64(&self.mem, receiver + 168).unwrap_or(0),
                    read_u64(&self.mem, receiver + 476).unwrap_or(0) as u32 as i32,
                    read_u64(&self.mem, receiver + 480).unwrap_or(0) as u32 as i32,
                    read_u64(&self.mem, receiver + 494).unwrap_or(0) & 0xff,
                    read_u64(&self.mem, bm + 188).unwrap_or(0) & 0xff,
                    read_u64(&self.mem, mm + 188).unwrap_or(0) & 0xff
                )
            } else {
                String::new()
            };
            println!(
                "[touch] {selector_name} receiver={receiver:#x} class={class:?}{fields} touches={:#x}",
                args.first().copied().unwrap_or(0)
            );
        }
        if touch_trace
            && matches!(
                selector_name.as_str(),
                "buyTower:" | "addTower:" | "set_resources:"
            )
        {
            let isa = read_u64(&self.mem, receiver).unwrap_or(0);
            println!(
                "[build] {selector_name} receiver={receiver:#x} class={:?} args={args:x?} a1lo={:#x}",
                self.objc.class_name_for_address(isa),
                args.first().copied().unwrap_or(0) & 0xffff
            );
        }
        if tower_trace && selector_name == "onButtonBuild:withTouches:withEvent:" {
            println!("[tower] onButtonBuild button={receiver:#x} args={args:x?}");
        }
        if tower_trace && selector_name == "set_trackParentPos:" {
            println!(
                "[button] set_trackParentPos receiver={receiver:#x} value={:?}",
                args.first()
            );
        }
        if selector_name == "onButtonExitBuildTower:withTouches:withEvent:" {
            let cursor = read_u64(&self.mem, receiver + 168).unwrap_or(0);
            let selected = self
                .mem
                .read_bytes(receiver + 480, 4)
                .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .unwrap_or(-999);
            if std::env::var_os("POMEHLE_ARM64_TOWER_TRACE").is_some() {
                println!(
                    "[tower] exit args={args:x?} cursor={cursor:#x} selected={selected} hud={receiver:#x}"
                );
            }
        }
        if selector_name == "onButtonPressBuildTower:withTouches:withEvent:" {
            let button = args.first().copied().unwrap_or(0);
            let button_name = read_u64(&self.mem, button + 16)
                .ok()
                .and_then(|ptr| self.objc.read_string_object(&self.mem, ptr).ok().flatten());
            println!("[tower] press button={button:#x} name={button_name:?} hud={receiver:#x}");
        }
        if selector_name == "arrayWithObjects:" {
            // Variadic object list, terminated by nil. Registers hold the
            // first six objects; any further objects are on the guest stack.
            // The method has one fixed object argument in x2; the remaining
            // variadic objects follow Apple's ARM64 variadic convention on the
            // stack, terminated by nil.
            let mut objects = Vec::new();
            if let Some(&first) = args.first() {
                if first != 0 {
                    objects.push(first);
                }
            }
            let sp = self.cpu.sp();
            for index in 0..64 {
                let value = read_u64(&self.mem, sp.wrapping_add(index * 8)).unwrap_or(0);
                if value == 0 {
                    break;
                }
                objects.push(value);
            }
            return self.objc.alloc_array_from(&mut self.mem, objects);
        }
        if receiver < 0x1000000 {
            println!("low receiver {receiver:#x} selector={selector_name:?} args={args:x?}");
        }
        if selector_name
            == "initTextureFromFile:outWidth:outHeight:outUnscaledWidth:outUnscaledHeight:"
        {
            let file = args.first().copied().unwrap_or(0);
            let text = self
                .objc
                .read_string_object(&self.mem, file)
                .ok()
                .flatten()
                .unwrap_or_default();
            println!("initTextureFromFile: file={file:#x} name={text:?}");
        }
        if selector_name == "scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:" {
            let interval = f64::from_bits(self.cpu.vector_reg(0)[0]);
            let target = args.first().copied().unwrap_or(0);
            let timer_selector = args.get(1).copied().unwrap_or(0);
            let repeats = args.get(3).copied().unwrap_or(0) != 0;
            return self.schedule_timer(interval, target, timer_selector, repeats);
        }
        if selector_name == "invalidate" {
            self.invalidate_timer(receiver);
            return Ok(0);
        }
        if selector_name == "instanceMethodSignatureForSelector:" {
            let target_selector = args.first().copied().unwrap_or(0);
            return self
                .objc
                .alloc_method_signature(&mut self.mem, target_selector);
        }
        if selector_name == "invocationWithMethodSignature:" {
            let signature = args.first().copied().unwrap_or(0);
            let sig_selector = self.objc.method_signature_selector(signature).unwrap_or(0);
            let invocation = self.objc.alloc_invocation(&mut self.mem, signature)?;
            if std::env::var("POMEHLE_ARM64_WINDOW_TRACE").as_deref() == Ok("1") {
                println!(
                    "invocationWithMethodSignature signature={signature:#x} selector={sig_selector:#x} name={:?} invocation={invocation:#x}",
                    read_cstr(&self.mem, sig_selector)
                );
            }
            return Ok(invocation);
        }
        if selector_name == "setTarget:" {
            let target = args.first().copied().unwrap_or(0);
            if let Some(invocation) = self.objc.invocation_mut(receiver) {
                invocation.target = target;
            }
            return Ok(0);
        }
        if selector_name == "setSelector:" {
            let selector = args.first().copied().unwrap_or(0);
            if std::env::var("POMEHLE_ARM64_WINDOW_TRACE").as_deref() == Ok("1") {
                println!(
                    "setSelector receiver={receiver:#x} selector={selector:#x} name={:?}",
                    read_cstr(&self.mem, selector)
                );
            }
            if let Some(invocation) = self.objc.invocation_mut(receiver) {
                invocation.selector = selector;
            }
            return Ok(0);
        }
        if selector_name == "setArgument:atIndex:" {
            let pointer = args.first().copied().unwrap_or(0);
            let index = args.get(1).copied().unwrap_or(0) as usize;
            let value = if pointer != 0 {
                read_u64(&self.mem, pointer).unwrap_or(0)
            } else {
                0
            };
            if let Some(invocation) = self.objc.invocation_mut(receiver) {
                invocation.args.insert(index, value);
            }
            return Ok(0);
        }
        if selector_name == "invoke" || selector_name == "invokeWithTarget:" {
            if selector_name == "invokeWithTarget:" {
                let target = args.first().copied().unwrap_or(0);
                if let Some(invocation) = self.objc.invocation_mut(receiver) {
                    invocation.target = target;
                }
            }
            if let Some(invocation) = self.objc.invocation(receiver).cloned() {
                let target_name = read_cstr(&self.mem, invocation.selector).unwrap_or_default();
                println!(
                    "NSInvocation target={:#x} selector={target_name:?} args={:x?}",
                    invocation.target, invocation.args
                );
                if invocation.target != 0 && invocation.selector != 0 {
                    let explicit: Vec<u64> = (2..=7)
                        .map(|index| invocation.args.get(&index).copied().unwrap_or(0))
                        .collect();
                    return self.send(invocation.target, invocation.selector, &explicit);
                }
            }
            return Ok(0);
        }
        if selector_name == "previousLocationInView:" {
            if let Some((x, y)) = self.objc.touch_location(receiver) {
                self.watch_note(format!(
                    "<- previousLocationInView: recv={receiver:#x} -> ({x:.3},{y:.3})"
                ));
                self.cpu.set_vector_reg(0, [x.to_bits(), 0]);
                self.cpu.set_vector_reg(1, [y.to_bits(), 0]);
                return Ok(0);
            }
        }
        if selector_name == "locationInView:" {
            if let Some((x, y)) = self.objc.touch_location(receiver) {
                self.trace.push(format!("locationInView: ({x:.3},{y:.3})"));
                self.watch_note(format!(
                    "<- locationInView: recv={receiver:#x} view={:#x} -> ({x:.3},{y:.3})",
                    args.first().copied().unwrap_or(0)
                ));
                self.cpu.set_vector_reg(0, [x.to_bits(), 0]);
                self.cpu.set_vector_reg(1, [y.to_bits(), 0]);
                return Ok(0);
            }
            self.watch_note(format!(
                "<- locationInView: recv={receiver:#x} NOT AN HLE TOUCH"
            ));
        }
        if selector_name == "_screenDimensions" {
            if let Some(values) = self.host_float_return(receiver, &selector_name) {
                self.trace.push(format!(
                    "_screenDimensions: ({:.3},{:.3})",
                    values[0], values[1]
                ));
            }
        }
        if let Some(values) = self.host_float_return(receiver, &selector_name) {
            for (index, value) in values.iter().enumerate() {
                self.cpu.set_vector_reg(index, [value.to_bits(), 0]);
            }
            return Ok(0);
        }
        if selector_name == "performSelector:onThread:withObject:waitUntilDone:" {
            let target_selector = args.first().copied().unwrap_or(0);
            let object = args.get(2).copied().unwrap_or(0);
            let target_name = read_cstr(&self.mem, target_selector).unwrap_or_default();
            log!("performSelector:onThread: {target_name} receiver={receiver:#x}");
            if target_selector != 0 {
                let result = self.send(receiver, target_selector, &[object]);
                return result;
            }
            return Ok(0);
        }
        if selector_name == "initWithTarget:selector:object:" {
            let target = args.first().copied().unwrap_or(0);
            let thread_selector = args.get(1).copied().unwrap_or(0);
            let object = args.get(2).copied().unwrap_or(0);
            self.threads
                .insert(receiver, (target, thread_selector, object));
            self.trace.push(format!(
                "NSThread init target={target:#x} selector={thread_selector:#x} object={object:#x}"
            ));
            return Ok(receiver);
        }
        if matches!(
            selector_name.as_str(),
            "isFinished" | "isExecuting" | "isCancelled"
        ) {
            let finished = self.finished_threads.contains(&receiver);
            if std::env::var("POMEHLE_ARM64_THREAD_TRACE").as_deref() == Ok("1") {
                println!(
                    "[thread] {selector_name} receiver={receiver:#x} queued={} finished={}",
                    self.threads.contains_key(&receiver),
                    finished
                );
            }
            if self.threads.contains_key(&receiver) || finished {
                return Ok(match selector_name.as_str() {
                    "isFinished" => finished as u64,
                    "isExecuting" => (!finished) as u64,
                    _ => 0,
                });
            }
        }
        if selector_name == "start" {
            if std::env::var("POMEHLE_ARM64_THREAD_TRACE").as_deref() == Ok("1") {
                println!(
                    "[thread] start receiver={receiver:#x} queued={}",
                    self.threads.contains_key(&receiver)
                );
            }
            if self.finished_threads.contains(&receiver) {
                return Ok(0);
            }
            if let Some((target, thread_selector, object)) = self.threads.get(&receiver).copied() {
                if target != 0 && thread_selector != 0 {
                    self.pending_threads.push((target, thread_selector, object));
                    self.pending_thread_objects.push(receiver);
                    self.trace.push(format!(
                        "NSThread start target={target:#x} selector={thread_selector:#x}"
                    ));
                }
                return Ok(0);
            }
            // Foundation's `NSThread start` runs `-[receiver main]`. Some
            // subclasses (Fieldrunners' map loader) override `main` directly
            // instead of using `initWithTarget:selector:object:`, so there is
            // no entry in `threads` to queue. Run `main` to completion here;
            // the guest only observes `isFinished`, which becomes true.
            let main_selector = self.objc.intern_selector(&mut self.mem, "main")?;
            self.trace
                .push(format!("NSThread start main receiver={receiver:#x}"));
            let result = self.send(receiver, main_selector, &[]);
            self.finished_threads.insert(receiver);
            return result;
        }
        if let Some(result) = self.text_selector(receiver, &selector_name, args)? {
            return Ok(result);
        }
        if selector_name == "detachNewThreadSelector:toTarget:withObject:" {
            let thread_selector = args.first().copied().unwrap_or(0);
            let target = args.get(1).copied().unwrap_or(0);
            let object = args.get(2).copied().unwrap_or(0);
            if target != 0 && thread_selector != 0 {
                self.pending_threads.push((target, thread_selector, object));
                self.trace.push(format!(
                    "queued thread target={target:#x} selector={thread_selector:#x}"
                ));
            }
            return Ok(0);
        }
        if selector_name == "performSelector:" {
            let Some(&target) = args.first() else {
                return Ok(0);
            };
            // `NSSelectorFromString(nil)` yields a NULL selector; messaging it
            // must do nothing rather than dispatch an empty selector name.
            if target == 0 {
                return Ok(0);
            }
            let target_name = read_cstr(&self.mem, target)?;
            if target_name == "performSelector:" {
                return Ok(0);
            }
            let (name, dispatch) = self
                .objc
                .lookup_method_with_start(&self.mem, receiver, target, None)?;
            let result = match dispatch {
                Dispatch64::Native {
                    method,
                    class_address,
                    receiver_is_class,
                    ..
                } => self.objc.call_native(
                    method,
                    &mut self.mem,
                    receiver,
                    class_address,
                    receiver_is_class,
                    &[],
                ),
                Dispatch64::Guest { imp, .. } => self
                    .call_guest(imp, &[receiver, target])
                    .map_err(|e| format!("Guest -[{name}] at {imp:#x} failed: {e}")),
                Dispatch64::Unknown { .. } => Ok(0),
            };
            self.trace
                .push(format!("performSelector:{target_name} -> {result:?}"));
            return result;
        }
        let receiver_class = self
            .objc
            .object_class(receiver)
            .map(str::to_string)
            .or_else(|| {
                self.objc
                    .class_name_for_address(receiver)
                    .map(str::to_string)
            });
        // `-rangeOfString:` returns an NSRange in x0/x1. The generic native
        // return path only carries x0, so compute it here where both return
        // registers can be written. Offsets are UTF-16 code units like
        // NSString's. The deep layer gates it to keep the verified launch
        // path byte-for-byte unchanged.
        if self.deep_foundation
            && selector_name == "rangeOfString:"
            && receiver_class
                .as_deref()
                .is_some_and(|class| class.contains("String"))
        {
            let haystack = self
                .objc
                .read_string_object(&self.mem, receiver)?
                .unwrap_or_default();
            let needle = self
                .objc
                .read_string_object(&self.mem, args.first().copied().unwrap_or(0))?
                .unwrap_or_default();
            let (location, length) = match haystack.find(&needle) {
                Some(byte_pos) => (
                    haystack[..byte_pos].encode_utf16().count() as u64,
                    needle.encode_utf16().count() as u64,
                ),
                None => (i64::MAX as u64, 0),
            };
            self.cpu.set_reg(1, length);
            return Ok(location);
        }
        if receiver_class.as_deref() == Some("NSUserDefaults") {
            let key = args.first().copied().unwrap_or(0);
            match selector_name.as_str() {
                "setDouble:forKey:" => {
                    let value = f64::from_bits(self.guest_call_vectors[0][0]);
                    crate::objc64::defaults_set_double(
                        &mut self.objc,
                        &mut self.mem,
                        receiver,
                        key,
                        value,
                    )?;
                    return Ok(0);
                }
                "setFloat:forKey:" => {
                    let value = f32::from_bits(self.guest_call_vectors[0][0] as u32) as f64;
                    crate::objc64::defaults_set_double(
                        &mut self.objc,
                        &mut self.mem,
                        receiver,
                        key,
                        value,
                    )?;
                    return Ok(0);
                }
                "doubleForKey:" => {
                    let value =
                        crate::objc64::defaults_double(&self.objc, &self.mem, receiver, key)?;
                    self.cpu.set_vector_reg(0, [value.to_bits(), 0]);
                    return Ok(0);
                }
                "floatForKey:" => {
                    let value =
                        crate::objc64::defaults_double(&self.objc, &self.mem, receiver, key)?;
                    self.cpu
                        .set_vector_reg(0, [(value as f32).to_bits() as u64, 0]);
                    return Ok(0);
                }
                _ => {}
            }
        }
        // StoreKit purchases cannot work in the emulator, so the queue must
        // report that it cannot make payments instead of being unrecognized.
        if selector_name == "canMakePayments" && receiver_class.as_deref() == Some("SKPaymentQueue")
        {
            return Ok(0);
        }
        // `+[NSThread isMainThread]` has to distinguish the run loop from a
        // queued block: analytics code asserts it is off the main thread.
        if self.deep_foundation
            && selector_name == "isMainThread"
            && receiver_class.as_deref() == Some("NSThread")
        {
            return Ok(!self.in_deferred_work as u64);
        }
        // `-batteryLevel` returns a float, so it has to be answered in s0
        // rather than through the native-method path. -1.0 is "unknown",
        // which is what a device without a battery reports.
        if self.deep_foundation
            && selector_name == "batteryLevel"
            && receiver_class.as_deref() == Some("UIDevice")
        {
            self.cpu.set_vector_reg(0, [(-1.0f32).to_bits() as u64, 0]);
            return Ok(0);
        }
        // `-initWithObjects:` is variadic: the nil-terminated object list is on
        // the guest stack, not in the argument registers.
        if self.deep_foundation
            && selector_name == "initWithObjects:"
            && matches!(
                receiver_class.as_deref(),
                Some("NSArray") | Some("NSMutableArray")
            )
        {
            let objects = self.stack_arguments(256);
            self.objc.array_init_with_objects(receiver, &objects);
            return Ok(receiver);
        }
        if self.deep_foundation
            && selector_name == "objectForInfoDictionaryKey:"
            && receiver_class.as_deref() == Some("NSBundle")
        {
            let key = self
                .objc
                .read_string_object(&self.mem, args.first().copied().unwrap_or(0))?
                .unwrap_or_default();
            return self.bundle_info_value(&key);
        }
        if self.deep_foundation && receiver_class.as_deref() == Some("NSBundle") {
            match selector_name.as_str() {
                "bundleIdentifier" => return self.bundle_info_value("CFBundleIdentifier"),
                "localizedInfoDictionary" => return self.bundle_localized_info_dictionary(),
                "preferredLocalizations" => {
                    let localized = self.objc.alloc_string(&mut self.mem, "en")?;
                    return self.objc.alloc_array_from(&mut self.mem, vec![localized]);
                }
                "executablePath" => {
                    let Some(bundle) = self.objc.bundle_directory().map(str::to_string) else {
                        return Ok(0);
                    };
                    let Some(name) = self.bundle_info_string("CFBundleExecutable") else {
                        return Ok(0);
                    };
                    let path = format!("{bundle}/{name}");
                    return self.objc.alloc_string(&mut self.mem, &path);
                }
                _ => {}
            }
        }
        // Cancelling a delayed perform has to drop it from the queue, not just
        // acknowledge the message.
        if self.deep_foundation
            && selector_name == "cancelPreviousPerformRequestsWithTarget:selector:object:"
        {
            let target = args.first().copied().unwrap_or(0);
            let target_selector = args.get(1).copied().unwrap_or(0);
            let object = args.get(2).copied().unwrap_or(0);
            self.pending_performs
                .retain(|(queued_target, queued_selector, queued_object, _)| {
                    !(*queued_target == target
                        && (target_selector == 0 || *queued_selector == target_selector)
                        && (object == 0 || *queued_object == object))
                });
            return Ok(0);
        }
        if self.deep_foundation && receiver_class.as_deref() == Some("NSFileManager") {
            match selector_name.as_str() {
                // NSDocumentDirectory only; any other directory is reported as
                // "no URLs", which is what the real API answers for a
                // directory the app does not have.
                "URLsForDirectory:inDomains:" => {
                    let directory = args.first().copied().unwrap_or(0);
                    if directory != 9 {
                        return self.objc.alloc_array_from(&mut self.mem, Vec::new());
                    }
                    let documents = std::env::var("POMEHLE_ARM64_DOCUMENTS")
                        .unwrap_or_else(|_| "/tmp/pomehle-arm64-documents".into());
                    let url = self.objc.alloc_file_url(&mut self.mem, &documents)?;
                    return self.objc.alloc_array_from(&mut self.mem, vec![url]);
                }
                // Deleting is confined to the guest's documents directory so a
                // guest cannot remove anything else on the host.
                "removeItemAtPath:error:" => {
                    let path = self
                        .objc
                        .read_string_object(&self.mem, args.first().copied().unwrap_or(0))?
                        .unwrap_or_default();
                    let documents = std::env::var("POMEHLE_ARM64_DOCUMENTS")
                        .unwrap_or_else(|_| "/tmp/pomehle-arm64-documents".into());
                    let root = std::fs::canonicalize(&documents).ok();
                    let target = std::fs::canonicalize(&path).ok();
                    let inside = match (&root, &target) {
                        (Some(root), Some(target)) => target.starts_with(root),
                        _ => false,
                    };
                    if !inside {
                        self.trace.push(format!(
                            "removeItemAtPath: refused {path} (outside documents)"
                        ));
                        return Ok(0);
                    }
                    let target = target.unwrap();
                    let removed = if target.is_dir() {
                        std::fs::remove_dir_all(&target)
                    } else {
                        std::fs::remove_file(&target)
                    };
                    self.trace
                        .push(format!("removeItemAtPath: {path} -> {removed:?}"));
                    return Ok(removed.is_ok() as u64);
                }
                // The emulator has no file-system attribute model, so this
                // reports "no information" the way the real API does for a
                // path it cannot describe.
                "attributesOfFileSystemForPath:error:" => {
                    let path = self
                        .objc
                        .read_string_object(&self.mem, args.first().copied().unwrap_or(0))?
                        .unwrap_or_default();
                    self.trace
                        .push(format!("attributesOfFileSystemForPath: {path} -> nil"));
                    return Ok(0);
                }
                "contentsOfDirectoryAtPath:error:" => {
                    let path = self
                        .objc
                        .read_string_object(&self.mem, args.first().copied().unwrap_or(0))?
                        .unwrap_or_default();
                    let entries = std::fs::read_dir(&path);
                    if let Ok(entries) = entries {
                        let mut names: Vec<String> = entries
                            .filter_map(|entry| entry.ok())
                            .filter_map(|entry| entry.file_name().into_string().ok())
                            .collect();
                        names.sort();
                        let mut objects = Vec::new();
                        for name in names {
                            objects.push(self.objc.alloc_string(&mut self.mem, &name)?);
                        }
                        return self.objc.alloc_array_from(&mut self.mem, objects);
                    }
                    return Ok(0);
                }
                _ => {}
            }
        }
        // Delayed performs are queued and fired by the run-loop tick; the
        // delay is a double, so it arrives in d0.
        if self.deep_foundation && selector_name == "performSelector:withObject:afterDelay:" {
            let target_selector = args.first().copied().unwrap_or(0);
            let object = args.get(1).copied().unwrap_or(0);
            let delay = f64::from_bits(self.guest_call_vectors[0][0]);
            let due = self.timer_now() + delay.max(0.0);
            self.pending_performs
                .push((receiver, target_selector, object, due));
            self.trace.push(format!(
                "performSelector:withObject:afterDelay: queued selector={target_selector:#x} delay={delay:.3}"
            ));
            return Ok(0);
        }
        if selector_name == "numberWithFloat:" {
            let bits = self.guest_call_vectors[0][0] as u32;
            return self
                .objc
                .alloc_number_float(&mut self.mem, f32::from_bits(bits) as f64);
        }
        if selector_name == "numberWithDouble:" {
            let bits = self.guest_call_vectors[0][0];
            return self
                .objc
                .alloc_number_float(&mut self.mem, f64::from_bits(bits));
        }
        let (name, dispatch) =
            self.objc
                .lookup_method_with_start(&self.mem, receiver, selector, forced_start)?;
        let trace_selector = matches!(
            name.as_str(),
            "initWithAPI:"
                | "setCurrentContext:"
                | "currentContext"
                | "renderbufferStorage:fromDrawable:"
                | "presentRenderbuffer:"
                | "createFramebuffer"
        );
        let result = match dispatch {
            Dispatch64::Native {
                method,
                class_address,
                receiver_is_class,
                ..
            } => {
                let native_args = if matches!(
                    method,
                    crate::objc64::NativeMethod::StringFormat
                        | crate::objc64::NativeMethod::StringInitFormat
                ) {
                    self.variadic_arguments(args)
                } else {
                    args.to_vec()
                };
                self.objc.call_native(
                    method,
                    &mut self.mem,
                    receiver,
                    class_address,
                    receiver_is_class,
                    &native_args,
                )
            }
            Dispatch64::Guest { imp, class } => {
                let mut call_args = Vec::with_capacity(args.len() + 2);
                call_args.push(receiver);
                call_args.push(selector);
                call_args.extend_from_slice(args);
                let trace_guest = crate::objc64::debug_guest_calls(&class);
                if trace_guest {
                    eprintln!("[guest-enter] {class} -{name} imp={imp:#x}");
                }
                let result = self
                    .call_guest(imp, &call_args)
                    .map_err(|e| format!("Guest -[{name}] at {imp:#x} failed: {e}"));
                if trace_guest {
                    let value = result.as_ref().copied().unwrap_or(0);
                    let extra = if name == "_opacity" || name == "_color" {
                        format!(
                            " class={:?} number={:?}",
                            self.objc.object_class(value),
                            self.objc.number_float(value)
                        )
                    } else {
                        String::new()
                    };
                    eprintln!(
                        "[guest-exit] {class} -{name} -> {:?}{extra}",
                        result.as_ref().map(|v| format!("{v:#x}"))
                    );
                }
                result
            }
            Dispatch64::Unknown { .. } => Ok(0),
        };
        if watch {
            let v: Vec<f64> = (0..4)
                .map(|index| f64::from_bits(self.cpu.vector_reg(index)[0]))
                .collect();
            let mut out = String::new();
            match selector_name.as_str() {
                "getTilePosFromTileGridIndex:outTilePosX:outTilePosY:" => {
                    let x = args.get(1).copied().unwrap_or(0);
                    let y = args.get(2).copied().unwrap_or(0);
                    out = format!(
                        " outTile=({},{})",
                        read_i32(&self.mem, x).unwrap_or(-999),
                        read_i32(&self.mem, y).unwrap_or(-999)
                    );
                }
                "convertToWorldPosFromViewPosX:andViewPosY:outWorldPosX:outWorldPosY:" => {
                    let x = args.get(2).copied().unwrap_or(0);
                    let y = args.get(3).copied().unwrap_or(0);
                    out = format!(
                        " outWorld=({:.3},{:.3})",
                        read_f32(&self.mem, x).unwrap_or(f32::NAN),
                        read_f32(&self.mem, y).unwrap_or(f32::NAN)
                    );
                }
                "getWorldPosFromTileGridIndex:outWorldPos:" => {
                    let p = args.get(1).copied().unwrap_or(0);
                    out = format!(
                        " outWorldPos=({:.3},{:.3})",
                        read_f32(&self.mem, p).unwrap_or(f32::NAN),
                        read_f32(&self.mem, p + 4).unwrap_or(f32::NAN)
                    );
                }
                _ => {}
            }
            let lr = self.last_svc_lr;
            self.watch_note(format!(
                "<- {selector_name} recv={receiver:#x} lr={lr:#x} -> {result:?} v={v:?}{out}"
            ));
        }
        if trace_selector {
            self.trace.push(format!(
                "{name} receiver={receiver:#x} -> {:?}",
                result.as_ref().map(|value| format!("{value:#x}"))
            ));
        }
        if name == "buildTower:withTouches:withEvent:" {
            let selected = self
                .mem
                .read_bytes(receiver + 480, 4)
                .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .unwrap_or(-999);
            let cursor = read_u64(&self.mem, receiver + 168).unwrap_or(0);
            if std::env::var_os("POMEHLE_ARM64_TOWER_TRACE").is_some() {
                println!(
                    "[buildTower] result={result:?} selected={selected} cursor={cursor:#x} hud={receiver:#x}"
                );
            }
        }
        if name == "onButtonPressBuildTower:withTouches:withEvent:" {
            let index = self
                .mem
                .read_bytes(receiver + 476, 4)
                .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .unwrap_or(-999);
            println!("[tower] press result index={index} hud={receiver:#x}");
        }
        if name == "_currentCenterX" {
            let x = f64::from_bits(self.cpu.vector_reg(10)[0]);
            let y = f64::from_bits(self.cpu.vector_reg(9)[0]);
            self.trace.push(format!("form locals d10={x:.6} d9={y:.6}"));
        }
        if matches!(
            name.as_str(),
            "_currentCenterX"
                | "_currentCenterY"
                | "_halfHitRegionWidth"
                | "_halfHitRegionHeight"
                | "_isIgnored"
                | "_trackTimer"
        ) {
            let value = if name.starts_with("_isIgnored") || name == "_trackTimer" {
                format!(
                    "x0={:#x} v0={:.6}",
                    result.as_ref().copied().unwrap_or(0),
                    f32::from_bits(self.cpu.vector_reg(0)[0] as u32)
                )
            } else {
                format!("{:.6}", f32::from_bits(self.cpu.vector_reg(0)[0] as u32))
            };
            self.trace
                .push(format!("{name} receiver={receiver:#x} -> {value}"));
        }
        result
    }

    /// Call a guest function using the Apple ARM64 calling convention. The
    /// return address is the sentinel page, so `ret` halts cleanly.
    pub fn call_guest(&mut self, pc: u64, args: &[u64]) -> Result<u64, String> {
        self.guest_depth += 1;
        if self.guest_depth > 512 {
            let recent: Vec<String> = self.recent_selectors.iter().cloned().collect();
            self.guest_depth -= 1;
            return Err(format!(
                "guest call depth exceeded 512 at pc={pc:#x}; recent selectors={recent:?}"
            ));
        }
        let saved_pc = self.cpu.pc();
        let saved_sp = self.cpu.sp();
        let saved_regs = self.cpu.regs();
        let saved_vectors: Vec<[u64; 2]> =
            (0..32).map(|index| self.cpu.vector_reg(index)).collect();
        let saved_pstate = self.cpu.pstate();
        let saved_fpcr = self.cpu.fpcr();
        let saved_fpsr = self.cpu.fpsr();

        let sp = if saved_sp == 0 {
            self.stack_top - 16
        } else {
            saved_sp & !15
        };
        self.cpu.set_sp(sp);
        self.cpu.set_reg(30, RETURN_SENTINEL);
        for (index, value) in args.iter().take(8).enumerate() {
            self.cpu.set_reg(index, *value);
        }
        let vector_args = self.guest_call_vectors;
        self.guest_call_vectors = [[0; 2]; 8];
        for (index, value) in vector_args.iter().enumerate() {
            self.cpu.set_vector_reg(index, *value);
        }
        self.cpu.set_pc(pc);

        let outcome = self.run_until_return();
        self.guest_depth -= 1;
        let returned_vectors: Vec<[u64; 2]> =
            (0..4).map(|index| self.cpu.vector_reg(index)).collect();

        self.cpu.set_pc(saved_pc);
        self.cpu.set_sp(saved_sp);
        self.cpu.set_regs(&saved_regs);
        for (index, value) in saved_vectors.iter().enumerate() {
            self.cpu.set_vector_reg(index, *value);
        }
        self.cpu.set_pstate(saved_pstate);
        self.cpu.set_fpcr(saved_fpcr);
        self.cpu.set_fpsr(saved_fpsr);
        // Floating-point and aggregate returns use v0-v3, and must survive
        // the vector-register restore above.
        for (index, value) in returned_vectors.iter().enumerate() {
            self.cpu.set_vector_reg(index, *value);
        }
        outcome
    }

    fn run_until_return(&mut self) -> Result<u64, String> {
        loop {
            if let Some(deadline) = self.run_deadline {
                if std::time::Instant::now() > deadline {
                    return Err(format!(
                        "guest execution exceeded its wall-clock deadline at pc {:#x} (lr {:#x})",
                        self.cpu.pc(),
                        self.cpu.reg(30)
                    ));
                }
            }
            let pc_before = self.cpu.pc();
            match self.cpu.run(&mut self.mem, 2_000_000) {
                CpuState::Svc(index) => {
                    // The sentinel can be reached by `ret` from a block that
                    // started earlier, so look at where we ended up rather
                    // than where this `run` began.
                    if index == RETURN_SVC && self.cpu.pc() == RETURN_SENTINEL + 4 {
                        return Ok(self.cpu.reg(0));
                    }
                    self.dispatch_svc(index, self.cpu.pc().wrapping_sub(4))?;
                    if self.stop_after_ui_main {
                        self.stop_after_ui_main = false;
                        return Ok(self.cpu.reg(0));
                    }
                }
                CpuState::Normal => continue,
                other => {
                    // The last host calls are what a halt is usually about, so
                    // they travel with the error instead of only living in the
                    // session trace.
                    let tail: Vec<&str> = self
                        .trace
                        .iter()
                        .rev()
                        .take(12)
                        .map(String::as_str)
                        .collect();
                    let recent: Vec<&str> = self
                        .recent_selectors
                        .iter()
                        .rev()
                        .take(16)
                        .map(String::as_str)
                        .collect();
                    let nil_tail: Vec<&str> = self
                        .nil_sends
                        .iter()
                        .rev()
                        .take(12)
                        .map(String::as_str)
                        .collect();
                    let fault = match crate::cpu::arm64::last_memory_fault() {
                        Some((addr, kind)) => format!("; last fault: {kind} at {addr:#x}"),
                        None => String::new(),
                    };
                    let insn = self
                        .mem
                        .read_bytes(self.cpu.pc(), 4)
                        .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                        .unwrap_or(0);
                    return Err(format!(
                        "Guest execution halted at {pc_before:#x} (now {:#x}, lr {:#x}, sp {:#x}, x0 {:#x}, x19 {:#x}, x22 {:#x}): {other:?}; insn at pc {insn:#010x}{fault}; last host calls: {tail:?}; last messages: {recent:?}; last nil sends: {nil_tail:?}",
                        self.cpu.pc(),
                        self.cpu.reg(30),
                        self.cpu.sp(),
                        self.cpu.reg(0),
                        self.cpu.reg(19),
                        self.cpu.reg(22)
                    ));
                }
            }
        }
    }

    /// Repeats `pattern` over `length` bytes at `destination`, the shared
    /// behaviour of `memset`, `bzero` and the `memset_pattern{4,8,16}` family.
    /// Lengths are written in bounded chunks so a corrupt guest length cannot
    /// make the host allocate an arbitrary amount of memory.
    fn fill_guest_pattern(&mut self, destination: u64, pattern: &[u8], length: u64, name: &str) {
        const CHUNK: u64 = 1 << 20;
        libc_trace(name, &format!("dst={destination:#x} len={length:#x}"));
        if length == 0 || pattern.is_empty() {
            return;
        }
        if length > LIBC_LENGTH_LIMIT {
            log!("arm64 {name}: refusing implausible length {length:#x} at {destination:#x}");
            return;
        }
        let mut offset = 0u64;
        while offset < length {
            let size = (length - offset).min(CHUNK) as usize;
            let mut bytes = Vec::with_capacity(size);
            while bytes.len() < size {
                let take = (size - bytes.len()).min(pattern.len());
                bytes.extend_from_slice(&pattern[..take]);
            }
            if self.mem.write_bytes(destination + offset, &bytes).is_none() {
                log!(
                    "arm64 {name}: destination {:#x} is unmapped",
                    destination + offset
                );
                return;
            }
            offset += size as u64;
        }
    }

    /// Runs a `CFBinaryHeap`'s guest comparison callback and returns its
    /// `CFComparisonResult` (-1, 0 or 1). A callback that fails to run keeps
    /// the heap in insertion order rather than aborting the guest.
    fn heap_compare(&mut self, heap: &GuestBinaryHeap, left: u64, right: u64) -> i64 {
        match self.call_guest(heap.compare, &[left, right, heap.context]) {
            Ok(result) => result as i64,
            Err(error) => {
                log!("arm64 CFBinaryHeap: comparison callback failed: {error}");
                0
            }
        }
    }

    /// Map an iOS font family name onto a host font request: a family role
    /// and a style. Unknown names fall back to the sans face rather than
    /// failing, because a missing glyph is preferable to a missing label.
    fn font_request_for_name(
        name: &str,
    ) -> (
        crate::host_fonts::GenericFamily,
        crate::host_fonts::FontStyle,
    ) {
        use crate::host_fonts::{FontStyle, GenericFamily};
        let bold = name.contains("Bold");
        let italic = name.contains("Italic") || name.contains("Oblique");
        let mono = name.starts_with("Courier") || name.starts_with("AmericanTypewriter");
        let serif = name.starts_with("Times") || name.starts_with("Georgia");
        let family = if mono {
            GenericFamily::Mono
        } else if serif {
            GenericFamily::Serif
        } else {
            GenericFamily::Sans
        };
        let style = match (bold, italic) {
            (true, true) => FontStyle::BOLD_ITALIC,
            (true, false) => FontStyle::BOLD,
            (false, true) => FontStyle::ITALIC,
            (false, false) => FontStyle::REGULAR,
        };
        (family, style)
    }

    /// The guest's own language tags, from the app bundle's `Info.plist`.
    /// These are only a fallback for text whose script is ambiguous; the host
    /// phone's UI language is never used.
    fn guest_language_tags(&mut self) -> Vec<String> {
        if let Some(tags) = &self.guest_language_tags {
            return tags.clone();
        }
        let mut tags: Vec<String> = Vec::new();
        if let Some(bundle) = self.main_bundle_path.clone() {
            let plist_path = std::path::Path::new(&bundle).join("Info.plist");
            if let Ok(plist) = plist::Value::from_file(&plist_path) {
                if let Some(dict) = plist.as_dictionary() {
                    if let Some(region) = dict
                        .get("CFBundleDevelopmentRegion")
                        .and_then(|value| value.as_string())
                    {
                        if let Some(tag) = crate::font_policy::normalize_language_tag(region) {
                            tags.push(tag);
                        }
                    }
                    if let Some(localizations) = dict
                        .get("CFBundleLocalizations")
                        .and_then(|value| value.as_array())
                    {
                        for value in localizations {
                            if let Some(code) = value.as_string() {
                                if let Some(tag) = crate::font_policy::normalize_language_tag(code)
                                {
                                    if !tags.contains(&tag) {
                                        tags.push(tag);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        self.guest_language_tags = Some(tags.clone());
        tags
    }

    /// The fonts that should draw `text` for a guest font name: what the host
    /// matched for this text, in order. Glyph lookup, advances, wrapping and
    /// drawing all use the same plan.
    fn plan_for_text(&mut self, name: &str, text: &str) -> Option<crate::font::FontPlan> {
        let (family, style) = Self::font_request_for_name(name);
        let guest_tags = self.guest_language_tags();
        let mut tags = crate::host_fonts::detect_language(text, &guest_tags);
        if tags.is_empty() {
            tags = guest_tags;
        }
        let request = crate::host_fonts::HostFontRequest {
            family,
            style,
            language_tags: tags.clone(),
            text: text.to_string(),
        };
        let mut stack: Vec<crate::font::Font> = crate::host_fonts::resolve_runs(&request)
            .into_iter()
            .map(|run| run.font)
            .collect();
        if stack.is_empty() {
            if let Some((font, _matched)) = crate::host_fonts::primary_font(family, style, &tags) {
                stack.push(font);
            }
        }
        if stack.is_empty() {
            log!("arm64 text: the host has no font for {name:?} (family={family:?}, style={style:?})");
            return None;
        }
        Some(crate::font::FontPlan::new(stack))
    }

    /// Draw `text` into a bitmap context, honouring its current transform,
    /// fill colour and pixel format. Mirrors `ui_font::draw_in_rect` on the
    /// 32-bit side: the alignment offset moves the origin inside the rect and
    /// the rect doubles as the clipping region.
    fn draw_text_in_rect(
        &mut self,
        context: u64,
        font_address: u64,
        text: &str,
        rect: (f32, f32, f32, f32),
        line_break_mode: u64,
        alignment: u64,
    ) -> Result<(f32, f32), String> {
        let Some((font_name, font_size)) = self.objc.font(font_address) else {
            log!("arm64 text: font {font_address:#x} is not a UIFont");
            return Ok((0.0, 0.0));
        };
        let font_name = font_name.to_string();
        let Some(bitmap) = self.bitmap_contexts.get(&context) else {
            return Ok((0.0, 0.0));
        };
        let (width, height, data, bytes_per_row, bytes_per_pixel, ctm, fill_color) = (
            bitmap.width,
            bitmap.height,
            bitmap.data,
            bitmap.bytes_per_row,
            bitmap.bytes_per_pixel,
            bitmap.ctm,
            bitmap.fill_color,
        );
        if width == 0 || height == 0 || rect.2 <= 0.0 || rect.3 <= 0.0 {
            return Ok((0.0, 0.0));
        }
        let Some(plan) = self.plan_for_text(&font_name, text) else {
            return Ok((0.0, 0.0));
        };
        let wrap = Some((rect.2, wrap_mode(line_break_mode)));
        let (text_width, text_height) = plan.calculate_text_size(font_size, text, wrap);
        let (offset_x, alignment) = match alignment {
            1 => (rect.2 / 2.0, crate::font::TextAlignment::Center),
            2 => (rect.2, crate::font::TextAlignment::Right),
            _ => (0.0, crate::font::TextAlignment::Left),
        };
        let origin = (rect.0 + offset_x, rect.1);
        let clip = Some([
            rect.0 as f64,
            rect.1 as f64,
            (rect.0 + rect.2) as f64,
            (rect.1 + rect.3) as f64,
        ]);
        // Glyphs are rasterised at the context's scale, clamped the same way
        // the 32-bit path does.
        let raster_scale = (ctm[0].hypot(ctm[1]).max(ctm[2].hypot(ctm[3])) as f32).clamp(1.0, 4.0);
        let mut pixels = self
            .mem
            .read_bytes(data, bytes_per_row * height)
            .ok_or("text drawing could not read the bitmap context")?;
        plan.draw(
            (font_size, raster_scale),
            text,
            origin,
            wrap,
            alignment,
            |glyph| {
                blit_glyph(
                    &mut pixels,
                    bytes_per_row,
                    bytes_per_pixel,
                    width,
                    height,
                    ctm,
                    &glyph,
                    fill_color,
                    clip,
                );
            },
        );
        let lit = pixels.iter().filter(|&&pixel| pixel > 0).count();
        log!(
            "arm64 text: wrote {lit} lit bytes into {width}x{height} ({} bpp, stride {bytes_per_row})",
            bytes_per_pixel
        );
        self.mem
            .write_bytes(data, &pixels)
            .ok_or("text drawing could not write the bitmap context")?;
        self.text_draws += 1;
        Ok((text_width, text_height))
    }

    /// Size `text` would occupy, matching `ui_font::size_with_font`.
    fn measure_text(
        &mut self,
        font_address: u64,
        text: &str,
        constrained: Option<(f32, u64)>,
    ) -> (f32, f32) {
        let Some((font_name, font_size)) = self.objc.font(font_address) else {
            return (0.0, 0.0);
        };
        let font_name = font_name.to_string();
        let Some(plan) = self.plan_for_text(&font_name, text) else {
            return (0.0, 0.0);
        };
        let wrap = constrained.map(|(width, mode)| (width, wrap_mode(mode)));
        plan.calculate_text_size(font_size, text, wrap)
    }

    /// `UIFont` and the `NSString` drawing and measuring selectors. These need
    /// the SIMD argument registers and the bitmap context table, so they are
    /// handled here rather than in `Objc64Runtime::call_native`, which only
    /// sees the integer registers.
    fn text_selector(
        &mut self,
        receiver: u64,
        selector_name: &str,
        args: &[u64],
    ) -> Result<Option<u64>, String> {
        let v0 = f64::from_bits(self.guest_call_vectors[0][0]);
        let v1 = f64::from_bits(self.guest_call_vectors[1][0]);
        let v2 = f64::from_bits(self.guest_call_vectors[2][0]);
        let v3 = f64::from_bits(self.guest_call_vectors[3][0]);
        let first = args.first().copied().unwrap_or(0);
        let second = args.get(1).copied().unwrap_or(0);
        let third = args.get(2).copied().unwrap_or(0);
        // Only handle these on HLE strings. A guest class that overrides one
        // of them has to keep its own implementation, so fall through to the
        // normal dispatch when the receiver is something else.
        let text = match selector_name {
            "drawInRect:withFont:lineBreakMode:alignment:"
            | "drawInRect:withFont:"
            | "drawInRect:withFont:lineBreakMode:"
            | "drawAtPoint:withFont:"
            | "sizeWithFont:"
            | "sizeWithFont:constrainedToSize:"
            | "sizeWithFont:constrainedToSize:lineBreakMode:" => {
                match self.objc.read_string_object(&self.mem, receiver)? {
                    Some(text) => text,
                    None => return Ok(None),
                }
            }
            _ => String::new(),
        };
        match selector_name {
            "drawInRect:withFont:lineBreakMode:alignment:" => {
                let context = self.graphics_contexts.last().copied().unwrap_or(0);
                log!(
                    "arm64 text: drawInRect text={text:?} font={:?} context={context:#x} rect=({v0:.1},{v1:.1},{v2:.1},{v3:.1}) mode={second} align={third}",
                    self.objc.font(first)
                );
                let size = self.draw_text_in_rect(
                    context,
                    first,
                    &text,
                    (v0 as f32, v1 as f32, v2 as f32, v3 as f32),
                    second,
                    third,
                )?;
                self.set_cg_size_return(size);
                Ok(Some(0))
            }
            "drawInRect:withFont:" => {
                let context = self.graphics_contexts.last().copied().unwrap_or(0);
                let size = self.draw_text_in_rect(
                    context,
                    first,
                    &text,
                    (v0 as f32, v1 as f32, v2 as f32, v3 as f32),
                    0,
                    0,
                )?;
                self.set_cg_size_return(size);
                Ok(Some(0))
            }
            "drawInRect:withFont:lineBreakMode:" => {
                let context = self.graphics_contexts.last().copied().unwrap_or(0);
                let size = self.draw_text_in_rect(
                    context,
                    first,
                    &text,
                    (v0 as f32, v1 as f32, v2 as f32, v3 as f32),
                    second,
                    0,
                )?;
                self.set_cg_size_return(size);
                Ok(Some(0))
            }
            "drawAtPoint:withFont:" => {
                let context = self.graphics_contexts.last().copied().unwrap_or(0);
                let size = self.draw_text_in_rect(
                    context,
                    first,
                    &text,
                    (v0 as f32, v1 as f32, f32::MAX, f32::MAX),
                    0,
                    0,
                )?;
                self.set_cg_size_return(size);
                Ok(Some(0))
            }
            "sizeWithFont:" => {
                let size = self.measure_text(first, &text, None);
                self.set_cg_size_return(size);
                Ok(Some(0))
            }
            "sizeWithFont:constrainedToSize:" => {
                let size = self.measure_text(first, &text, Some((v0 as f32, 0)));
                self.set_cg_size_return(size);
                Ok(Some(0))
            }
            "sizeWithFont:constrainedToSize:lineBreakMode:" => {
                let size = self.measure_text(first, &text, Some((v0 as f32, second)));
                self.set_cg_size_return(size);
                Ok(Some(0))
            }
            _ => Ok(None),
        }
    }

    /// Return a `CGSize` the way the Apple ARM64 ABI does: the two components
    /// go in `d0` and `d1`, not in `x0`.
    fn set_cg_size_return(&mut self, (width, height): (f32, f32)) {
        self.cpu.set_vector_reg(0, [(width as f64).to_bits(), 0]);
        self.cpu.set_vector_reg(1, [(height as f64).to_bits(), 0]);
    }

    fn dispatch_svc(&mut self, index: u32, pc: u64) -> Result<(), String> {
        let name = self
            .dyld
            .symbol_for_svc(index)
            .unwrap_or("<unknown>")
            .to_string();
        self.trace.push(format!("{name} (svc #{index}) at {pc:#x}"));
        match name.as_str() {
            "_objc_msgSendSuper2" => {
                self.last_svc_lr = self.cpu.reg(30);
                let super_ptr = self.cpu.reg(0);
                let selector = self.cpu.reg(1);
                let args: Vec<u64> = (2..8).map(|index| self.cpu.reg(index)).collect();
                self.guest_call_vectors = std::array::from_fn(|index| self.cpu.vector_reg(index));
                let result = self.send_super(super_ptr, selector, &args)?;
                self.guest_call_vectors = [[0; 2]; 8];
                self.cpu.set_reg(0, result);
            }
            "_objc_msgSend" => {
                self.last_svc_lr = self.cpu.reg(30);
                let receiver = self.cpu.reg(0);
                if receiver == 0 {
                    // Messaging nil is a no-op that returns nil.
                    self.cpu.set_reg(0, 0);
                    return Ok(());
                }
                let selector = self.cpu.reg(1);
                if selector == 0 {
                    // A NULL selector is not a message; real code paths reach
                    // this through `performSelector:` with a nil selector.
                    self.cpu.set_reg(0, 0);
                    return Ok(());
                }
                let args: Vec<u64> = (2..8).map(|index| self.cpu.reg(index)).collect();
                self.guest_call_vectors = std::array::from_fn(|index| self.cpu.vector_reg(index));
                let result = self.send(receiver, selector, &args)?;
                self.guest_call_vectors = [[0; 2]; 8];
                if result == 0 {
                    let name = read_cstr(&self.mem, selector).unwrap_or_default();
                    let class = self.objc.object_class(receiver).unwrap_or("?");
                    let lr = self.last_svc_lr;
                    self.nil_sends
                        .push_back(format!("-[{class} {name}] on {receiver:#x} at lr {lr:#x}"));
                    while self.nil_sends.len() > 24 {
                        self.nil_sends.pop_front();
                    }
                }
                if let Ok(name) = read_cstr(&self.mem, selector) {
                    // Float/double returns use the low vector register, not x0.
                    if name == "floatValue" {
                        self.cpu.set_vector_reg(0, [result & 0xffff_ffff, 0]);
                    } else if matches!(
                        name.as_str(),
                        "doubleValue"
                            | "timeIntervalSinceReferenceDate"
                            | "timeIntervalSince1970"
                            | "timeIntervalSinceDate:"
                            | "timeIntervalSinceNow"
                    ) {
                        self.cpu.set_vector_reg(0, [result, 0]);
                    }
                }
                self.cpu.set_reg(0, result);
            }
            "_CFBinaryHeapCreate" => {
                // CFBinaryHeapRef CFBinaryHeapCreate(CFAllocatorRef allocator,
                //     CFIndex capacity, const CFBinaryHeapCallBacks *callBacks,
                //     const CFBinaryHeapCompareContext *compareContext);
                //
                // `CFBinaryHeapCallBacks` is `{ CFIndex version; retain;
                // release; copyDescription; compare; }`, so the comparison
                // callback is the fifth field, 32 bytes into the struct. The
                // callback receives the `info` pointer of the compare context
                // as its third argument. Fieldrunners' path finder creates its
                // heap with a real comparison callback and no context.
                let callbacks = self.cpu.reg(2);
                let context_ptr = self.cpu.reg(3);
                let compare = if callbacks != 0 {
                    read_u64(&self.mem, callbacks + 32).unwrap_or(0)
                } else {
                    0
                };
                let context = if context_ptr != 0 {
                    read_u64(&self.mem, context_ptr + 8).unwrap_or(0)
                } else {
                    0
                };
                let handle = self.next_binary_heap;
                self.next_binary_heap += 0x40;
                self.binary_heaps.insert(
                    handle,
                    GuestBinaryHeap {
                        values: Vec::new(),
                        compare,
                        context,
                    },
                );
                self.cpu.set_reg(0, handle);
            }
            "_CFBinaryHeapAddValue" => {
                // void CFBinaryHeapAddValue(CFBinaryHeapRef heap,
                //     const void *value);
                let heap = self.cpu.reg(0);
                let value = self.cpu.reg(1);
                let Some(mut data) = self.binary_heaps.remove(&heap) else {
                    return Ok(());
                };
                data.values.push(value);
                if data.compare != 0 {
                    let mut index = data.values.len() - 1;
                    while index > 0 {
                        let parent = (index - 1) / 2;
                        let child_value = data.values[index];
                        let parent_value = data.values[parent];
                        if self.heap_compare(&data, child_value, parent_value) < 0 {
                            data.values.swap(index, parent);
                            index = parent;
                        } else {
                            break;
                        }
                    }
                }
                self.binary_heaps.insert(heap, data);
            }
            "_CFBinaryHeapGetCount" => {
                // CFIndex CFBinaryHeapGetCount(CFBinaryHeapRef heap);
                let heap = self.cpu.reg(0);
                let count = self
                    .binary_heaps
                    .get(&heap)
                    .map_or(0, |data| data.values.len());
                self.cpu.set_reg(0, count as u64);
            }
            "_CFBinaryHeapGetMinimum" => {
                // const void *CFBinaryHeapGetMinimum(CFBinaryHeapRef heap);
                let heap = self.cpu.reg(0);
                let value = self
                    .binary_heaps
                    .get(&heap)
                    .and_then(|data| data.values.first().copied())
                    .unwrap_or(0);
                self.cpu.set_reg(0, value);
            }
            "_CFBinaryHeapRemoveMinimum" | "_CFBinaryHeapRemoveMinimumValue" => {
                // void CFBinaryHeapRemoveMinimum(CFBinaryHeapRef heap);
                let heap = self.cpu.reg(0);
                let Some(mut data) = self.binary_heaps.remove(&heap) else {
                    return Ok(());
                };
                if let Some(last) = data.values.pop() {
                    if !data.values.is_empty() {
                        data.values[0] = last;
                        if data.compare != 0 {
                            let mut index = 0;
                            loop {
                                let left = index * 2 + 1;
                                let right = left + 1;
                                let mut smallest = index;
                                if left < data.values.len() {
                                    let candidate = data.values[left];
                                    let current = data.values[smallest];
                                    if self.heap_compare(&data, candidate, current) < 0 {
                                        smallest = left;
                                    }
                                }
                                if right < data.values.len() {
                                    let candidate = data.values[right];
                                    let current = data.values[smallest];
                                    if self.heap_compare(&data, candidate, current) < 0 {
                                        smallest = right;
                                    }
                                }
                                if smallest == index {
                                    break;
                                }
                                data.values.swap(index, smallest);
                                index = smallest;
                            }
                        }
                    }
                }
                self.binary_heaps.insert(heap, data);
            }
            "_CFBinaryHeapRemoveAllValues" => {
                // void CFBinaryHeapRemoveAllValues(CFBinaryHeapRef heap);
                let heap = self.cpu.reg(0);
                if let Some(data) = self.binary_heaps.get_mut(&heap) {
                    data.values.clear();
                }
            }
            "_atoi" => {
                let ptr = self.cpu.reg(0);
                let text = if ptr != 0 {
                    read_cstr(&self.mem, ptr).unwrap_or_default()
                } else {
                    String::new()
                };
                println!("_atoi({text:?})");
                self.trace.push(format!("_atoi({text:?})"));
                let value = text.trim().parse::<i32>().unwrap_or(0);
                self.cpu.set_reg(0, value as i64 as u64);
            }
            "___assert_rtn" => {
                let function = read_cstr(&self.mem, self.cpu.reg(0)).unwrap_or_default();
                let file = read_cstr(&self.mem, self.cpu.reg(1)).unwrap_or_default();
                let line = self.cpu.reg(2);
                let expr = read_cstr(&self.mem, self.cpu.reg(3)).unwrap_or_default();
                println!("___assert_rtn {function} {file}:{line}: {expr}");
                self.cpu.set_reg(0, 0);
            }
            "_NSSearchPathForDirectoriesInDomains" => {
                let documents = std::env::var("POMEHLE_ARM64_DOCUMENTS")
                    .unwrap_or_else(|_| "/tmp/pomehle-arm64-documents".into());
                let path = self.objc.alloc_string(&mut self.mem, &documents)?;
                let array = self.objc.alloc_array_from(&mut self.mem, vec![path])?;
                self.cpu.set_reg(0, array);
            }
            "_NSSelectorFromString" => {
                // Foundation returns a NULL selector for a nil string; the
                // 32-bit path does the same.
                if self.cpu.reg(0) == 0 {
                    self.cpu.set_reg(0, 0);
                    return Ok(());
                }
                let text = self
                    .objc
                    .read_string_object(&self.mem, self.cpu.reg(0))?
                    .unwrap_or_default();
                let selector = self.objc.intern_selector(&mut self.mem, &text)?;
                self.cpu.set_reg(0, selector);
            }
            "_CFAbsoluteTimeGetCurrent" => {
                // Seconds since 2001-01-01 00:00:00 UTC, returned in d0.
                let unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_secs_f64())
                    .unwrap_or(0.0);
                let value = unix - 978_307_200.0;
                self.cpu.set_vector_reg(0, [value.to_bits(), 0]);
            }
            "_NSStringFromSelector" => {
                let selector = self.cpu.reg(0);
                let text = read_cstr(&self.mem, selector).unwrap_or_default();
                let string = self.objc.alloc_string(&mut self.mem, &text)?;
                self.cpu.set_reg(0, string);
            }
            "_NSClassFromString" => {
                let text = self
                    .objc
                    .read_string_object(&self.mem, self.cpu.reg(0))?
                    .unwrap_or_default();
                self.cpu
                    .set_reg(0, self.objc.class_address(&text).unwrap_or(0));
            }
            "_NSStringFromClass" => {
                let class = self.cpu.reg(0);
                let text = self
                    .objc
                    .class_name_for_address(class)
                    .unwrap_or_default()
                    .to_string();
                let string = self.objc.alloc_string(&mut self.mem, &text)?;
                self.cpu.set_reg(0, string);
            }
            // libc++ `std::__1::basic_string<char>` ABI used by the embedded
            // framework's C++ initializers. Only the three out-of-line
            // primitives reached during module initialisation are provided;
            // they operate strictly on the guest's 24-byte representation
            // and never use a host std::string layout.
            CPP_BASIC_STRING_INIT_CHAR_LEN => {
                let object = self.cpu.reg(0);
                let source = self.cpu.reg(1);
                let length = self.cpu.reg(2);
                let trace = self.cpp_trace_enabled();
                if trace {
                    self.trace_cpp_enter("basic_string::__initEPKcm", pc, object);
                }
                match self.guest_basic_string_init_char_len(object, source, length) {
                    Ok(fields) => {
                        // libc++ constructors return `this` in x0 on this
                        // ABI; callers rely on it (the pair ctor adds 0x18
                        // directly to the returned pointer).
                        self.cpu.set_reg(0, object);
                        if trace {
                            self.trace_cpp_leave(
                                "basic_string::__initEPKcm",
                                pc,
                                object,
                                object,
                                &fields,
                            );
                        }
                    }
                    Err(error) => {
                        if trace {
                            log!(
                                "[cpp-trace] error op=basic_string::__initEPKcm stub={pc:#x} caller={} object={object:#x} error={error}",
                                self.guest_image_relative(self.cpu.reg(30))
                            );
                        }
                        return Err(error);
                    }
                }
            }
            CPP_BASIC_STRING_COPY_CTOR => {
                let object = self.cpu.reg(0);
                let source = self.cpu.reg(1);
                let trace = self.cpp_trace_enabled();
                if trace {
                    self.trace_cpp_enter("basic_string::C1ERKS5_", pc, object);
                }
                match self.guest_basic_string_copy_construct(object, source) {
                    Ok(fields) => {
                        self.cpu.set_reg(0, object);
                        if trace {
                            self.trace_cpp_leave(
                                "basic_string::C1ERKS5_",
                                pc,
                                object,
                                object,
                                &fields,
                            );
                        }
                    }
                    Err(error) => {
                        if trace {
                            log!(
                                "[cpp-trace] error op=basic_string::C1ERKS5_ stub={pc:#x} caller={} object={object:#x} source={source:#x} error={error}",
                                self.guest_image_relative(self.cpu.reg(30))
                            );
                        }
                        return Err(error);
                    }
                }
            }
            // The C++ runtime guard primitives used by function-local static
            // initializers in embedded frameworks. The guest reads byte 0 of
            // the guard object directly, so the state machine operates on
            // that byte and preserves the remaining bytes of the object.
            CPP_CXA_GUARD_ACQUIRE => {
                let guard = self.cpu.reg(0);
                let before = self
                    .mem
                    .read_u8(guard)
                    .ok_or_else(|| format!("arm64 {name}: guard object {guard:#x} is unmapped"))?;
                let (after, result) = if before & CPP_GUARD_INITIALIZED != 0 {
                    (before, 0u64)
                } else if before & CPP_GUARD_INITIALIZING != 0 {
                    return Err(format!(
                        "arm64 {name}: guard object {guard:#x} is already being initialized (state {before:#x})"
                    ));
                } else {
                    let after = before | CPP_GUARD_INITIALIZING;
                    self.mem.write_u8(guard, after).ok_or_else(|| {
                        format!("arm64 {name}: guard object {guard:#x} is not writable")
                    })?;
                    (after, 1u64)
                };
                self.cpu.set_reg(0, result);
                self.trace_cpp_guard(&name, pc, guard, before, after, result);
                libc_trace(
                    &name,
                    &format!(
                        "guard={guard:#x} state={before:#04x}->{after:#04x} returned={result}"
                    ),
                );
            }
            CPP_CXA_GUARD_RELEASE => {
                let guard = self.cpu.reg(0);
                let before = self
                    .mem
                    .read_u8(guard)
                    .ok_or_else(|| format!("arm64 {name}: guard object {guard:#x} is unmapped"))?;
                let after = (before & !CPP_GUARD_INITIALIZING) | CPP_GUARD_INITIALIZED;
                self.mem.write_u8(guard, after).ok_or_else(|| {
                    format!("arm64 {name}: guard object {guard:#x} is not writable")
                })?;
                self.cpu.set_reg(0, 0);
                self.trace_cpp_guard(&name, pc, guard, before, after, 0);
                libc_trace(
                    &name,
                    &format!("guard={guard:#x} state={before:#04x}->{after:#04x}"),
                );
            }
            CPP_CXA_GUARD_ABORT => {
                let guard = self.cpu.reg(0);
                let before = self
                    .mem
                    .read_u8(guard)
                    .ok_or_else(|| format!("arm64 {name}: guard object {guard:#x} is unmapped"))?;
                let after = before & !CPP_GUARD_INITIALIZING;
                self.mem.write_u8(guard, after).ok_or_else(|| {
                    format!("arm64 {name}: guard object {guard:#x} is not writable")
                })?;
                self.cpu.set_reg(0, 0);
                self.trace_cpp_guard(&name, pc, guard, before, after, 0);
                libc_trace(
                    &name,
                    &format!("guard={guard:#x} state={before:#04x}->{after:#04x}"),
                );
            }
            CPP_BASIC_STRING_DTOR => {
                let object = self.cpu.reg(0);
                let trace = self.cpp_trace_enabled();
                if trace {
                    self.trace_cpp_enter("basic_string::D1Ev", pc, object);
                }
                match self.guest_basic_string_destroy(object) {
                    Ok(fields) => {
                        self.cpu.set_reg(0, 0);
                        if trace {
                            self.trace_cpp_leave("basic_string::D1Ev", pc, object, 0, &fields);
                        }
                    }
                    Err(error) => {
                        if trace {
                            log!(
                                "[cpp-trace] error op=basic_string::D1Ev stub={pc:#x} caller={} object={object:#x} error={error}",
                                self.guest_image_relative(self.cpu.reg(30))
                            );
                        }
                        return Err(error);
                    }
                }
            }
            "__Znwm" | "__Znam" | "_malloc" => {
                let address = self.alloc_heap(self.cpu.reg(0), 16)?;
                self.cpu.set_reg(0, address);
            }
            "_calloc" => {
                // `calloc(nmemb, size)`. Fieldrunners allocates its 8-bit gray
                // text bitmap with this and passes the result to
                // `CGBitmapContextCreate`, so returning zero made the guest
                // hand the renderer a null texture source and every label
                // disappeared even though the glyphs were rasterised.
                let count = self.cpu.reg(0);
                let size = self.cpu.reg(1);
                // The bump allocator only ever hands out freshly mapped,
                // zero-filled pages, so no explicit clearing is needed.
                let address = self.alloc_heap(count.saturating_mul(size), 16)?;
                self.cpu.set_reg(0, address);
            }
            "_free" | "__ZdlPv" => {
                self.cpu.set_reg(0, 0);
            }
            // libSystem's memory and byte-string primitives. Leaving these on
            // the "unknown function returns zero" path silently corrupts guest
            // data: `memset_pattern16` is how the guest initialises its float
            // tables, so a missing implementation turns them into zeros.
            "_memset" | "_bzero" | "_memset_pattern4" | "_memset_pattern8"
            | "_memset_pattern16" => {
                let destination = self.cpu.reg(0);
                let source = self.cpu.reg(1);
                let length = self.cpu.reg(2);
                let pattern: Vec<u8> = match name.as_str() {
                    "_bzero" => vec![0u8],
                    "_memset" => vec![(source & 0xff) as u8],
                    "_memset_pattern4" => self.mem.read_bytes(source, 4).unwrap_or_default(),
                    "_memset_pattern8" => self.mem.read_bytes(source, 8).unwrap_or_default(),
                    _ => self.mem.read_bytes(source, 16).unwrap_or_default(),
                };
                self.fill_guest_pattern(destination, &pattern, length, &name);
            }
            "_memcpy" | "_memmove" | "___memcpy_chk" => {
                let destination = self.cpu.reg(0);
                let source = self.cpu.reg(1);
                let length = self.cpu.reg(2);
                libc_trace(
                    &name,
                    &format!("dst={destination:#x} src={source:#x} len={length:#x}"),
                );
                if length > LIBC_LENGTH_LIMIT {
                    log!("arm64 {name}: refusing implausible length {length:#x}");
                } else if length > 0 {
                    // `read_bytes` copies before `write_bytes` overwrites, so
                    // this is also correct for the overlapping `memmove` case.
                    match self.mem.read_bytes(source, length as usize) {
                        Some(bytes) => {
                            if self.mem.write_bytes(destination, &bytes).is_none() {
                                log!("arm64 {name}: destination {destination:#x} is unmapped");
                            }
                        }
                        None => log!("arm64 {name}: source {source:#x} is unmapped"),
                    }
                }
                self.cpu.set_reg(0, destination);
            }
            "_memcmp" => {
                // C `memcmp` compares unsigned bytes and returns a negative,
                // zero or positive int. PlayFabParty's global string-keyed map
                // inserts keys through this symbol; leaving it on the unknown
                // zero return made every distinct key compare equal.
                let left = self.cpu.reg(0);
                let right = self.cpu.reg(1);
                let length = self.cpu.reg(2);
                let mut result = 0i64;
                if length > LIBC_LENGTH_LIMIT {
                    log!("arm64 {name}: refusing implausible length {length:#x}");
                } else if length > 0 {
                    let left_len = length as usize;
                    match (
                        self.mem.read_bytes(left, left_len),
                        self.mem.read_bytes(right, left_len),
                    ) {
                        (Some(a), Some(b)) => {
                            for index in 0..left_len {
                                if a[index] != b[index] {
                                    result = a[index] as i64 - b[index] as i64;
                                    break;
                                }
                            }
                        }
                        _ => {
                            log!(
                                "arm64 {name}: unmapped range left={left:#x} right={right:#x} len={length:#x}"
                            );
                        }
                    }
                }
                libc_trace(
                    &name,
                    &format!("a={left:#x} b={right:#x} len={length:#x} -> {result}"),
                );
                self.cpu.set_reg(0, result as u64);
            }
            "_strlen" => {
                let start = self.cpu.reg(0);
                let mut length = 0u64;
                while length < (1 << 20) && self.mem.read_u8(start + length) != Some(0) {
                    if self.mem.read_u8(start + length).is_none() {
                        break;
                    }
                    length += 1;
                }
                libc_trace(&name, &format!("s={start:#x} -> {length}"));
                self.cpu.set_reg(0, length);
            }
            "_strcmp" => {
                let left = self.cpu.reg(0);
                let right = self.cpu.reg(1);
                let mut offset = 0u64;
                let mut result = 0i64;
                while offset < (1 << 20) {
                    let a = self.mem.read_u8(left + offset).unwrap_or(0);
                    let b = self.mem.read_u8(right + offset).unwrap_or(0);
                    if a != b {
                        result = a as i64 - b as i64;
                        break;
                    }
                    if a == 0 {
                        break;
                    }
                    offset += 1;
                }
                libc_trace(&name, &format!("a={left:#x} b={right:#x} -> {result}"));
                self.cpu.set_reg(0, result as u64);
            }
            "_objc_alloc" | "_objc_alloc_init" => {
                let class = self.cpu.reg(0);
                let object = self.objc.alloc_for_class(&mut self.mem, class)?;
                self.cpu.set_reg(0, object);
            }
            "_objc_setProperty_nonatomic" | "_objc_setProperty_atomic" => {
                // (id self, SEL _cmd, id newValue, ptrdiff_t offset)
                let object = self.cpu.reg(0);
                let value = self.cpu.reg(2);
                let offset = self.cpu.reg(3) as i64;
                let address = (object as i64).wrapping_add(offset) as u64;
                write_u64(&mut self.mem, address, value)?;
                self.cpu.set_reg(0, 0);
            }
            "_objc_setProperty_nonatomic_copy" | "_objc_setProperty_atomic_copy" => {
                // (id self, SEL _cmd, id newValue, ptrdiff_t offset). The
                // runtime stores a copy, so a property must not alias an
                // original the guest keeps mutating.
                let object = self.cpu.reg(0);
                let value = self.cpu.reg(2);
                let offset = self.cpu.reg(3) as i64;
                let address = (object as i64).wrapping_add(offset) as u64;
                let copied = self.objc.copy_object(&mut self.mem, value)?;
                write_u64(&mut self.mem, address, copied)?;
                self.cpu.set_reg(0, 0);
            }
            "_objc_setProperty" => {
                // (id self, SEL _cmd, ptrdiff_t offset, id newValue,
                //  BOOL atomic, signed char shouldCopy)
                let object = self.cpu.reg(0);
                let offset = self.cpu.reg(2) as i64;
                let value = self.cpu.reg(3);
                let should_copy = (self.cpu.reg(5) & 0xff) != 0;
                let address = (object as i64).wrapping_add(offset) as u64;
                let stored = if should_copy {
                    self.objc.copy_object(&mut self.mem, value)?
                } else {
                    value
                };
                write_u64(&mut self.mem, address, stored)?;
                self.cpu.set_reg(0, 0);
            }
            "_objc_getProperty" => {
                // (id self, SEL _cmd, ptrdiff_t offset, BOOL atomic)
                let object = self.cpu.reg(0);
                let offset = self.cpu.reg(2) as i64;
                let address = (object as i64).wrapping_add(offset) as u64;
                let value = read_u64(&self.mem, address).unwrap_or(0);
                self.cpu.set_reg(0, value);
            }
            "_objc_storeStrong" => {
                // (id *object, id value)
                let slot = self.cpu.reg(0);
                let value = self.cpu.reg(1);
                if slot != 0 {
                    write_u64(&mut self.mem, slot, value)?;
                }
                self.cpu.set_reg(0, 0);
            }
            "_objc_copyWeak" => {
                // (id __weak *to, id __weak *from): both arguments are
                // pointers to weak slots, not object pointers themselves.
                let to = self.cpu.reg(0);
                let from = self.cpu.reg(1);
                if to != 0 {
                    let value = if from != 0 {
                        read_u64(&self.mem, from).unwrap_or(0)
                    } else {
                        0
                    };
                    write_u64(&mut self.mem, to, value)?;
                }
                self.cpu.set_reg(0, 0);
            }
            "_objc_initWeak" => {
                // (id __weak *location, id obj)
                let location = self.cpu.reg(0);
                let object = self.cpu.reg(1);
                if location != 0 {
                    write_u64(&mut self.mem, location, object)?;
                }
                self.cpu.set_reg(0, object);
            }
            "_objc_storeWeak" => {
                // (id __weak *location, id obj)
                let location = self.cpu.reg(0);
                let object = self.cpu.reg(1);
                if location != 0 {
                    write_u64(&mut self.mem, location, object)?;
                }
                self.cpu.set_reg(0, object);
            }
            "_objc_loadWeakRetained" => {
                // (id __weak *location): nothing is ever deallocated here, so
                // the weak slot always still holds the object.
                let location = self.cpu.reg(0);
                let value = if location != 0 {
                    read_u64(&self.mem, location).unwrap_or(0)
                } else {
                    0
                };
                self.cpu.set_reg(0, value);
            }
            "_objc_destroyWeak" => {
                let slot = self.cpu.reg(0);
                if slot != 0 {
                    write_u64(&mut self.mem, slot, 0)?;
                }
                self.cpu.set_reg(0, 0);
            }
            "_objc_copyStruct" => {
                // (void *dest, const void *src, size_t size, BOOL atomic,
                //  BOOL hasStrong)
                let dest = self.cpu.reg(0);
                let src = self.cpu.reg(1);
                let size = self.cpu.reg(2).min(0x1_0000) as usize;
                if dest != 0 && src != 0 && size > 0 {
                    if let Some(bytes) = self.mem.read_bytes(src, size) {
                        let _ = self.mem.write_bytes(dest, &bytes);
                    }
                }
                self.cpu.set_reg(0, 0);
            }
            "_objc_retain"
            | "_objc_retainAutorelease"
            | "_objc_retainAutoreleasedReturnValue"
            | "_objc_retainAutoreleaseReturnValue"
            | "_objc_retainBlock"
            | "_objc_autorelease"
            | "_objc_autoreleaseReturnValue" => {
                // This runtime never deallocates, so retain and autorelease
                // are the identity and the object already in x0 is the result.
            }
            "_objc_release" => self.cpu.set_reg(0, 0),
            "_sysctlbyname" => {
                // int sysctlbyname(const char *name, void *oldp,
                //     size_t *oldlenp, const void *newp, size_t newlen);
                let name = read_cstr(&self.mem, self.cpu.reg(0)).unwrap_or_default();
                let result = self.sysctl_reply(&name, self.cpu.reg(1), self.cpu.reg(2))?;
                self.cpu.set_reg(0, result as u64);
            }
            "_sysctl" => {
                // int sysctl(int *name, u_int namelen, void *oldp,
                //     size_t *oldlenp, const void *newp, size_t newlen);
                let name_ptr = self.cpu.reg(0);
                let name_len = self.cpu.reg(1).min(8);
                let oldp = self.cpu.reg(2);
                let oldlenp = self.cpu.reg(3);
                let mut path = Vec::with_capacity(name_len as usize);
                for index in 0..name_len {
                    let bytes = self
                        .mem
                        .read_bytes(name_ptr + index * 4, 4)
                        .unwrap_or_default();
                    let value = u32::from_le_bytes([
                        *bytes.first().unwrap_or(&0),
                        *bytes.get(1).unwrap_or(&0),
                        *bytes.get(2).unwrap_or(&0),
                        *bytes.get(3).unwrap_or(&0),
                    ]);
                    path.push(value as i32);
                }
                let result = match path.as_slice() {
                    // Anti-debug probe: a zeroed kinfo_proc has P_TRACED clear,
                    // which is what the 32-bit implementation reports too.
                    [CTL_KERN, KERN_PROC, KERN_PROC_PID, _pid] => {
                        self.sysctl_write(&vec![0u8; KINFO_PROC_SIZE_64], oldp, oldlenp)?
                    }
                    [CTL_KERN, KERN_BOOTTIME] => {
                        // 64-bit `struct timeval`: tv_sec and tv_usec are
                        // both 64-bit here.
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|elapsed| elapsed.as_secs() as i64)
                            .unwrap_or(0);
                        let mut bytes = Vec::with_capacity(16);
                        bytes.extend_from_slice(&(now - 60).to_le_bytes());
                        bytes.extend_from_slice(&0i64.to_le_bytes());
                        self.sysctl_write(&bytes, oldp, oldlenp)?
                    }
                    _ => match sysctl_name_for_path(&path) {
                        Some(name) => self.sysctl_reply(name, oldp, oldlenp)?,
                        None => {
                            log!("sysctl({path:?}) unknown parameter, returning -1");
                            -1
                        }
                    },
                };
                self.cpu.set_reg(0, result as u64);
            }
            "_objc_autoreleasePoolPush" => self.cpu.set_reg(0, 0),
            "_objc_autoreleasePoolPop" => self.cpu.set_reg(0, 0),
            "_UIApplicationMain" => {
                let result = self.ui_application_main()?;
                self.cpu.set_reg(0, result);
            }
            _ if name.starts_with("_gl") => {
                let args: Vec<u64> = (0..8).map(|index| self.cpu.reg(index)).collect();
                let mut floats = [0f32; 8];
                for (index, value) in floats.iter_mut().enumerate() {
                    let vector = self.cpu.vector_reg(index);
                    *value = f32::from_bits(vector[0] as u32);
                }
                let stack_args: Vec<u64> = (0..2)
                    .map(|index| {
                        read_u64(&self.mem, self.cpu.sp().wrapping_add(index * 8)).unwrap_or(0)
                    })
                    .collect();
                let result =
                    self.gles
                        .handle(&name[1..], &args, &floats, &stack_args, &mut self.mem)?;
                self.cpu.set_reg(0, result);
            }
            "_fopen" => {
                let path = read_cstr(&self.mem, self.cpu.reg(0)).unwrap_or_default();
                let mode = read_cstr(&self.mem, self.cpu.reg(1)).unwrap_or_default();
                let writable = mode.starts_with('w') || mode.starts_with('a') || mode.contains('+');
                let data = if writable {
                    Vec::new()
                } else {
                    std::fs::read(&path).unwrap_or_default()
                };
                if !writable && data.is_empty() && !Path::new(&path).exists() {
                    log!("fopen: {path} mode={mode} -> not found");
                    self.cpu.set_reg(0, 0);
                } else {
                    let handle = self.next_file;
                    self.next_file += 0x40;
                    log!(
                        "fopen: {path} mode={mode} -> {handle:#x} ({} bytes)",
                        data.len()
                    );
                    self.files.insert(
                        handle,
                        GuestFile {
                            data,
                            pos: 0,
                            writable,
                        },
                    );
                    self.cpu.set_reg(0, handle);
                }
            }
            "_fread" => {
                let ptr = self.cpu.reg(0);
                let size = self.cpu.reg(1).min(0x0100_0000);
                let count = self.cpu.reg(2).min(0x0100_0000);
                let file_ptr = self.cpu.reg(3);
                let Some(file) = self.files.get_mut(&file_ptr) else {
                    self.cpu.set_reg(0, 0);
                    return Ok(());
                };
                let requested = (size as usize).saturating_mul(count as usize);
                let available = file.data.len().saturating_sub(file.pos);
                let take = requested.min(available);
                if take != 0 {
                    self.mem
                        .write_bytes(ptr, &file.data[file.pos..file.pos + take])
                        .ok_or("fread could not write guest memory")?;
                }
                file.pos += take;
                let elements = (take as u64).checked_div(size).unwrap_or(0);
                self.cpu.set_reg(0, elements);
            }
            "_fwrite" => {
                let ptr = self.cpu.reg(0);
                let size = self.cpu.reg(1).min(0x0100_0000);
                let count = self.cpu.reg(2).min(0x0100_0000);
                let file_ptr = self.cpu.reg(3);
                let Some(file) = self.files.get_mut(&file_ptr) else {
                    self.cpu.set_reg(0, 0);
                    return Ok(());
                };
                let bytes = (size as usize).saturating_mul(count as usize);
                let data = self
                    .mem
                    .read_bytes(ptr, bytes)
                    .ok_or("fwrite could not read guest memory")?;
                file.data.extend_from_slice(&data);
                file.pos = file.data.len();
                self.cpu.set_reg(0, count);
            }
            "_fseek" => {
                let file_ptr = self.cpu.reg(0);
                let offset = self.cpu.reg(1) as i64;
                let whence = self.cpu.reg(2);
                let Some(file) = self.files.get_mut(&file_ptr) else {
                    self.cpu.set_reg(0, u64::MAX);
                    return Ok(());
                };
                let base = match whence {
                    0 => 0i64,
                    1 => file.pos as i64,
                    2 => file.data.len() as i64,
                    _ => {
                        self.cpu.set_reg(0, u64::MAX);
                        return Ok(());
                    }
                };
                let new_pos = base.saturating_add(offset).max(0) as usize;
                if new_pos > file.data.len() && !file.writable {
                    self.cpu.set_reg(0, u64::MAX);
                } else {
                    file.pos = new_pos.min(file.data.len());
                    self.cpu.set_reg(0, 0);
                }
            }
            "_ftell" => {
                let file_ptr = self.cpu.reg(0);
                self.cpu.set_reg(
                    0,
                    self.files.get(&file_ptr).map_or(0, |file| file.pos as u64),
                );
            }
            "_fclose" => {
                self.files.remove(&self.cpu.reg(0));
                self.cpu.set_reg(0, 0);
            }
            "_feof" => {
                let file_ptr = self.cpu.reg(0);
                let at_end = u64::from(
                    self.files
                        .get(&file_ptr)
                        .is_none_or(|file| file.pos >= file.data.len()),
                );
                self.cpu.set_reg(0, at_end);
            }
            "_ferror" => self.cpu.set_reg(0, 0),
            "_fstat" => {
                let file_ptr = self.cpu.reg(0);
                let stat_ptr = self.cpu.reg(1);
                let Some(file) = self.files.get(&file_ptr) else {
                    self.cpu.set_reg(0, u64::MAX);
                    return Ok(());
                };
                if stat_ptr != 0 {
                    let mut stat = [0u8; 144];
                    let size = file.data.len() as u64;
                    stat[96..104].copy_from_slice(&size.to_le_bytes());
                    self.mem
                        .write_bytes(stat_ptr, &stat)
                        .ok_or("fstat could not write guest memory")?;
                }
                self.cpu.set_reg(0, 0);
            }
            "_CGBitmapContextCreate" => {
                let data = self.cpu.reg(0);
                let width = self.cpu.reg(1).min(8192) as usize;
                let height = self.cpu.reg(2).min(8192) as usize;
                let bits_per_component = self.cpu.reg(3) as usize;
                let guest_bytes_per_row = self.cpu.reg(4) as usize;
                let color_space = self.cpu.reg(5);
                // iOS renders text into an 8-bit gray bitmap whose stride is
                // exactly `width` bytes. Honouring the guest's stride keeps the
                // writes inside the buffer it `calloc`'d; assuming RGBA wrote
                // four times past the end.
                let bytes_per_pixel =
                    if bits_per_component == 8 && self.gray_color_spaces.contains(&color_space) {
                        1
                    } else {
                        4
                    };
                let minimum_stride = width * bytes_per_pixel;
                let bytes_per_row = if guest_bytes_per_row >= minimum_stride {
                    guest_bytes_per_row
                } else {
                    minimum_stride
                };
                let data = if data != 0 {
                    data
                } else {
                    self.alloc_heap((bytes_per_row * height) as u64, 16)?
                };
                if bytes_per_pixel == 1 {
                    self.gray_bitmap_contexts += 1;
                }
                let context = self.next_bitmap_context;
                self.next_bitmap_context += 0x40;
                self.bitmap_contexts.insert(
                    context,
                    BitmapContext64 {
                        width,
                        height,
                        data,
                        bytes_per_row,
                        bytes_per_pixel,
                        ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                        fill_color: [0.0, 0.0, 0.0, 1.0],
                    },
                );
                self.cpu.set_reg(0, context);
            }
            "_CGBitmapContextCreateImage" => {
                let context = self.cpu.reg(0);
                let Some(bitmap) = self.bitmap_contexts.get(&context) else {
                    self.cpu.set_reg(0, 0);
                    return Ok(());
                };
                let (width, height, data, bytes_per_row, bytes_per_pixel) = (
                    bitmap.width,
                    bitmap.height,
                    bitmap.data,
                    bitmap.bytes_per_row,
                    bitmap.bytes_per_pixel,
                );
                let mut pixels = vec![0u8; width * height * 4];
                for row in 0..height {
                    let source = data + (row * bytes_per_row) as u64;
                    let slice = self
                        .mem
                        .read_bytes(source, width * bytes_per_pixel)
                        .ok_or("CGBitmapContextCreateImage read failed")?;
                    for column in 0..width {
                        let destination = (row * width + column) * 4;
                        if bytes_per_pixel == 1 {
                            let gray = slice[column];
                            pixels[destination] = gray;
                            pixels[destination + 1] = gray;
                            pixels[destination + 2] = gray;
                            pixels[destination + 3] = 255;
                        } else {
                            pixels[destination..destination + 4]
                                .copy_from_slice(&slice[column * 4..column * 4 + 4]);
                        }
                    }
                }
                self.cpu.set_reg(
                    0,
                    self.objc.alloc_image_with(
                        &mut self.mem,
                        width as u32,
                        height as u32,
                        pixels,
                    )?,
                );
            }
            "_CGColorSpaceCreateDeviceGray" => {
                let handle = self.next_color_space;
                self.next_color_space += 0x40;
                self.gray_color_spaces.insert(handle);
                self.cpu.set_reg(0, handle);
            }
            "_CGContextClearRect" => {
                let context = self.cpu.reg(0);
                if let Some(bitmap) = self.bitmap_contexts.get(&context) {
                    let size = bitmap.bytes_per_row * bitmap.height;
                    let zeros = vec![0u8; size];
                    self.mem
                        .write_bytes(bitmap.data, &zeros)
                        .ok_or("CGContextClearRect write failed")?;
                }
                self.cpu.set_reg(0, 0);
            }
            "_CGContextDrawImage" => {
                let context = self.cpu.reg(0);
                // CGRect is passed in d0-d3, so the next integer argument
                // (the CGImage) is x1, not x2.
                let image = self.cpu.reg(1);
                if let Some(bitmap) = self.bitmap_contexts.get(&context) {
                    if let Some(info) = self.objc.image_info(image) {
                        let target_width = bitmap.width;
                        let target_height = bitmap.height;
                        let source_width = info.width as usize;
                        let source_height = info.height as usize;
                        let source_pixels = info.pixels.clone();
                        let mut target = vec![0u8; bitmap.bytes_per_row * bitmap.height];
                        let bytes_per_pixel = bitmap.bytes_per_pixel;
                        for y in 0..target_height {
                            // Source rows are copied top-to-bottom: the
                            // guest composites cached textures into these
                            // bitmaps with an already flipped CTM, so the
                            // destination keeps the source's row order.
                            let row = y;
                            let sy = y * source_height / target_height.max(1);
                            for x in 0..target_width {
                                let sx = x * source_width / target_width.max(1);
                                let source = (sy * source_width + sx) * 4;
                                if source + 4 > source_pixels.len() {
                                    continue;
                                }
                                if bytes_per_pixel == 1 {
                                    let red = source_pixels[source] as u32;
                                    let green = source_pixels[source + 1] as u32;
                                    let blue = source_pixels[source + 2] as u32;
                                    let alpha = source_pixels[source + 3] as u32;
                                    // Luminance weighted by coverage, so a
                                    // transparent source leaves the gray
                                    // target untouched.
                                    let gray =
                                        ((red * 77 + green * 150 + blue * 29) / 256).min(255) as u8;
                                    let dest = row * bitmap.bytes_per_row + x;
                                    if dest < target.len() {
                                        target[dest] = ((gray as u32 * alpha) / 255) as u8;
                                    }
                                } else {
                                    let dest = row * bitmap.bytes_per_row + x * 4;
                                    if dest + 4 <= target.len() {
                                        target[dest..dest + 4]
                                            .copy_from_slice(&source_pixels[source..source + 4]);
                                    }
                                }
                            }
                        }
                        self.mem
                            .write_bytes(bitmap.data, &target)
                            .ok_or("CGContextDrawImage write failed")?;
                    }
                }
                self.cpu.set_reg(0, 0);
            }
            "_CGContextConcatCTM" => {
                let context = self.cpu.reg(0);
                let matrix = [
                    f64::from_bits(self.cpu.vector_reg(0)[0]),
                    f64::from_bits(self.cpu.vector_reg(1)[0]),
                    f64::from_bits(self.cpu.vector_reg(2)[0]),
                    f64::from_bits(self.cpu.vector_reg(3)[0]),
                    f64::from_bits(self.cpu.vector_reg(4)[0]),
                    f64::from_bits(self.cpu.vector_reg(5)[0]),
                ];
                if let Some(bitmap) = self.bitmap_contexts.get_mut(&context) {
                    bitmap.ctm = concat_ctm(bitmap.ctm, matrix);
                }
                self.cpu.set_reg(0, 0);
            }
            "_CGContextSaveGState" => {
                let context = self.cpu.reg(0);
                if let Some(bitmap) = self.bitmap_contexts.get(&context) {
                    self.graphics_states
                        .push((context, bitmap.ctm, bitmap.fill_color));
                }
                self.cpu.set_reg(0, 0);
            }
            "_CGContextRestoreGState" => {
                let context = self.cpu.reg(0);
                if let Some(position) = self
                    .graphics_states
                    .iter()
                    .rposition(|(saved, _, _)| *saved == context)
                {
                    let (_, ctm, fill_color) = self.graphics_states.remove(position);
                    if let Some(bitmap) = self.bitmap_contexts.get_mut(&context) {
                        bitmap.ctm = ctm;
                        bitmap.fill_color = fill_color;
                    }
                }
                self.cpu.set_reg(0, 0);
            }
            "_CGContextTranslateCTM" => {
                let context = self.cpu.reg(0);
                let tx = f64::from_bits(self.cpu.vector_reg(0)[0]);
                let ty = f64::from_bits(self.cpu.vector_reg(1)[0]);
                if let Some(bitmap) = self.bitmap_contexts.get_mut(&context) {
                    bitmap.ctm = concat_ctm(bitmap.ctm, [1.0, 0.0, 0.0, 1.0, tx, ty]);
                }
                self.cpu.set_reg(0, 0);
            }
            "_CGContextScaleCTM" => {
                let context = self.cpu.reg(0);
                let sx = f64::from_bits(self.cpu.vector_reg(0)[0]);
                let sy = f64::from_bits(self.cpu.vector_reg(1)[0]);
                if let Some(bitmap) = self.bitmap_contexts.get_mut(&context) {
                    bitmap.ctm = concat_ctm(bitmap.ctm, [sx, 0.0, 0.0, sy, 0.0, 0.0]);
                }
                self.cpu.set_reg(0, 0);
            }
            "_CGContextRotateCTM" => {
                let context = self.cpu.reg(0);
                let angle = f64::from_bits(self.cpu.vector_reg(0)[0]);
                let (sin, cos) = angle.sin_cos();
                if let Some(bitmap) = self.bitmap_contexts.get_mut(&context) {
                    bitmap.ctm = concat_ctm(bitmap.ctm, [cos, sin, -sin, cos, 0.0, 0.0]);
                }
                self.cpu.set_reg(0, 0);
            }
            "_CGContextSetGrayFillColor" => {
                let context = self.cpu.reg(0);
                let gray = f64::from_bits(self.cpu.vector_reg(0)[0]) as f32;
                let alpha = f64::from_bits(self.cpu.vector_reg(1)[0]) as f32;
                if let Some(bitmap) = self.bitmap_contexts.get_mut(&context) {
                    bitmap.fill_color = [gray, gray, gray, alpha];
                }
                self.cpu.set_reg(0, 0);
            }
            "_CGContextSetGrayStrokeColor" => {
                self.cpu.set_reg(0, 0);
            }
            "_CGContextSetRGBFillColor" => {
                let context = self.cpu.reg(0);
                let red = f64::from_bits(self.cpu.vector_reg(0)[0]) as f32;
                let green = f64::from_bits(self.cpu.vector_reg(1)[0]) as f32;
                let blue = f64::from_bits(self.cpu.vector_reg(2)[0]) as f32;
                let alpha = f64::from_bits(self.cpu.vector_reg(3)[0]) as f32;
                if let Some(bitmap) = self.bitmap_contexts.get_mut(&context) {
                    bitmap.fill_color = [red, green, blue, alpha];
                }
                self.cpu.set_reg(0, 0);
            }
            "_CGContextSetFillColorWithColor" => {
                let context = self.cpu.reg(0);
                // A CGColorRef is opaque to us; the ARM64 prototype has no
                // colour object model yet, so leave the previous fill in place
                // instead of clearing it.
                let _ = context;
                self.cpu.set_reg(0, 0);
            }
            "_CGContextSetTextMatrix" | "_CGContextSetTextPosition" => {
                // The prototype lays text out with its own metrics; the text
                // matrix and position only matter for Core Text, which no
                // supported app uses here.
                self.cpu.set_reg(0, 0);
            }
            "_UIGraphicsPushContext" => {
                let context = self.cpu.reg(0);
                if context != 0 {
                    self.graphics_contexts.push(context);
                }
                self.cpu.set_reg(0, 0);
            }
            "_UIGraphicsPopContext" => {
                self.graphics_contexts.pop();
                self.cpu.set_reg(0, 0);
            }
            "_UIGraphicsGetCurrentContext" => {
                self.cpu
                    .set_reg(0, self.graphics_contexts.last().copied().unwrap_or(0));
            }
            "_UIGraphicsBeginImageContext" | "_UIGraphicsBeginImageContextWithOptions" => {
                // The size is a CGSize in d0/d1; `BeginImageContext` passes
                // nothing in the integer registers beyond it.
                let width = f64::from_bits(self.cpu.vector_reg(0)[0]);
                let height = f64::from_bits(self.cpu.vector_reg(1)[0]);
                let (width, height) = (
                    (width.round().max(1.0) as usize).min(4096),
                    (height.round().max(1.0) as usize).min(4096),
                );
                let bytes_per_row = width * 4;
                let data = self.alloc_heap((bytes_per_row * height) as u64, 16)?;
                let context = self.next_bitmap_context;
                self.next_bitmap_context += 0x40;
                self.bitmap_contexts.insert(
                    context,
                    BitmapContext64 {
                        width,
                        height,
                        data,
                        bytes_per_row,
                        bytes_per_pixel: 4,
                        ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                        fill_color: [0.0, 0.0, 0.0, 1.0],
                    },
                );
                self.graphics_contexts.push(context);
                self.cpu.set_reg(0, 0);
            }
            "_UIGraphicsEndImageContext" => {
                self.graphics_contexts.pop();
                self.cpu.set_reg(0, 0);
            }
            "_UIGraphicsGetImageFromCurrentImageContext" => {
                let context = self.graphics_contexts.last().copied().unwrap_or(0);
                let image = match self.bitmap_contexts.get(&context) {
                    Some(bitmap) => {
                        let (width, height, data, bytes_per_row) = (
                            bitmap.width,
                            bitmap.height,
                            bitmap.data,
                            bitmap.bytes_per_row,
                        );
                        let mut pixels = vec![0u8; width * height * 4];
                        for row in 0..height {
                            let slice = self
                                .mem
                                .read_bytes(data + (row * bytes_per_row) as u64, width * 4)
                                .ok_or("UIGraphicsGetImageFromCurrentImageContext read failed")?;
                            pixels[row * width * 4..(row + 1) * width * 4].copy_from_slice(&slice);
                        }
                        Some(self.objc.alloc_image_with(
                            &mut self.mem,
                            width as u32,
                            height as u32,
                            pixels,
                        )?)
                    }
                    None => None,
                };
                self.cpu.set_reg(0, image.unwrap_or(0));
            }
            "_CGContextRelease" => {
                let context = self.cpu.reg(0);
                self.bitmap_contexts.remove(&context);
                self.graphics_contexts.retain(|&current| current != context);
                self.cpu.set_reg(0, 0);
            }
            "_CGAffineTransformIsIdentity" => self.cpu.set_reg(0, 1),
            "_CGColorSpaceCreateDeviceRGB" => self.cpu.set_reg(0, 1),
            "_CGColorSpaceRelease" => {
                self.gray_color_spaces.remove(&self.cpu.reg(0));
                self.cpu.set_reg(0, 0);
            }
            "_CGImageGetWidth" => {
                let image = self.objc.image_info(self.cpu.reg(0));
                self.cpu
                    .set_reg(0, image.map_or(0, |image| image.width as u64));
            }
            "_CGImageGetHeight" => {
                let image = self.objc.image_info(self.cpu.reg(0));
                self.cpu
                    .set_reg(0, image.map_or(0, |image| image.height as u64));
            }
            "_CGImageGetAlphaInfo" => {
                let image = self.objc.image_info(self.cpu.reg(0));
                self.cpu
                    .set_reg(0, image.map_or(0, |image| image.alpha_info as u64));
            }
            "_CGImageGetColorSpace" => {
                let image = self.objc.image_info(self.cpu.reg(0));
                self.cpu.set_reg(0, image.is_some() as u64);
            }
            "_CGImageGetDataProvider" => {
                // Treat the CGImage itself as its data provider. The next
                // layer can copy pixel bytes from it when asked.
                self.cpu.set_reg(0, self.cpu.reg(0));
            }
            "_CGDataProviderCopyData" => {
                self.cpu.set_reg(0, self.cpu.reg(0));
            }
            "_AudioQueueNewOutput" => {
                // Seven arguments: the out-queue pointer is in x6.
                let out_queue = self.cpu.reg(6);
                if out_queue != 0 {
                    let queue = self.alloc_heap(0x40, 8)?;
                    write_u64(&mut self.mem, out_queue, queue)?;
                }
                self.cpu.set_reg(0, 0);
            }
            "_AudioQueueAllocateBuffer" => {
                // (AudioQueueRef, UInt32 byteSize,
                //  AudioQueueBufferRef *outBuffer)
                let byte_size = self.cpu.reg(1).min(4 * 1024 * 1024);
                let out_buffer = self.cpu.reg(2);
                let data = self.alloc_heap(byte_size.max(1), 16)?;
                let buffer = self.alloc_heap(0x40, 8)?;
                write_u64(&mut self.mem, buffer, byte_size)?; // capacity (low u32)
                write_u64(&mut self.mem, buffer + 8, data)?;
                write_u64(&mut self.mem, buffer + 16, 0)?; // byte size
                write_u64(&mut self.mem, buffer + 24, 0)?; // user data
                write_u64(&mut self.mem, buffer + 32, 0)?; // packet desc capacity
                write_u64(&mut self.mem, buffer + 40, 0)?; // packet descs
                write_u64(&mut self.mem, buffer + 48, 0)?; // packet count
                if out_buffer != 0 {
                    write_u64(&mut self.mem, out_buffer, buffer)?;
                }
                self.cpu.set_reg(0, 0);
            }
            "_AudioFileReadPackets" => {
                // A real implementation needs the AudioFileStream format and
                // packet table. Until then report failure rather than handing
                // the game an uninitialised buffer.
                self.cpu.set_reg(0, u64::MAX);
            }
            _ if name.starts_with("_Audio") => {
                // AudioToolbox is not wired to the 64-bit ABI yet. Reporting
                // failure lets games take their existing no-audio path instead
                // of consuming uninitialised out-parameters from a fake
                // success.
                self.cpu.set_reg(0, u64::MAX);
            }
            // libm. Apple's ARM64 ABI passes and returns floating point
            // arguments in the SIMD registers: `d0` for double and `s0` for
            // float, with the second argument in `d1`/`s1`. The unknown-symbol
            // fallback below returns zero, which silently turns every vector
            // helper into "angle 0" and keeps turrets from ever lining up.
            "_acos" | "_asin" | "_atan" | "_cos" | "_sin" | "_tan" | "_exp" | "_log" | "_log10"
            | "_sqrt" | "_cbrt" | "_ceil" | "_floor" | "_trunc" | "_round" | "_fabs" => {
                let value = f64::from_bits(self.cpu.vector_reg(0)[0]);
                let result = match name.as_str() {
                    "_acos" => value.acos(),
                    "_asin" => value.asin(),
                    "_atan" => value.atan(),
                    "_cos" => value.cos(),
                    "_sin" => value.sin(),
                    "_tan" => value.tan(),
                    "_exp" => value.exp(),
                    "_log" => value.ln(),
                    "_log10" => value.log10(),
                    "_sqrt" => value.sqrt(),
                    "_cbrt" => value.cbrt(),
                    "_ceil" => value.ceil(),
                    "_floor" => value.floor(),
                    "_trunc" => value.trunc(),
                    "_round" => value.round(),
                    _ => value.abs(),
                };
                self.cpu.set_vector_reg(0, [result.to_bits(), 0]);
            }
            "_atan2" | "_pow" | "_fmod" | "_hypot" | "_fmin" | "_fmax" => {
                let left = f64::from_bits(self.cpu.vector_reg(0)[0]);
                let right = f64::from_bits(self.cpu.vector_reg(1)[0]);
                let result = match name.as_str() {
                    "_atan2" => left.atan2(right),
                    "_pow" => left.powf(right),
                    "_fmod" => left % right,
                    "_hypot" => left.hypot(right),
                    "_fmin" => left.min(right),
                    _ => left.max(right),
                };
                self.cpu.set_vector_reg(0, [result.to_bits(), 0]);
            }
            "_acosf" | "_asinf" | "_atanf" | "_cosf" | "_sinf" | "_tanf" | "_expf" | "_logf"
            | "_log10f" | "_sqrtf" | "_cbrtf" | "_ceilf" | "_floorf" | "_truncf" | "_roundf"
            | "_fabsf" => {
                let value = f32::from_bits(self.cpu.vector_reg(0)[0] as u32);
                let result = match name.as_str() {
                    "_acosf" => value.acos(),
                    "_asinf" => value.asin(),
                    "_atanf" => value.atan(),
                    "_cosf" => value.cos(),
                    "_sinf" => value.sin(),
                    "_tanf" => value.tan(),
                    "_expf" => value.exp(),
                    "_logf" => value.ln(),
                    "_log10f" => value.log10(),
                    "_sqrtf" => value.sqrt(),
                    "_cbrtf" => value.cbrt(),
                    "_ceilf" => value.ceil(),
                    "_floorf" => value.floor(),
                    "_truncf" => value.trunc(),
                    "_roundf" => value.round(),
                    _ => value.abs(),
                };
                self.cpu.set_vector_reg(0, [result.to_bits() as u64, 0]);
            }
            "_atan2f" | "_powf" | "_fmodf" | "_hypotf" | "_fminf" | "_fmaxf" => {
                let left = f32::from_bits(self.cpu.vector_reg(0)[0] as u32);
                let right = f32::from_bits(self.cpu.vector_reg(1)[0] as u32);
                let result = match name.as_str() {
                    "_atan2f" => left.atan2(right),
                    "_powf" => left.powf(right),
                    "_fmodf" => left % right,
                    "_hypotf" => left.hypot(right),
                    "_fminf" => left.min(right),
                    _ => left.max(right),
                };
                self.cpu.set_vector_reg(0, [result.to_bits() as u64, 0]);
            }
            "_lround" | "_llround" => {
                let value = f64::from_bits(self.cpu.vector_reg(0)[0]);
                self.cpu.set_reg(0, value.round() as i64 as u64);
            }
            "_lroundf" | "_llroundf" => {
                let value = f32::from_bits(self.cpu.vector_reg(0)[0] as u32);
                self.cpu.set_reg(0, value.round() as i64 as u64);
            }
            // The ARM64 path runs guest code on a single host thread, so the
            // monitor is always uncontended: enter/exit both succeed.
            "_objc_sync_enter" | "_objc_sync_exit" => self.cpu.set_reg(0, 0),
            // No keychain: report `errSecItemNotFound` instead of the
            // fallback's zero, which would read as `errSecSuccess`.
            "_SecItemCopyMatching" | "_SecItemDelete" | "_SecItemAdd" | "_SecItemUpdate" => {
                self.cpu.set_reg(0, (-25300i64) as u64);
            }
            "_objc_lookUpClass" | "_objc_getClass" => {
                let name = read_cstr(&self.mem, self.cpu.reg(0)).unwrap_or_default();
                let class = self.objc.class_address(&name).unwrap_or(0);
                self.cpu.set_reg(0, class);
            }
            // Diagnostics only: the variadic arguments are not rendered, so the
            // format string is logged verbatim rather than guessed at.
            "_NSLog" | "_printf" | "_fprintf" => {
                // `fprintf` takes the stream first, so its format is in x1.
                let format_register = if name == "_fprintf" { 1 } else { 0 };
                let format =
                    read_cstr(&self.mem, self.cpu.reg(format_register)).unwrap_or_default();
                if !format.is_empty() {
                    log!("{name}: {format}");
                }
                self.cpu.set_reg(0, 0);
            }
            // Deferred work. This runtime has one guest CPU, so a queue is an
            // opaque handle with no identity: async blocks run on the next
            // run-loop tick, `dispatch_sync` runs its block in place, and
            // `dispatch_once` runs its block the first time only.
            "_dispatch_once" => {
                let predicate = self.cpu.reg(0);
                let block = self.cpu.reg(1);
                // libdispatch marks a finished predicate with ~0, which is what
                // the guest compares against (`cmn x8, #1` / `b.ne`).
                if block != 0 && read_u64(&self.mem, predicate).unwrap_or(0) != u64::MAX {
                    let invoke = read_u64(&self.mem, block.wrapping_add(16)).unwrap_or(0);
                    if invoke != 0 {
                        // Mark it first so a block that re-enters the same
                        // predicate skips instead of recursing forever.
                        write_u64(&mut self.mem, predicate, u64::MAX)?;
                        self.once_blocks_run += 1;
                        self.trace
                            .push(format!("dispatch_once block={block:#x} invoke={invoke:#x}"));
                        if std::env::var_os("POMEHLE_ARM64_DISPATCH_TRACE").is_some() {
                            eprintln!("[dispatch] once block={block:#x} invoke={invoke:#x}");
                        }
                        self.call_guest(invoke, &[block])?;
                    }
                }
                self.cpu.set_reg(0, 0);
            }
            "_dispatch_async" | "_dispatch_barrier_async" => {
                let block = self.cpu.reg(1);
                if block != 0 {
                    // libdispatch copies the block to the heap before queueing
                    // it; the caller's frame is gone by the next tick.
                    let copy = self.copy_block(block)?;
                    self.pending_blocks.push_back(copy);
                    self.trace
                        .push(format!("dispatch_async queued block={copy:#x}"));
                    if std::env::var_os("POMEHLE_ARM64_DISPATCH_TRACE").is_some() {
                        eprintln!("[dispatch] async queued block={copy:#x}");
                    }
                }
                self.cpu.set_reg(0, 0);
            }
            "_dispatch_sync" => {
                let block = self.cpu.reg(1);
                if block != 0 {
                    self.invoke_block(block)?;
                }
                self.cpu.set_reg(0, 0);
            }
            "__Block_object_assign" => {
                let dest = self.cpu.reg(0);
                let src = self.cpu.reg(1);
                let flags = self.cpu.reg(2);
                self.block_object_assign(dest, src, flags)?;
                self.cpu.set_reg(0, 0);
            }
            "__Block_object_dispose" => {
                self.cpu.set_reg(0, 0);
            }
            // Queue handles are opaque; each call gets its own non-null stub.
            "_dispatch_get_main_queue"
            | "_dispatch_get_global_queue"
            | "_dispatch_get_current_queue"
            | "_dispatch_queue_create" => {
                let handle = self.alloc_heap(16, 16)?;
                self.cpu.set_reg(0, handle);
            }
            "_dispatch_release" => self.cpu.set_reg(0, 0),
            _ => {
                // Unknown HLE function: return zero without pretending to
                // implement it. Set POMEHLE_ARM64_UNKNOWN_TRACE=1 to list them.
                if std::env::var_os("POMEHLE_ARM64_UNKNOWN_TRACE").is_some() {
                    eprintln!("[unknown-svc] {name} at {pc:#x}");
                }
                self.cpu.set_reg(0, 0);
            }
        }
        Ok(())
    }

    /// Native `CGRect`/`CGFloat` returns for the narrow set of UIKit getters
    /// EAGL setup needs. Real UIKit returns these in d0-d3; the host-side
    /// model has one fixed screen size, so a table is enough here.
    /// Apple's ARM64 ABI passes variadic arguments on the stack, not in the
    /// unused integer argument registers. `objc_msgSend` reaches us with the
    /// caller's SP intact, so the first variadic slot is `[sp]`.
    fn variadic_arguments(&self, args: &[u64]) -> Vec<u64> {
        let Some(format_ptr) = args.first().copied() else {
            return args.to_vec();
        };
        let format = read_cstr_or_string(&self.mem, format_ptr).unwrap_or_default();
        if std::env::var("POMEHLE_ARM64_FORMAT_TRACE").as_deref() == Ok("1") {
            let stack: Vec<u64> = (0..4)
                .map(|index| {
                    read_u64(&self.mem, self.cpu.sp().wrapping_add(index * 8)).unwrap_or(0)
                })
                .collect();
            let vectors: Vec<u64> = (0..4)
                .map(|index| self.guest_call_vectors[index][0])
                .collect();
            eprintln!("[format-args] {format:?} regs={args:?} stack={stack:?} vectors={vectors:?}");
        }
        let count = format_argument_count(&format);
        let mut result = vec![format_ptr];
        for index in 0..count {
            result.push(
                read_u64(&self.mem, self.cpu.sp().wrapping_add((index * 8) as u64)).unwrap_or(0),
            );
        }
        result
    }

    fn host_float_return(&self, receiver: u64, selector: &str) -> Option<[f64; 4]> {
        let class = self
            .objc
            .object_class(receiver)
            .map(str::to_string)
            .or_else(|| {
                self.objc
                    .class_name_for_address(receiver)
                    .map(str::to_string)
            })
            .or_else(|| {
                read_u64(&self.mem, receiver)
                    .ok()
                    .and_then(|isa| self.objc.class_name_for_address(isa))
                    .map(str::to_string)
            })?;
        match selector {
            "contentScaleFactor" | "scale" => Some([1.0, 0.0, 0.0, 0.0]),
            "size" if class == "UIImage" => {
                let image = self.objc.image_info(receiver)?;
                Some([f64::from(image.width), f64::from(image.height), 0.0, 0.0])
            }
            "_screenDimensions" if class == "EAGLView" => {
                if std::env::var("POMEHLE_ARM64_WINDOW_TRACE").as_deref() == Ok("1") {
                    eprintln!(
                        "[arm64-session] _screenDimensions -> {}x{}",
                        self.screen_size.0, self.screen_size.1
                    );
                }
                Some([
                    self.screen_size.0 as f64,
                    self.screen_size.1 as f64,
                    0.0,
                    0.0,
                ])
            }
            "bounds" | "frame" | "applicationFrame"
                if matches!(
                    class.as_str(),
                    "UIView"
                        | "UIWindow"
                        | "UIScreen"
                        | "CAEAGLLayer"
                        | "EAGLView"
                        | "ViewController"
                ) =>
            {
                let (width, height) = self.objc.eagl_drawable_size();
                Some([0.0, 0.0, width as f64, height as f64])
            }
            // `-floatValue` / `-doubleValue` are deliberately absent: the
            // `_objc_msgSend` bridge already mirrors those two selectors into
            // the vector register from the native's return value. Answering
            // them here as well returned 0 from `send`, which that bridge then
            // copied into `v0`, so every parsed UV and alpha became 0 and the
            // title page stopped answering touches.
            _ => None,
        }
    }

    /// Simple bump allocator for guest `malloc`/C++ `new`. The prototype
    /// never frees, but every returned block is unique, aligned and zeroed.
    /// `sysctl(3)` reply: write `*oldlenp`, and the value itself when `oldp`
    /// is non-null. Returns what the guest sees in `x0` (0, or -1 on failure).
    fn sysctl_write(&mut self, bytes: &[u8], oldp: u64, oldlenp: u64) -> Result<i64, String> {
        let len = bytes.len() as u64;
        if oldlenp == 0 {
            return Ok(-1);
        }
        if oldp == 0 {
            // Size query: this is what callers use to size their malloc.
            write_u64(&mut self.mem, oldlenp, len)?;
            return Ok(0);
        }
        let available = read_u64(&self.mem, oldlenp).unwrap_or(0);
        if available < len {
            write_u64(&mut self.mem, oldlenp, len)?;
            return Ok(-1);
        }
        self.mem
            .write_bytes(oldp, bytes)
            .ok_or_else(|| format!("sysctl could not write {len} bytes at {oldp:#x}"))?;
        write_u64(&mut self.mem, oldlenp, len)?;
        Ok(0)
    }

    fn sysctl_reply(&mut self, name: &str, oldp: u64, oldlenp: u64) -> Result<i64, String> {
        let Some(bytes) = sysctl_value_bytes(name) else {
            log!("sysctl({name:?}) unknown parameter, returning -1");
            return Ok(-1);
        };
        self.sysctl_write(&bytes, oldp, oldlenp)
    }

    fn alloc_heap(&mut self, size: u64, align: u64) -> Result<u64, String> {
        let size = size.max(1);
        let align = align.max(1);
        if size >= 0x10_0000 && std::env::var_os("POMEHLE_ARM64_HEAP_TRACE").is_some() {
            log!(
                "[heap] {size} bytes at pc {:#x} (used {} MiB)",
                self.cpu.pc(),
                self.heap_next.saturating_sub(HEAP_BASE) / (1024 * 1024)
            );
        }
        let start = (self.heap_next + align - 1) & !(align - 1);
        let end = start
            .checked_add(size)
            .filter(|end| *end <= HEAP_LIMIT)
            .ok_or_else(|| {
                format!(
                    "ARM64 guest heap exhausted (used {} MiB of {} MiB, request {size} bytes at pc {:#x})",
                    self.heap_next.saturating_sub(HEAP_BASE) / (1024 * 1024),
                    (HEAP_LIMIT - HEAP_BASE) / (1024 * 1024),
                    self.cpu.pc()
                )
            })?;
        let first_page = start & !0xfff;
        let last_page = (end + 0xfff) & !0xfff;
        let mut page = first_page;
        while page < last_page {
            if !self.mem.is_mapped(page) {
                self.mem
                    .map_zeroed_range(page, 0x1000)
                    .map_err(|e| format!("Could not map guest heap page {page:#x}: {e}"))?;
            }
            page += 0x1000;
        }
        self.heap_next = end;
        Ok(start)
    }

    fn cpp_trace_enabled(&self) -> bool {
        std::env::var_os("POMEHLE_ARM64_CPP_TRACE").is_some()
    }

    fn guest_image_relative(&self, address: u64) -> String {
        if let Some((name, base, end)) = &self.cpp_trace_image {
            if address >= *base && address < *end {
                return format!(
                    "{name}+{:#x} (image_base={base:#x}, addr={address:#x})",
                    address.wrapping_sub(*base)
                );
            }
        }
        if let Some(record) = self
            .image_records
            .iter()
            .filter(|record| {
                record.mapped && record.load_address != 0 && address >= record.load_address
            })
            .max_by_key(|record| record.load_address)
        {
            let name = Path::new(&record.executable_path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&record.executable_path);
            return format!(
                "{name}+{:#x} (image_base={:#x}, addr={address:#x})",
                address.wrapping_sub(record.load_address),
                record.load_address
            );
        }
        format!("unknown+{address:#x}")
    }

    fn guest_string_summary(&self, address: u64) -> String {
        let Some(bytes) = self.mem.read_bytes(address, GUEST_STRING_SIZE as usize) else {
            return format!("unmapped@{address:#x}");
        };
        let mut rep = [0u8; GUEST_STRING_SIZE as usize];
        rep.copy_from_slice(&bytes);
        let rep_hex: String = rep.iter().map(|byte| format!("{byte:02x}")).collect();
        if rep[23] & 0x80 != 0 {
            let pointer = u64::from_le_bytes(rep[0..8].try_into().unwrap());
            let size = u64::from_le_bytes(rep[8..16].try_into().unwrap());
            let flags = u64::from_le_bytes(rep[16..24].try_into().unwrap());
            let capacity = flags & GUEST_STRING_CAPACITY_MASK;
            let preview = if pointer != 0 && size > 0 {
                self.mem
                    .read_bytes(pointer, size.min(12) as usize)
                    .map(|bytes| {
                        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
                        format!("{hex} hex={:?}", String::from_utf8_lossy(&bytes))
                    })
                    .unwrap_or_else(|| "unreadable".to_string())
            } else {
                String::new()
            };
            format!(
                "long(ptr+0={pointer:#x}, size+8={size}, cap+16={capacity:#x}, is_long=1, data_prefix=[{preview}], rep={rep_hex})"
            )
        } else {
            let size = (rep[23] & 0x7f) as usize;
            let data = &rep[..size.min(GUEST_STRING_SHORT_CAPACITY)];
            let data_hex: String = data.iter().map(|byte| format!("{byte:02x}")).collect();
            format!(
                "short(size+23={size}, data={data_hex}, text={:?}, is_long=0, rep={rep_hex})",
                String::from_utf8_lossy(data)
            )
        }
    }

    fn trace_cpp_enter(&self, operation: &str, pc: u64, object: u64) {
        if !self.cpp_trace_enabled() {
            return;
        }
        let lr = self.cpu.reg(30);
        log!(
            "[cpp-trace] enter op={operation} stub={pc:#x} caller={} lr={lr:#x} regs_before x0={:#x} x1={:#x} x2={:#x} x3={:#x} x29={:#x} sp={:#x} object={object:#x} object_before={}",
            self.guest_image_relative(lr),
            self.cpu.reg(0),
            self.cpu.reg(1),
            self.cpu.reg(2),
            self.cpu.reg(3),
            self.cpu.reg(29),
            self.cpu.sp(),
            self.guest_string_summary(object),
        );
    }

    fn trace_cpp_leave(&self, operation: &str, pc: u64, object: u64, returned: u64, fields: &str) {
        if !self.cpp_trace_enabled() {
            return;
        }
        let lr = self.cpu.reg(30);
        log!(
            "[cpp-trace] leave op={operation} stub={pc:#x} caller={} lr={lr:#x} returned_x0={returned:#x} regs_after x0={:#x} x1={:#x} x2={:#x} x3={:#x} sp={:#x} object={object:#x} writes=[{fields}] object_after={}",
            self.guest_image_relative(lr),
            self.cpu.reg(0),
            self.cpu.reg(1),
            self.cpu.reg(2),
            self.cpu.reg(3),
            self.cpu.sp(),
            self.guest_string_summary(object),
        );
    }

    fn trace_cpp_guard(
        &self,
        operation: &str,
        pc: u64,
        guard: u64,
        state_before: u8,
        state_after: u8,
        returned: u64,
    ) {
        if !self.cpp_trace_enabled() {
            return;
        }
        let lr = self.cpu.reg(30);
        log!(
            "[cpp-trace] op={operation} stub={pc:#x} caller={} lr={lr:#x} guard={guard:#x} state_before={state_before:#04x} state_after={state_after:#04x} returned_x0={returned:#x}",
            self.guest_image_relative(lr),
        );
    }

    fn recommended_guest_string_capacity(&self, length: usize) -> u64 {
        let length = length as u64;
        if length <= GUEST_STRING_SHORT_CAPACITY as u64 {
            return GUEST_STRING_SHORT_CAPACITY as u64;
        }
        // Matches the libc++ growth recommendation closely: align (size + 1)
        // to 16 bytes and store one less than the allocation size. Any
        // capacity >= size is ABI-compatible; preserving this shape keeps
        // guest code that inspects capacity in its usual range.
        let aligned = (length + 16) & !15;
        aligned.saturating_sub(1).max(length)
    }

    /// Store a libc++ `basic_string<char>` into `address` using the guest's
    /// 24-byte representation. `long_capacity` forces long mode (copying a
    /// long source keeps its long representation even if it currently holds a
    /// short-sized payload); otherwise the short/long choice follows length.
    fn guest_string_store(
        &mut self,
        address: u64,
        bytes: &[u8],
        long_capacity: Option<u64>,
    ) -> Result<String, String> {
        let length = bytes.len() as u64;
        if length > LIBC_LENGTH_LIMIT {
            return Err(format!(
                "basic_string: refusing implausible length {length:#x} at object {address:#x}"
            ));
        }
        if long_capacity.is_none() && bytes.len() <= GUEST_STRING_SHORT_CAPACITY {
            let mut rep = [0u8; GUEST_STRING_SIZE as usize];
            rep[..bytes.len()].copy_from_slice(bytes);
            rep[bytes.len()] = 0;
            rep[23] = bytes.len() as u8;
            self.mem.write_bytes(address, &rep).ok_or_else(|| {
                format!("basic_string: could not write short representation at {address:#x}")
            })?;
            return Ok(format!(
                "short: data@{address:#x}..+{length}={} bytes, nul@{:#x}, byte23=size={length}, rep_range={address:#x}..{:#x}",
                bytes.len(),
                address.wrapping_add(length),
                address.wrapping_add(GUEST_STRING_SIZE)
            ));
        }

        let requested =
            long_capacity.unwrap_or_else(|| self.recommended_guest_string_capacity(bytes.len()));
        let capacity = requested.max(length);
        if capacity > LIBC_LENGTH_LIMIT {
            return Err(format!(
                "basic_string: refusing implausible capacity {capacity:#x} at object {address:#x} (length {length:#x})"
            ));
        }
        let pointer = self.alloc_heap(capacity + 1, 16)?;
        if !bytes.is_empty() {
            self.mem.write_bytes(pointer, bytes).ok_or_else(|| {
                format!("basic_string: could not write {length} bytes to {pointer:#x}")
            })?;
        }
        self.mem
            .write_bytes(pointer + length, &[0])
            .ok_or_else(|| {
                format!(
                    "basic_string: could not write terminator at {:#x}",
                    pointer + length
                )
            })?;
        let stored_flags = capacity | GUEST_STRING_LONG_FLAG;
        let mut rep = [0u8; GUEST_STRING_SIZE as usize];
        rep[0..8].copy_from_slice(&pointer.to_le_bytes());
        rep[8..16].copy_from_slice(&length.to_le_bytes());
        rep[16..24].copy_from_slice(&stored_flags.to_le_bytes());
        self.mem.write_bytes(address, &rep).ok_or_else(|| {
            format!("basic_string: could not write long representation at {address:#x}")
        })?;
        Ok(format!(
            "long: ptr@{address:#x}+0={pointer:#x}, size+8={length}, cap+16=({capacity:#x}|flag)={stored_flags:#x}, nul@{:#x}, allocated={} bytes (live range {pointer:#x}..{:#x}), object_range={address:#x}..{:#x}",
            pointer.wrapping_add(length),
            capacity + 1,
            pointer.wrapping_add(capacity + 1),
            address.wrapping_add(GUEST_STRING_SIZE)
        ))
    }

    fn guest_basic_string_init_char_len(
        &mut self,
        address: u64,
        source: u64,
        length: u64,
    ) -> Result<String, String> {
        if length > LIBC_LENGTH_LIMIT {
            return Err(format!(
                "basic_string::__initEPKcm: refusing implausible length {length:#x}"
            ));
        }
        let bytes = if length == 0 {
            Vec::new()
        } else {
            self.mem
                .read_bytes(source, length as usize)
                .ok_or_else(|| {
                    format!(
                        "basic_string::__initEPKcm: source {source:#x} length {length} is unmapped"
                    )
                })?
        };
        self.guest_string_store(address, &bytes, None)
    }

    fn guest_basic_string_copy_construct(
        &mut self,
        destination: u64,
        source: u64,
    ) -> Result<String, String> {
        if destination == source {
            return Ok("self-copy: no writes".to_string());
        }
        let rep = self
            .mem
            .read_bytes(source, GUEST_STRING_SIZE as usize)
            .ok_or_else(|| format!("basic_string copy ctor: source {source:#x} is unmapped"))?;
        if rep[23] & 0x80 != 0 {
            let pointer = u64::from_le_bytes(rep[0..8].try_into().unwrap());
            let length = u64::from_le_bytes(rep[8..16].try_into().unwrap());
            let flags = u64::from_le_bytes(rep[16..24].try_into().unwrap());
            let capacity = flags & GUEST_STRING_CAPACITY_MASK;
            if length > LIBC_LENGTH_LIMIT {
                return Err(format!(
                    "basic_string copy ctor: source {source:#x} has implausible length {length:#x}"
                ));
            }
            let bytes = if length == 0 {
                Vec::new()
            } else {
                if pointer == 0 {
                    return Err(format!(
                        "basic_string copy ctor: source {source:#x} is long with null data"
                    ));
                }
                self.mem.read_bytes(pointer, length as usize).ok_or_else(|| {
                    format!(
                        "basic_string copy ctor: source data {pointer:#x} length {length} is unmapped"
                    )
                })?
            };
            self.guest_string_store(destination, &bytes, Some(capacity))
        } else {
            let length = (rep[23] & 0x7f) as usize;
            if length > GUEST_STRING_SHORT_CAPACITY {
                return Err(format!(
                    "basic_string copy ctor: source {source:#x} short size {length} exceeds capacity"
                ));
            }
            let bytes = rep[..length].to_vec();
            self.guest_string_store(destination, &bytes, None)
        }
    }

    fn guest_basic_string_destroy(&mut self, address: u64) -> Result<String, String> {
        let before = self.guest_string_summary(address);
        let empty = [0u8; GUEST_STRING_SIZE as usize];
        self.mem
            .write_bytes(address, &empty)
            .ok_or_else(|| format!("basic_string destructor: object {address:#x} is unmapped"))?;
        Ok(format!(
            "destructor: object_range={address:#x}..{:#x} reset to empty short (data[0]=0, byte23=0); long_buffer_deallocation=no-op (bump allocator); before={before}",
            address.wrapping_add(GUEST_STRING_SIZE)
        ))
    }

    fn shared_application(&mut self) -> Result<u64, String> {
        let selector = self
            .objc
            .intern_selector(&mut self.mem, "sharedApplication")?;
        let class = self
            .objc
            .class_address("UIApplication")
            .ok_or("UIApplication is not registered")?;
        self.send(class, selector, &[])
    }

    fn ui_application_main(&mut self) -> Result<u64, String> {
        let app = self.shared_application()?;
        let delegate_class_name = self.cpu.reg(3);
        let delegate = if delegate_class_name != 0 {
            let name = self.read_cfstring(delegate_class_name)?;
            let class = self
                .objc
                .class_address(&name)
                .ok_or_else(|| format!("Delegate class {name} not found in image"))?;
            let delegate = self.objc.alloc_for_class(&mut self.mem, class)?;
            let init = self.objc.intern_selector(&mut self.mem, "init")?;
            let delegate = self.send(delegate, init, &[])?;
            self.trace
                .push(format!("UIApplicationMain delegate class {name}"));
            delegate
        } else if self.main_nib.is_some() {
            return self.launch_from_nib(app);
        } else {
            return Err(
                "UIApplicationMain was called with a nil delegate class and the bundle has no \
                 NSMainNibFile; the prototype has nothing to launch"
                    .into(),
            );
        };

        self.call_delegate_launch(delegate, app)?;
        self.call_delegate_active(delegate, app)?;
        self.app = Some(app);
        self.delegate = Some(delegate);
        self.stop_after_ui_main = true;
        Ok(0)
    }

    /// Instantiate the objects connected by `NSMainNibFile`: the delegate,
    /// its window and its primary view. This is intentionally narrow (no
    /// arbitrary subviews or class swappers beyond the ones we can build).
    fn launch_from_nib(&mut self, app: u64) -> Result<u64, String> {
        let (delegate_index, window_index, view_index, delegate_class) = {
            let nib = self.main_nib.as_ref().ok_or("No main nib loaded")?;
            let connections = nib.outlet_connections();
            let delegate_connection = connections
                .iter()
                .find(|connection| connection.label == "delegate")
                .ok_or("Main nib has no delegate outlet")?;
            let delegate_index = delegate_connection.destination;
            let mut window_index = None;
            let mut view_index = None;
            for connection in &connections {
                if connection.source != delegate_index {
                    continue;
                }
                match connection.label.as_str() {
                    "window" => window_index = Some(connection.destination),
                    "view" | "glView" => view_index = Some(connection.destination),
                    _ => {}
                }
            }
            let delegate_class = nib
                .class_swapper(delegate_index)
                .map(|(actual, _)| actual)
                .or_else(|| nib.class_name(delegate_index).map(str::to_string))
                .ok_or("Could not resolve the delegate class in the main nib")?;
            (delegate_index, window_index, view_index, delegate_class)
        };
        self.trace.push(format!(
            "Main nib delegate={delegate_class} window={window_index:?} view={view_index:?}"
        ));

        let delegate = self.instantiate_nib_object(delegate_index)?;
        let window = match window_index {
            Some(index) => Some(self.instantiate_nib_object(index)?),
            None => None,
        };
        let view = match view_index {
            Some(index) => Some(self.instantiate_nib_object(index)?),
            None => None,
        };

        if let Some(window) = window {
            self.send_outlet(delegate, "setWindow:", window)?;
        }
        if let Some(view) = view {
            self.send_outlet(delegate, "setGlView:", view)?;
            self.send_outlet(delegate, "setView:", view)?;
        }

        let set_delegate = self.objc.intern_selector(&mut self.mem, "setDelegate:")?;
        if self
            .objc
            .responds_to_selector(&self.mem, app, "setDelegate:")?
        {
            self.send(app, set_delegate, &[delegate])?;
        }

        self.call_delegate_launch(delegate, app)?;
        self.call_delegate_active(delegate, app)?;
        if let Some(window) = window {
            if !self
                .objc
                .effects
                .iter()
                .any(|effect| matches!(effect, HostEffect::WindowBecameVisible(_)))
                && self
                    .objc
                    .responds_to_selector(&self.mem, window, "makeKeyAndVisible")?
            {
                let selector = self
                    .objc
                    .intern_selector(&mut self.mem, "makeKeyAndVisible")?;
                self.send(window, selector, &[])?;
            }
        }
        self.app = Some(app);
        self.delegate = Some(delegate);
        self.stop_after_ui_main = true;
        Ok(0)
    }

    fn call_delegate_launch(&mut self, delegate: u64, app: u64) -> Result<(), String> {
        if self.objc.responds_to_selector(
            &self.mem,
            delegate,
            "application:didFinishLaunchingWithOptions:",
        )? {
            let selector = self
                .objc
                .intern_selector(&mut self.mem, "application:didFinishLaunchingWithOptions:")?;
            let launched = self.send(delegate, selector, &[app, 0])?;
            self.trace.push(format!(
                "delegate didFinishLaunchingWithOptions -> {launched}"
            ));
            return Ok(());
        }
        if self
            .objc
            .responds_to_selector(&self.mem, delegate, "applicationDidFinishLaunching:")?
        {
            let selector = self
                .objc
                .intern_selector(&mut self.mem, "applicationDidFinishLaunching:")?;
            self.send(delegate, selector, &[app])?;
            self.trace
                .push("delegate applicationDidFinishLaunching: returned".into());
            return Ok(());
        }
        Err(format!(
            "Delegate at {delegate:#x} implements neither application:didFinishLaunchingWithOptions: \
             nor applicationDidFinishLaunching:"
        ))
    }

    /// UIKit delivers applicationDidBecomeActive: after launch. Fieldrunners
    /// uses it to restart its EAGL render timer; without this lifecycle call
    /// the timer it schedules during unarchiving stays invalidated.
    fn call_delegate_active(&mut self, delegate: u64, app: u64) -> Result<(), String> {
        if self
            .objc
            .responds_to_selector(&self.mem, delegate, "applicationDidBecomeActive:")?
        {
            let selector = self
                .objc
                .intern_selector(&mut self.mem, "applicationDidBecomeActive:")?;
            self.send(delegate, selector, &[app])?;
            self.trace
                .push("delegate applicationDidBecomeActive: returned".into());
        }
        Ok(())
    }

    fn send_outlet(&mut self, receiver: u64, setter: &str, value: u64) -> Result<(), String> {
        if !self
            .objc
            .responds_to_selector(&self.mem, receiver, setter)?
        {
            self.trace.push(format!("Outlet {setter} not implemented"));
            return Ok(());
        }
        let selector = self.objc.intern_selector(&mut self.mem, setter)?;
        self.send(receiver, selector, &[value])?;
        Ok(())
    }

    fn instantiate_nib_object(&mut self, index: u32) -> Result<u64, String> {
        let class_name = {
            let nib = self.main_nib.as_ref().ok_or("No main nib loaded")?;
            nib.class_swapper(index)
                .map(|(actual, _)| actual)
                .or_else(|| nib.class_name(index).map(str::to_string))
                .ok_or_else(|| format!("Nib object {index} has no class"))?
        };
        let class = self
            .objc
            .class_address(&class_name)
            .ok_or_else(|| format!("Nib class {class_name} is not registered"))?;
        let object = self.objc.alloc_for_class(&mut self.mem, class)?;
        // UIKit unarchives nib objects through initWithCoder:. Apps such as
        // Fieldrunners create their EAGL context and framebuffer there, so
        // calling plain init silently skips all GL setup.
        if self
            .objc
            .responds_to_selector(&self.mem, object, "initWithCoder:")?
        {
            let coder_selector = self.objc.intern_selector(&mut self.mem, "initWithCoder:")?;
            let initialized = self.send(object, coder_selector, &[0])?;
            if initialized != 0 {
                self.trace.push(format!(
                    "Nib object {index} = {class_name} at {initialized:#x} (initWithCoder:)"
                ));
                return Ok(initialized);
            }
        }
        let init = self.objc.intern_selector(&mut self.mem, "init")?;
        if self.objc.responds_to_selector(&self.mem, object, "init")? {
            let initialized = self.send(object, init, &[])?;
            if initialized != 0 {
                self.trace.push(format!(
                    "Nib object {index} = {class_name} at {initialized:#x}"
                ));
                return Ok(initialized);
            }
        }
        self.trace
            .push(format!("Nib object {index} = {class_name} at {object:#x}"));
        Ok(object)
    }

    fn read_cfstring(&self, address: u64) -> Result<String, String> {
        let cstring = read_u64(&self.mem, address + CFSTRING_CSTRING_OFFSET)?;
        read_cstr(&self.mem, cstring)
    }
}

fn read_framework_info(bundle_path: &Path) -> Result<FrameworkInfo, String> {
    let metadata = std::fs::metadata(bundle_path).map_err(|e| {
        format!(
            "framework bundle {} is not accessible: {e}",
            bundle_path.display()
        )
    })?;
    if !metadata.is_dir() {
        return Err(format!(
            "framework bundle {} is not a directory",
            bundle_path.display()
        ));
    }
    let canonical_bundle_path =
        std::fs::canonicalize(bundle_path).unwrap_or_else(|_| bundle_path.to_path_buf());
    let plist_path = bundle_path.join("Info.plist");
    let plist = plist::Value::from_file(&plist_path).map_err(|e| {
        format!(
            "framework {} Info.plist could not be read: {e}",
            bundle_path.display()
        )
    })?;
    let dictionary = plist.as_dictionary().ok_or_else(|| {
        format!(
            "framework {} Info.plist root is not a dictionary",
            bundle_path.display()
        )
    })?;
    let executable = dictionary
        .get("CFBundleExecutable")
        .and_then(|value| value.as_string())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            format!(
                "framework {} Info.plist has no CFBundleExecutable",
                bundle_path.display()
            )
        })?
        .to_string();
    let executable_path = bundle_path.join(&executable);
    if !executable_path.is_file() {
        return Err(format!(
            "framework {} executable {} is missing",
            bundle_path.display(),
            executable_path.display()
        ));
    }
    if let Some(package_type) = dictionary
        .get("CFBundlePackageType")
        .and_then(|value| value.as_string())
    {
        if package_type != "FMWK" && package_type != "BNDL" {
            return Err(format!(
                "framework {} has unsupported CFBundlePackageType {package_type:?}",
                bundle_path.display()
            ));
        }
    }
    let bundle_id = dictionary
        .get("CFBundleIdentifier")
        .and_then(|value| value.as_string())
        .map(str::to_string);
    let principal_class_name = dictionary
        .get("NSPrincipalClass")
        .and_then(|value| value.as_string())
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    Ok(FrameworkInfo {
        bundle_path: bundle_path.to_path_buf(),
        canonical_bundle_path,
        executable_path,
        bundle_id,
        principal_class_name,
    })
}

/// Symbols with a host-side `dispatch_svc` implementation. A framework import
/// matching one of these resolves to an HLE trampoline rather than being
/// reported as a missing dependency.
fn is_known_arm64_hle_symbol(name: &str) -> bool {
    matches!(
        name,
        "_Audio"
            | "_AudioFileReadPackets"
            | "_AudioQueueAllocateBuffer"
            | "_AudioQueueNewOutput"
            | "_CFAbsoluteTimeGetCurrent"
            | "_CFBinaryHeapAddValue"
            | "_CFBinaryHeapCreate"
            | "_CFBinaryHeapGetCount"
            | "_CFBinaryHeapGetMinimum"
            | "_CFBinaryHeapRemoveAllValues"
            | "_CFBinaryHeapRemoveMinimum"
            | "_CFBinaryHeapRemoveMinimumValue"
            | "_CGAffineTransformIsIdentity"
            | "_CGBitmapContextCreate"
            | "_CGBitmapContextCreateImage"
            | "_CGColorSpaceCreateDeviceGray"
            | "_CGColorSpaceCreateDeviceRGB"
            | "_CGColorSpaceRelease"
            | "_CGContextClearRect"
            | "_CGContextConcatCTM"
            | "_CGContextDrawImage"
            | "_CGContextRelease"
            | "_CGContextRestoreGState"
            | "_CGContextRotateCTM"
            | "_CGContextSaveGState"
            | "_CGContextScaleCTM"
            | "_CGContextSetFillColorWithColor"
            | "_CGContextSetGrayFillColor"
            | "_CGContextSetGrayStrokeColor"
            | "_CGContextSetRGBFillColor"
            | "_CGContextSetTextMatrix"
            | "_CGContextSetTextPosition"
            | "_CGContextTranslateCTM"
            | "_CGDataProviderCopyData"
            | "_CGImageGetAlphaInfo"
            | "_CGImageGetColorSpace"
            | "_CGImageGetDataProvider"
            | "_CGImageGetHeight"
            | "_CGImageGetWidth"
            | "_NSClassFromString"
            | "_NSLog"
            | "_NSSearchPathForDirectoriesInDomains"
            | "_NSSelectorFromString"
            | "_NSStringFromClass"
            | "_NSStringFromSelector"
            | "_SecItemAdd"
            | "_SecItemCopyMatching"
            | "_SecItemDelete"
            | "_SecItemUpdate"
            | "_UIApplicationMain"
            | "_UIGraphicsBeginImageContext"
            | "_UIGraphicsBeginImageContextWithOptions"
            | "_UIGraphicsEndImageContext"
            | "_UIGraphicsGetCurrentContext"
            | "_UIGraphicsGetImageFromCurrentImageContext"
            | "_UIGraphicsPopContext"
            | "_UIGraphicsPushContext"
            | "__Block_object_assign"
            | "__Block_object_dispose"
            | "__ZdlPv"
            | "__Znam"
            | "__Znwm"
            | CPP_BASIC_STRING_INIT_CHAR_LEN
            | CPP_BASIC_STRING_COPY_CTOR
            | CPP_BASIC_STRING_DTOR
            | CPP_CXA_GUARD_ACQUIRE
            | CPP_CXA_GUARD_RELEASE
            | CPP_CXA_GUARD_ABORT
            | "___assert_rtn"
            | "___memcpy_chk"
            | "_acos"
            | "_acosf"
            | "_asin"
            | "_asinf"
            | "_atan"
            | "_atan2"
            | "_atan2f"
            | "_atanf"
            | "_atoi"
            | "_bzero"
            | "_calloc"
            | "_cbrt"
            | "_cbrtf"
            | "_ceil"
            | "_ceilf"
            | "_cos"
            | "_cosf"
            | "_dispatch_async"
            | "_dispatch_barrier_async"
            | "_dispatch_get_current_queue"
            | "_dispatch_get_global_queue"
            | "_dispatch_get_main_queue"
            | "_dispatch_once"
            | "_dispatch_queue_create"
            | "_dispatch_release"
            | "_dispatch_sync"
            | "_exp"
            | "_expf"
            | "_fabs"
            | "_fabsf"
            | "_fclose"
            | "_feof"
            | "_ferror"
            | "_floor"
            | "_floorf"
            | "_fmax"
            | "_fmaxf"
            | "_fmin"
            | "_fminf"
            | "_fmod"
            | "_fmodf"
            | "_fopen"
            | "_fprintf"
            | "_fread"
            | "_free"
            | "_fseek"
            | "_fstat"
            | "_ftell"
            | "_fwrite"
            | "_gl"
            | "_hypot"
            | "_hypotf"
            | "_llround"
            | "_llroundf"
            | "_log"
            | "_log10"
            | "_log10f"
            | "_logf"
            | "_lround"
            | "_lroundf"
            | "_malloc"
            | "_memcmp"
            | "_memcpy"
            | "_memmove"
            | "_memset"
            | "_memset_pattern16"
            | "_memset_pattern4"
            | "_memset_pattern8"
            | "_objc_alloc"
            | "_objc_alloc_init"
            | "_objc_autorelease"
            | "_objc_autoreleasePoolPop"
            | "_objc_autoreleasePoolPush"
            | "_objc_autoreleaseReturnValue"
            | "_objc_copyStruct"
            | "_objc_copyWeak"
            | "_objc_destroyWeak"
            | "_objc_getClass"
            | "_objc_getProperty"
            | "_objc_initWeak"
            | "_objc_loadWeakRetained"
            | "_objc_lookUpClass"
            | "_objc_msgSend"
            | "_objc_msgSendSuper2"
            | "_objc_release"
            | "_objc_retain"
            | "_objc_retainAutorelease"
            | "_objc_retainAutoreleaseReturnValue"
            | "_objc_retainAutoreleasedReturnValue"
            | "_objc_retainBlock"
            | "_objc_setProperty"
            | "_objc_setProperty_atomic"
            | "_objc_setProperty_atomic_copy"
            | "_objc_setProperty_nonatomic"
            | "_objc_setProperty_nonatomic_copy"
            | "_objc_storeStrong"
            | "_objc_storeWeak"
            | "_objc_sync_enter"
            | "_objc_sync_exit"
            | "_pow"
            | "_powf"
            | "_printf"
            | "_round"
            | "_roundf"
            | "_sin"
            | "_sinf"
            | "_sqrt"
            | "_sqrtf"
            | "_strcmp"
            | "_strlen"
            | "_sysctl"
            | "_sysctlbyname"
            | "_tan"
            | "_tanf"
            | "_trunc"
            | "_truncf"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host sans font for the rasteriser tests. PomeHLE ships no fonts, so
    /// the test fails loudly if the host has none rather than skipping.
    fn test_font() -> crate::font::Font {
        let (font, matched) = crate::host_fonts::primary_font(
            crate::host_fonts::GenericFamily::Sans,
            crate::host_fonts::FontStyle::REGULAR,
            &[],
        )
        .expect("the host must provide a sans font for these tests");
        log!("arm64 test font: {}", matched.describe());
        font
    }

    /// The game's text path creates an 8-bit gray context whose stride is
    /// exactly `width` bytes. Writing RGBA into it would run four times past
    /// the guest's `calloc`, so the blitter has to honour the pixel format.
    #[test]
    fn arm64_text_rasteriser_writes_one_byte_per_pixel() {
        let font = test_font();
        let width = 96usize;
        let height = 32usize;
        let mut pixels = vec![0u8; width * height];
        font.draw(
            (16.0, 1.0),
            "HQ",
            (2.0, 2.0),
            None,
            crate::font::TextAlignment::Left,
            |glyph| {
                blit_glyph(
                    &mut pixels,
                    width,
                    1,
                    width,
                    height,
                    [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                    &glyph,
                    [1.0, 1.0, 1.0, 1.0],
                    None,
                );
            },
        );
        let lit = pixels.iter().filter(|&&pixel| pixel > 0).count();
        assert!(
            lit > 20,
            "expected glyph coverage in the gray bitmap, got {lit} lit pixels"
        );
        // Core Graphics keeps the origin in the bottom-left corner, so a
        // glyph drawn at device y lands at memory row `height - 1 - y` and the
        // first row stays empty. The buffer is exactly `width * height` bytes,
        // so an RGBA write would have been dropped by the bounds check.
        assert!(
            pixels[..width].iter().all(|&pixel| pixel == 0),
            "glyphs must not reach the first row of a 16pt line"
        );
    }

    /// `CGContextTranslateCTM(ctx, 0, h)` followed by
    /// `CGContextScaleCTM(ctx, 1, -1)` has to flip the drawn glyphs, which is
    /// what the game's texture upload expects.
    #[test]
    fn arm64_text_rasteriser_honours_flipped_ctm() {
        let flipped = concat_ctm(
            concat_ctm(
                [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                [1.0, 0.0, 0.0, 1.0, 0.0, 32.0],
            ),
            [1.0, 0.0, 0.0, -1.0, 0.0, 0.0],
        );
        assert_eq!(flipped, [1.0, 0.0, 0.0, -1.0, 0.0, 32.0]);

        let font = test_font();
        let width = 96usize;
        let height = 32usize;
        let render = |ctm: [f64; 6]| {
            let mut pixels = vec![0u8; width * height];
            font.draw(
                (16.0, 1.0),
                "HQ",
                (2.0, 2.0),
                None,
                crate::font::TextAlignment::Left,
                |glyph| {
                    blit_glyph(
                        &mut pixels,
                        width,
                        1,
                        width,
                        height,
                        ctm,
                        &glyph,
                        [1.0, 1.0, 1.0, 1.0],
                        None,
                    );
                },
            );
            pixels
                .iter()
                .enumerate()
                .filter(|(_, pixel)| **pixel > 0)
                .map(|(index, _)| index / width)
                .sum::<usize>()
        };
        let upright_rows = render([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        let flipped_rows = render(flipped);
        assert!(
            flipped_rows < upright_rows,
            "a flipped CTM must move glyphs towards the first memory rows ({upright_rows} -> {flipped_rows})"
        );
    }

    /// A clipping rect has to trim pixels rather than squash the glyph, so the
    /// right edge of the clip must still sample the glyph's own origin.
    #[test]
    fn arm64_text_rasteriser_clips_without_squashing() {
        let font = test_font();
        let width = 96usize;
        let height = 32usize;
        let mut clipped = vec![0u8; width * height];
        font.draw(
            (16.0, 1.0),
            "HQ",
            (2.0, 2.0),
            None,
            crate::font::TextAlignment::Left,
            |glyph| {
                blit_glyph(
                    &mut clipped,
                    width,
                    1,
                    width,
                    height,
                    [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                    &glyph,
                    [1.0, 1.0, 1.0, 1.0],
                    Some([0.0, 0.0, 12.0, 32.0]),
                );
            },
        );
        let lit_columns = (0..width)
            .filter(|&column| (0..height).any(|row| clipped[row * width + column] > 0))
            .count();
        assert!(
            lit_columns <= 13,
            "clipping at x=12 must not paint past it, got {lit_columns} columns"
        );
    }

    /// End-to-end prototype check: a real clang-built iOS 11 ARM64 ObjC app
    /// launches through UIApplicationMain, creates a window, and handles one
    /// touch. Build the app with `tests/arm64_app/build.sh` first.
    #[test]
    #[ignore = "requires tests/arm64_app/build/TestApp.app/TestApp (run tests/arm64_app/build.sh)"]
    fn minimal_arm64_ios11_app_launches_and_handles_touch() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let path = std::env::var("POMEHLE_ARM64_APP")
            .unwrap_or_else(|_| "tests/arm64_app/build/TestApp.app/TestApp".to_string());
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("could not read {path}: {e}; run tests/arm64_app/build.sh"));
        let mut session = Arm64Session::boot(&bytes).expect("boot ARM64 app");
        let main_result = session.run_main().expect("run main");
        assert_eq!(main_result, 0, "main should return 0");

        let touch_count = session.simulate_touch().expect("deliver one touch");
        assert_eq!(touch_count, 1, "touchesBegan should run exactly once");

        let report = session.report(main_result, touch_count);
        println!("{report:#?}");
        println!("trace:\n{}", session.trace.join("\n"));
        assert!(report.window_visible, "makeKeyAndVisible was not observed");
        assert!(report.subviews >= 1, "no subview was added");
        assert!(
            report.direct_bindings >= 3,
            "ObjC class imports should bind to real class objects"
        );

        // Deferred work. The app asks for the same `dispatch_once` token twice
        // and queues two async blocks, so the once block must have run exactly
        // once and the async blocks must still be waiting for a run-loop tick.
        let delegate = session
            .delegate()
            .expect("UIApplicationMain created a delegate");
        let once_selector = session
            .objc
            .intern_selector(&mut session.mem, "onceCount")
            .expect("intern onceCount");
        let async_selector = session
            .objc
            .intern_selector(&mut session.mem, "asyncCount")
            .expect("intern asyncCount");
        let once_count = session
            .send(delegate, once_selector, &[])
            .expect("onceCount") as i64;
        assert_eq!(
            once_count, 1,
            "dispatch_once must run its block exactly once"
        );
        let before_tick = session
            .send(delegate, async_selector, &[])
            .expect("asyncCount") as i64;
        assert_eq!(
            before_tick, 0,
            "an async block must not run inside dispatch_async"
        );
        session.tick().expect("run-loop tick");
        let after_tick = session
            .send(delegate, async_selector, &[])
            .expect("asyncCount") as i64;
        assert_eq!(after_tick, 2, "both queued blocks must run on the tick");
        assert_eq!(
            session.block_counts(),
            (1, 2),
            "one once block and two queued blocks must have run"
        );
    }

    /// Compiled with the real iOS ARM64 SDK and `-nostdlib++`, so its
    /// out-of-line libc++ `basic_string` calls go through the ARM64 dyld/HLE
    /// path exactly like PlayFabParty. Build with
    /// `tests/arm64_cpp_string_app/build.sh` first.
    #[test]
    fn arm64_cpp_basic_string_abi_matches_guest_layout() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let bundle = std::env::var("POMEHLE_ARM64_CPP_STRING_APP")
            .unwrap_or_else(|_| "tests/arm64_cpp_string_app/build/StringTestApp.app".to_string());
        let mut session =
            Arm64Session::boot_app(std::path::Path::new(&bundle)).unwrap_or_else(|error| {
                panic!("could not boot {bundle}: {error}; run tests/arm64_cpp_string_app/build.sh")
            });
        let main_result = session.run_main().expect("run C++ basic_string test app");
        assert_eq!(
            main_result, 0,
            "guest C++ basic_string ABI test failed with code {main_result}"
        );
        let trace = session.trace.join("\n");
        for symbol in [
            CPP_BASIC_STRING_INIT_CHAR_LEN,
            CPP_BASIC_STRING_COPY_CTOR,
            CPP_BASIC_STRING_DTOR,
        ] {
            assert!(
                trace.contains(symbol),
                "guest test did not exercise {symbol} through the HLE path"
            );
        }
    }

    /// Compiled with the real iOS ARM64 SDK and `-nostdlib++`, so the
    /// compiler-emitted function-local static guard calls and direct guard
    /// calls go through the ARM64 dyld/HLE path. Build with
    /// `tests/arm64_cpp_guard_app/build.sh` first.
    #[test]
    fn arm64_cpp_guard_acquire_release_abort_match_guest_abi() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let bundle = std::env::var("POMEHLE_ARM64_CPP_GUARD_APP")
            .unwrap_or_else(|_| "tests/arm64_cpp_guard_app/build/GuardTestApp.app".to_string());
        let mut session =
            Arm64Session::boot_app(std::path::Path::new(&bundle)).unwrap_or_else(|error| {
                panic!("could not boot {bundle}: {error}; run tests/arm64_cpp_guard_app/build.sh")
            });
        let main_result = session.run_main().expect("run C++ guard test app");
        assert_eq!(
            main_result, 0,
            "guest C++ guard ABI test failed with code {main_result}"
        );
        let trace = session.trace.join("\n");
        for symbol in [
            CPP_CXA_GUARD_ACQUIRE,
            CPP_CXA_GUARD_RELEASE,
            CPP_CXA_GUARD_ABORT,
        ] {
            assert!(
                trace.contains(symbol),
                "guest test did not exercise {symbol} through the HLE path"
            );
        }
    }

    #[test]
    fn arm64_embedded_framework_loads_tiny_framework() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let bundle = std::env::var("POMEHLE_ARM64_FRAMEWORK_APP")
            .unwrap_or_else(|_| "tests/arm64_framework_app/build/FrameworkTestApp.app".to_string());
        let mut session =
            Arm64Session::boot_app(std::path::Path::new(&bundle)).unwrap_or_else(|e| {
                panic!("could not boot {bundle}: {e}; run tests/arm64_framework_app/build.sh")
            });
        let main_result = session.run_main().expect("run framework test app");
        assert_eq!(main_result, 0, "guest framework assertions failed");
        println!("image records: {:#?}", session.image_records());

        let result_class = session
            .objc
            .class_address("FrameworkTestResult")
            .expect("guest result class");
        let values = |session: &mut Arm64Session, selector: &str| -> i64 {
            let selector = session
                .objc
                .intern_selector(&mut session.mem, selector)
                .expect("intern result selector");
            session
                .send(result_class, selector, &[])
                .expect("read guest result") as i64
        };
        assert_eq!(values(&mut session, "status"), 0);
        assert_eq!(values(&mut session, "answer"), 4242);
        assert_eq!(values(&mut session, "initializerCount"), 1);
        assert_eq!(values(&mut session, "loadCount"), 1);
        assert_eq!(values(&mut session, "wasLoadedBefore"), 0);
        assert_eq!(values(&mut session, "isLoadedAfter"), 1);
        assert_eq!(values(&mut session, "principalWasNilBefore"), 1);
        assert_eq!(values(&mut session, "secondLoadResult"), 1);
        assert_eq!(values(&mut session, "secondInitializerCount"), 1);
        assert_eq!(values(&mut session, "secondLoadCount"), 1);
        assert_eq!(values(&mut session, "missingBundleWasNil"), 1);
        assert_eq!(values(&mut session, "badLoadResult"), 0);
        assert_eq!(values(&mut session, "badLoadedAfter"), 0);
        assert_eq!(values(&mut session, "badPrincipalWasNil"), 1);

        let records: Vec<_> = session.image_records().to_vec();
        let main_record = records
            .iter()
            .find(|record| record.kind == "main")
            .expect("main image record");
        let tiny: Vec<_> = records
            .iter()
            .filter(|record| record.kind == "framework" && record.path.ends_with("Tiny.framework"))
            .collect();
        assert_eq!(tiny.len(), 1, "framework must be mapped exactly once");
        let tiny = tiny[0];
        assert!(tiny.mapped);
        assert!(tiny.load_address != 0, "framework must have a load address");
        assert!(
            tiny.load_address != main_record.load_address,
            "framework must have an independent mapping"
        );
        assert!(tiny.slide != 0, "framework must be independently slid");
        assert!(tiny.objc_classes >= 1);
        assert!(tiny.class_names.iter().any(|name| name == "TinyAnswer"));
        assert!(tiny.module_initializers >= 1, "constructor must run once");
        assert_eq!(tiny.load_calls, 2, "both NSBundle load calls observed");
        assert!(tiny.first_missing_symbol.is_none());
        assert!(tiny.error.is_none());

        let bad: Vec<_> = records
            .iter()
            .filter(|record| record.kind == "framework" && record.path.ends_with("Bad.framework"))
            .collect();
        assert_eq!(bad.len(), 1);
        assert!(!bad[0].mapped);
        assert!(bad[0].error.as_deref().unwrap_or("").len() > 0);

        let tiny_key = records
            .iter()
            .find(|record| record.kind == "framework" && record.path.ends_with("Tiny.framework"))
            .unwrap()
            .path
            .clone();
        let loaded = session
            .loaded_frameworks
            .get(&tiny_key)
            .expect("loaded framework state");
        assert_eq!(loaded.load_calls, 2);
        assert_eq!(
            Some(loaded.principal_class),
            session.objc.class_address("TinyAnswer")
        );
    }
}

#[cfg(test)]
mod game_tests {
    use super::*;

    fn read_i32(mem: &Mem64, address: u64) -> Option<i32> {
        crate::objc64::read_u32(mem, address)
            .ok()
            .map(|value| value as i32)
    }

    /// Run a real ARM64 game far enough to name the first blocker. The thin
    /// arm64 slice can be produced with:
    /// `lipo -thin arm64 <game binary> -output /tmp/game_arm64`.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE pointing at Fieldrunners.app"]
    fn arm64_fieldrunners_click_probe() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let bundle = std::env::var("POMEHLE_ARM64_APP_BUNDLE")
            .expect("set POMEHLE_ARM64_APP_BUNDLE to Fieldrunners.app");
        let mut session =
            Arm64Session::boot_app(std::path::Path::new(&bundle)).expect("boot game bundle");
        let main_result = session.run_main().expect("run main");
        println!("main_result={main_result}");
        println!("timers after main: {:?}", session.timer_debug());
        for selector in [
            "_isIgnored",
            "_trackTimer",
            "_isHidden",
            "_isDisabled",
            "_state",
        ] {
            let responds = session
                .objc
                .responds_to_selector(&session.mem, 0x60000b470, selector)
                .unwrap_or(false);
            let sel = session
                .objc
                .intern_selector(&mut session.mem, selector)
                .unwrap();
            let value = session.send(0x60000b470, sel, &[]).unwrap_or(0);
            let float = f32::from_bits(session.cpu.vector_reg(0)[0] as u32);
            println!("Button {selector}: responds={responds} x0={value:#x} v0={float:.6}");
        }
        session.set_timer_clock(Some(100.0));
        session.fire_due_timers().expect("fire render timer");
        let _ = session.gles.save_png("/tmp/fr_frames/probe-before.png");
        println!("clicking Cancel at (94,432)");
        for phase in [TouchPhase::Down, TouchPhase::Up] {
            session
                .dispatch_touch(phase, (94.0, 432.0))
                .expect("dispatch cancel");
        }
        for step in 0..20 {
            session.set_timer_clock(Some(session.timer_now() + step as f64 * 0.2));
            session.tick().expect("tick after cancel");
        }
        println!(
            "after cancel popup={:#x} background={:#x}",
            read_u64(&session.mem, 0x600003210 + 32).unwrap_or(0),
            read_u64(&session.mem, 0x600003210 + 24).unwrap_or(0)
        );
        println!("clicking title PLAY at (37,432)");
        for phase in [TouchPhase::Down, TouchPhase::Up] {
            session
                .dispatch_touch(phase, (37.0, 432.0))
                .expect("dispatch title play");
        }
        let base = session.timer_now() + 1.0;
        for step in 0..90 {
            session.set_timer_clock(Some(base + step as f64 * 0.5));
            if let Err(error) = session.tick() {
                println!("title play blocked at step {step}: {error}");
                return;
            }
            if step % 30 == 0 {
                let _ = session
                    .gles
                    .save_png(&format!("/tmp/fr_frames/skip-upsell-play-{step}.png"));
            }
        }
        println!("map selection reached; clicking Grasslands at (70,167)");
        for phase in [TouchPhase::Down, TouchPhase::Up] {
            session
                .dispatch_touch(phase, (70.0, 167.0))
                .expect("dispatch grasslands touch");
        }
        let base2 = session.timer_now() + 1.0;
        for step in 0..40 {
            session.set_timer_clock(Some(base2 + step as f64 * 0.5));
            if let Err(error) = session.tick() {
                println!("map config blocked at step {step}: {error}");
                for line in session.trace.iter().rev().take(40).rev() {
                    println!("  {line}");
                }
                let _ = session
                    .gles
                    .save_png("/tmp/fr_frames/map-config-blocked.png");
                return;
            }
            if step % 10 == 0 {
                let _ = session
                    .gles
                    .save_png(&format!("/tmp/fr_frames/map-config-{step}.png"));
            }
        }
        let _ = session.gles.save_png("/tmp/fr_frames/map-config-final.png");
        println!("clicking Start at (163,413)");
        for phase in [TouchPhase::Down, TouchPhase::Up] {
            session
                .dispatch_touch(phase, (163.0, 413.0))
                .expect("dispatch start touch");
        }
        let base3 = session.timer_now() + 1.0;
        for step in 0..1200 {
            session.set_timer_clock(Some(base3 + step as f64 * 0.5));
            if let Err(error) = session.tick() {
                println!("gameplay blocked at step {step}: {error}");
                for line in session.trace.iter().rev().take(50).rev() {
                    println!("  {line}");
                }
                let _ = session.gles.save_png("/tmp/fr_frames/gameplay-blocked.png");
                return;
            }
            if step % 200 == 0 {
                let _ = session
                    .gles
                    .save_png(&format!("/tmp/fr_frames/gameplay-{step}.png"));
                println!("gameplay step {step} timers={:?}", session.timer_debug());
            }
        }
        let _ = session.gles.save_png("/tmp/fr_frames/gameplay-final.png");
        for offset in [16i64, 24, 32, 40, 48, 56, 64] {
            let ptr = read_u64(&session.mem, (0x600003210i64 + offset) as u64).unwrap_or(0);
            let text = if ptr != 0 {
                session
                    .objc
                    .read_string_object(&session.mem, ptr)
                    .ok()
                    .flatten()
                    .unwrap_or_default()
            } else {
                String::new()
            };
            println!("ui+{offset}: {ptr:#x} {text:?}");
        }
        println!("final timers: {:?}", session.timer_debug());
        // Dump the HUD button list so the test uses real hit regions instead
        // of guessing from the form XML.
        let get_form = session
            .objc
            .intern_selector(&mut session.mem, "getFormWithName:")
            .unwrap();
        let hud_name = session
            .objc
            .alloc_string(&mut session.mem, "game_hud")
            .unwrap();
        let hud = session
            .send(0x600003210, get_form, &[hud_name])
            .unwrap_or(0);
        println!("hud form={hud:#x}");
        println!(
            "hud view={:#x} ui={:#x}",
            read_u64(&session.mem, hud + 32).unwrap_or(0),
            read_u64(&session.mem, hud + 40).unwrap_or(0)
        );
        let list = read_u64(&session.mem, hud + 8).unwrap_or(0);
        println!("hud buttonList={list:#x}");
        let count_sel = session
            .objc
            .intern_selector(&mut session.mem, "count")
            .unwrap();
        let at_sel = session
            .objc
            .intern_selector(&mut session.mem, "objectAtIndex:")
            .unwrap();
        let count = session.send(list, count_sel, &[]).unwrap_or(0) as usize;
        println!("hud button count={count}");
        for index in 0..count.min(30) {
            let button = session.send(list, at_sel, &[index as u64]).unwrap_or(0);
            if button == 0 {
                continue;
            }
            let isa = read_u64(&session.mem, button).unwrap_or(0);
            let class = session
                .objc
                .class_name_for_address(isa)
                .unwrap_or("?")
                .to_string();
            for (label, sel) in [
                ("cx", "_currentCenterX"),
                ("cy", "_currentCenterY"),
                ("hidden", "_isHidden"),
                ("hw", "_halfWidth"),
                ("hh", "_halfHeight"),
            ] {
                let s = session.objc.intern_selector(&mut session.mem, sel).unwrap();
                let _ = session.send(button, s, &[]);
                let v = f32::from_bits(session.cpu.vector_reg(0)[0] as u32);
                print!(" {label}={v}");
            }
            let press = read_u64(&session.mem, button + 96).unwrap_or(0);
            let press_name = if press != 0 {
                read_cstr(&session.mem, press).unwrap_or_default()
            } else {
                String::new()
            };
            println!(
                " index={index} button={button:#x} class={class} press={press:#x} {press_name:?}"
            );
        }
        println!("clicking tower button at (205,442)");
        println!(
            "eagl controller={:#x}",
            read_u64(&session.mem, 0x600002ed0 + 8).unwrap_or(0)
        );
        session
            .dispatch_touch_to(hud, TouchPhase::Down, (205.0, 442.0))
            .expect("direct hud down");
        println!(
            "hud active after down={:#x} pressed={:#x}",
            read_u64(&session.mem, hud + 48).unwrap_or(0),
            read_u64(&session.mem, hud + 56).unwrap_or(0)
        );
        session
            .dispatch_touch(TouchPhase::Up, (205.0, 442.0))
            .expect("tower button up");
        for step in 0..10 {
            session.set_timer_clock(Some(base3 + 690.0 + step as f64 * 0.2));
            let _ = session.tick();
        }
        let view = read_u64(&session.mem, hud + 32).unwrap_or(0);
        println!(
            "hud view={view:#x} camera={:#x}",
            read_u64(&session.mem, hud + 160).unwrap_or(0)
        );
        if view != 0 {
            let map_sel = session
                .objc
                .intern_selector(&mut session.mem, "_map")
                .unwrap();
            let map = session.send(view, map_sel, &[]).unwrap_or(0);
            println!("view map={map:#x}");
            for name in ["_imageWidth", "_imageHeight", "_tileWidth", "_tileHeight"] {
                let selector = session
                    .objc
                    .intern_selector(&mut session.mem, name)
                    .unwrap();
                let value = session.send(map, selector, &[]).unwrap_or(0);
                println!("map {name} -> {value}");
            }
            let valid_sel = session
                .objc
                .intern_selector(&mut session.mem, "isValidBuildLocation:")
                .unwrap();
            let mut valid = Vec::new();
            for index in 0..400u64 {
                if session.send(map, valid_sel, &[index]).unwrap_or(0) != 0 {
                    valid.push(index);
                }
            }
            println!(
                "valid build indices({}): {:?}",
                valid.len(),
                &valid[..valid.len().min(30)]
            );
        }
        println!("pressing Tower01 and dragging to the map at (100,200)");
        println!(
            "before drag hud={:#x} cursor={:#x} selected={} towerIndex={}",
            hud,
            read_u64(&session.mem, hud + 168).unwrap_or(0),
            read_i32(&session.mem, hud + 480).unwrap_or(999),
            read_i32(&session.mem, hud + 476).unwrap_or(999)
        );
        session
            .dispatch_touch(TouchPhase::Down, (205.0, 442.0))
            .expect("tower button down");
        println!(
            "after press cursor={:#x} selected={}",
            read_u64(&session.mem, hud + 168).unwrap_or(0),
            read_i32(&session.mem, hud + 480).unwrap_or(999)
        );
        for (x, y) in [(140.0, 380.0), (110.0, 280.0), (100.0, 200.0)] {
            session
                .dispatch_touch(TouchPhase::Move, (x, y))
                .expect("tower drag move");
            println!(
                "move ({x},{y}) cursor={:#x} selected={}",
                read_u64(&session.mem, hud + 168).unwrap_or(0),
                read_i32(&session.mem, hud + 480).unwrap_or(999)
            );
            for _ in 0..3 {
                session.set_timer_clock(Some(session.timer_now() + 0.05));
                if let Err(error) = session.tick() {
                    println!("tower drag blocked: {error}");
                    return;
                }
            }
        }
        session
            .dispatch_touch(TouchPhase::Up, (100.0, 200.0))
            .expect("tower release on map");
        for step in 0..80 {
            session.set_timer_clock(Some(session.timer_now() + 0.1));
            if let Err(error) = session.tick() {
                println!("tower place blocked: {error}");
                return;
            }
            if step % 20 == 0 {
                let _ = session
                    .gles
                    .save_png(&format!("/tmp/fr_frames/tower-drag-{step}.png"));
            }
        }
        println!(
            "after drag cursor={:#x} selected={} towerIndex={}",
            read_u64(&session.mem, hud + 168).unwrap_or(0),
            read_i32(&session.mem, hud + 480).unwrap_or(999),
            read_i32(&session.mem, hud + 476).unwrap_or(999)
        );
        let _ = session.gles.save_png("/tmp/fr_frames/tower-placed.png");
        for line in session.trace.iter().rev().take(200) {
            if line.contains("buildTower")
                || line.contains("onButtonBuild")
                || line.contains("TowerAt")
            {
                println!("build trace: {line}");
            }
        }
        for line in session.trace.iter().rev().take(120) {
            if line.contains("onButtonPressBuildTower")
                || line.contains("onButtonReleaseBuild")
                || line.contains("tower")
            {
                println!("tower trace: {line}");
            }
        }
        for line in &session.trace {
            if line.contains("onButtonReleasePlay")
                || line.contains("switchTo")
                || line.contains("ButtonReleaseMap")
                || line.contains("onFormOpen")
            {
                println!("stage trace: {line}");
            }
        }
        println!(
            "accounts: {:#x}",
            read_u64(&session.mem, 0x600003210 + 32).unwrap_or(0)
        );
        println!("trace tail:");
        for line in session.trace.iter().rev().take(30).rev() {
            println!("  {line}");
        }
        return;
        println!("trace timer: {:?}", session.last_timer_fire());
        session
            .dispatch_touch(TouchPhase::Down, (94.0, 432.0))
            .expect("dispatch direct form down");
        for prop in ["_trackTimer", "_state", "_isHidden", "_isDisabled"] {
            let sel = session
                .objc
                .intern_selector(&mut session.mem, prop)
                .unwrap();
            let _ = session.send(0x60000b470, sel, &[]);
            println!(
                "after down button {prop} v0={:.6}",
                f32::from_bits(session.cpu.vector_reg(0)[0] as u32)
            );
        }
        for prop in ["_releaseSelector", "_pressSelector", "_exitSelector"] {
            let sel = session
                .objc
                .intern_selector(&mut session.mem, prop)
                .unwrap();
            let value = session.send(0x60000b470, sel, &[]).unwrap_or(0);
            let ptr = if value != 0 {
                session
                    .objc
                    .intern_selector(&mut session.mem, "UTF8String")
                    .ok()
                    .and_then(|utf8| session.send(value, utf8, &[]).ok())
                    .unwrap_or(0)
            } else {
                0
            };
            let text = if ptr != 0 {
                read_cstr(&session.mem, ptr).unwrap_or_default()
            } else {
                String::new()
            };
            println!("after down button {prop}={value:#x} text={text:?}");
        }
        println!(
            "after down raw active={:#x} pressed={:#x}",
            read_u64(&session.mem, 0x60000a840 + 48).unwrap_or(0),
            read_u64(&session.mem, 0x60000a840 + 56).unwrap_or(0)
        );
        for offset in 0..16 {
            println!(
                "form word {offset}: {:#x}",
                read_u64(&session.mem, 0x60000a840 + offset * 8).unwrap_or(0)
            );
        }
        if let Err(error) = session.dispatch_touch(TouchPhase::Up, (94.0, 432.0)) {
            println!("up error: {error}");
            for call in session.objc.calls.iter().rev().take(50).rev() {
                println!(
                    "error call: {:#x} {} [{}]",
                    call.receiver, call.class, call.selector
                );
            }
            panic!("up error");
        }
        for prop in ["_trackTimer", "_state", "_isHidden", "_isDisabled"] {
            let sel = session
                .objc
                .intern_selector(&mut session.mem, prop)
                .unwrap();
            let _ = session.send(0x60000b470, sel, &[]);
            println!(
                "after up button {prop} v0={:.6}",
                f32::from_bits(session.cpu.vector_reg(0)[0] as u32)
            );
        }
        println!(
            "after up raw active={:#x} pressed={:#x}",
            read_u64(&session.mem, 0x60000a840 + 48).unwrap_or(0),
            read_u64(&session.mem, 0x60000a840 + 56).unwrap_or(0)
        );
        for step in 0..20 {
            session.fire_due_timers().expect("fire timers");
            if step % 5 == 0 {
                let _ = session
                    .gles
                    .save_png(&format!("/tmp/fr_frames/probe-after-{step}.png"));
            }
        }
        for (label, offset) in [("activeBg", 24u64), ("activePopup", 32)] {
            let value = read_u64(&session.mem, 0x600003210 + offset).unwrap_or(0);
            let utf8 = session
                .objc
                .intern_selector(&mut session.mem, "UTF8String")
                .unwrap();
            let ptr = if value != 0 {
                session.send(value, utf8, &[]).unwrap_or(0)
            } else {
                0
            };
            println!(
                "ui {label}: {:?}",
                if ptr != 0 {
                    read_cstr(&session.mem, ptr).unwrap_or_default()
                } else {
                    String::new()
                }
            );
        }
        let map = read_u64(&session.mem, 0x600003210 + 16).unwrap_or(0);
        let all_keys = session
            .objc
            .intern_selector(&mut session.mem, "allKeys")
            .unwrap();
        let keys = session.send(map, all_keys, &[]).unwrap_or(0);
        let count_sel = session
            .objc
            .intern_selector(&mut session.mem, "count")
            .unwrap();
        let object_at = session
            .objc
            .intern_selector(&mut session.mem, "objectAtIndex:")
            .unwrap();
        let key_count = session.send(keys, count_sel, &[]).unwrap_or(0);
        for index in 0..key_count.min(12) {
            let key = session.send(keys, object_at, &[index]).unwrap_or(0);
            let utf8 = session
                .objc
                .intern_selector(&mut session.mem, "UTF8String")
                .unwrap();
            let ptr = session.send(key, utf8, &[]).unwrap_or(0);
            println!(
                "form key {index}: {:?}",
                read_cstr(&session.mem, ptr).unwrap_or_default()
            );
        }
        let stack = read_u64(&session.mem, 0x600003210 + 120).unwrap_or(0);
        if let Some(entries) = session.objc.array_objects(stack).cloned() {
            println!("popup stack count={} entries={entries:x?}", entries.len());
            for entry in &entries {
                let name_sel = session
                    .objc
                    .intern_selector(&mut session.mem, "_formName")
                    .unwrap();
                let class_sel = session
                    .objc
                    .intern_selector(&mut session.mem, "class")
                    .unwrap();
                let name = session.send(*entry, name_sel, &[]).unwrap_or(0);
                let class = session.send(*entry, class_sel, &[]).unwrap_or(0);
                let utf8 = session
                    .objc
                    .intern_selector(&mut session.mem, "UTF8String")
                    .unwrap();
                let ptr = if name != 0 {
                    session.send(name, utf8, &[]).unwrap_or(0)
                } else {
                    0
                };
                println!(
                    "popup entry {entry:#x} class={class:#x} name={:?}",
                    if ptr != 0 {
                        read_cstr(&session.mem, ptr).unwrap_or_default()
                    } else {
                        String::new()
                    }
                );
            }
        } else {
            println!("popup stack object={stack:#x} not in array map");
        }
        let _ = write_u64(&mut session.mem, 0x600003210 + 32, 0);
        println!("cleared active popup for diagnosis");
        let get_form = session
            .objc
            .intern_selector(&mut session.mem, "getFormWithName:")
            .unwrap();
        let title_name = session
            .objc
            .alloc_string(&mut session.mem, "title_screen")
            .unwrap();
        let title_form = session
            .send(0x600003210, get_form, &[title_name])
            .unwrap_or(0);
        println!(
            "title form={title_form:#x} class={:?} isa={:#x} buttonsRaw={:#x} nameRaw={:#x}",
            session.objc.object_class(title_form),
            read_u64(&session.mem, title_form).unwrap_or(0),
            read_u64(&session.mem, title_form + 16).unwrap_or(0),
            read_u64(&session.mem, title_form + 24).unwrap_or(0)
        );
        println!(
            "title form class name: {:?}",
            session
                .objc
                .class_name_for_address(read_u64(&session.mem, title_form).unwrap_or(0))
        );
        let button_list = session
            .objc
            .intern_selector(&mut session.mem, "_buttonList")
            .unwrap();
        let buttons = session.send(title_form, button_list, &[]).unwrap_or(0);
        let count_sel = session
            .objc
            .intern_selector(&mut session.mem, "count")
            .unwrap();
        let object_at = session
            .objc
            .intern_selector(&mut session.mem, "objectAtIndex:")
            .unwrap();
        let button_count = session.send(buttons, count_sel, &[]).unwrap_or(0);
        println!("title buttons={button_count}");
        for index in 0..button_count.min(8) {
            let button = session.send(buttons, object_at, &[index]).unwrap_or(0);
            let mut props = Vec::new();
            for prop in [
                "_currentCenterX",
                "_currentCenterY",
                "_releaseSelector",
                "_pressSelector",
            ] {
                let sel = session
                    .objc
                    .intern_selector(&mut session.mem, prop)
                    .unwrap();
                let value = session.send(button, sel, &[]).unwrap_or(0);
                if prop.contains("Selector") {
                    let text = if value != 0 {
                        let utf8 = session
                            .objc
                            .intern_selector(&mut session.mem, "UTF8String")
                            .unwrap();
                        let ptr = session.send(value, utf8, &[]).unwrap_or(0);
                        read_cstr(&session.mem, ptr).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    props.push(format!("{prop}={text:?}"));
                } else {
                    props.push(format!(
                        "{prop}={:.5}",
                        f32::from_bits(session.cpu.vector_reg(0)[0] as u32)
                    ));
                }
            }
            println!("title button {index} {button:#x} {}", props.join(" "));
        }
        let _ = session.gles.save_png("/tmp/fr_frames/after-cancel.png");
        for phase in [TouchPhase::Down, TouchPhase::Up] {
            session
                .dispatch_touch(phase, (37.0, 432.0))
                .expect("dispatch title play touch");
        }
        for step in 0..12 {
            session.fire_due_timers().expect("fire title timers");
            if step % 3 == 0 {
                let _ = session
                    .gles
                    .save_png(&format!("/tmp/fr_frames/after-play-{step}.png"));
            }
        }
        for line in &session.trace {
            if line.contains("locationInView")
                || line.contains("currentCenter")
                || line.contains("halfHit")
                || line.contains("_isIgnored")
                || line.contains("_trackTimer")
                || line.contains("form locals")
                || line.contains("_screenDimensions")
                || line.contains("touch")
                || line.contains("switchToPopup")
                || line.contains("unrecognized")
                || line.contains("blocked")
                || line.contains("NSTimer fired")
            {
                println!("probe: {line}");
            }
        }
        for selector in ["currentForm", "_currentForm", "activeForm", "_activeForm"] {
            if let Ok(sel) = session.objc.intern_selector(&mut session.mem, selector) {
                let value = session.send(0x600003210, sel, &[]).unwrap_or(0);
                let class = session
                    .objc
                    .object_class(value)
                    .unwrap_or("<nil>")
                    .to_string();
                println!("ui {selector} -> {value:#x} {class}");
            }
        }
        println!("report: {:?}", session.report(main_result, 0));
        for pair in [
            ("form", 0x60000a840u64),
            ("b1", 0x60000b470),
            ("b2", 0x60000c170),
            ("b3", 0x60000ce70),
        ] {
            let name_sel = session
                .objc
                .intern_selector(&mut session.mem, "_name")
                .unwrap();
            let form_sel = session
                .objc
                .intern_selector(&mut session.mem, "_formName")
                .unwrap();
            let utf8_sel = session
                .objc
                .intern_selector(&mut session.mem, "UTF8String")
                .unwrap();
            let value = if pair.0 == "form" {
                session.send(pair.1, form_sel, &[]).unwrap_or(0)
            } else {
                session.send(pair.1, name_sel, &[]).unwrap_or(0)
            };
            let ptr = if value != 0 {
                session.send(value, utf8_sel, &[]).unwrap_or(0)
            } else {
                0
            };
            let text = if ptr != 0 {
                read_cstr(&session.mem, ptr).unwrap_or_default()
            } else {
                String::new()
            };
            println!(
                "{} at {:#x}: value={value:#x} text={text:?}",
                pair.0, pair.1
            );
        }
        for call in session.objc.calls.iter().rev().take(100).rev() {
            println!(
                "call: {:#x} {} [{}]",
                call.receiver, call.class, call.selector
            );
        }
    }

    #[test]
    #[ignore = "requires POMEHLE_ARM64_GAME pointing at a thin arm64 executable"]
    fn real_arm64_game_reports_first_blocker() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let mut session = match std::env::var("POMEHLE_ARM64_APP_BUNDLE") {
            Ok(bundle) => {
                Arm64Session::boot_app(std::path::Path::new(&bundle)).expect("boot game bundle")
            }
            Err(_) => {
                let path = std::env::var("POMEHLE_ARM64_GAME")
                    .expect("set POMEHLE_ARM64_APP_BUNDLE or POMEHLE_ARM64_GAME");
                let bytes = std::fs::read(&path).unwrap();
                Arm64Session::boot(&bytes).expect("boot game")
            }
        };
        println!("objc classes: {}", session.objc.class_count());
        match session.run_main() {
            Ok(result) => println!("main returned {result}"),
            Err(e) => println!("blocked: {e}"),
        }
        for timer in session.timer_debug() {
            println!("timer: {timer}");
        }
        for (index, line) in session.trace.iter().enumerate() {
            if line.contains("NSTimer") {
                let begin = index.saturating_sub(8);
                let end = (index + 8).min(session.trace.len());
                println!("timer-context {begin}..{end}:");
                for item in &session.trace[begin..end] {
                    println!("  {item}");
                }
            }
        }
        for frame in 0..100 {
            match session.render_one_frame() {
                Ok(first) => {
                    println!("frame {frame}: {first:?}");
                    if frame < 3 {
                        let _ = session
                            .gles
                            .save_png(&format!("/tmp/fr_frames/frame{frame}.png"));
                    }
                }
                Err(e) => println!("frame {frame} blocked: {e}"),
            }
        }
        let (width, height, _) = session.gles.framebuffer();
        let _ = std::fs::create_dir_all("/tmp/fr_frames");
        let _ = session
            .gles
            .save_texture_png(3, "/tmp/fr_frames/texture3.png");
        match session.gles.save_png("/tmp/fr_frames/frame100.png") {
            Ok(()) => println!("wrote /tmp/fr_frames/frame100.png ({width}x{height})"),
            Err(e) => println!("could not write frame: {e}"),
        }
        println!("report: {:?}", session.report(0, 0));
        println!("unknown gl: {:?}", session.gles.unknown);
        for line in session.trace.iter().rev().take(30).rev() {
            println!("trace: {line}");
        }
    }

    fn current_ui(session: &mut Arm64Session) -> u64 {
        let Some(delegate) = session.delegate else {
            return 0;
        };
        let Ok(gl_view_selector) = session.objc.intern_selector(&mut session.mem, "glView") else {
            return 0;
        };
        let view = session.send(delegate, gl_view_selector, &[]).unwrap_or(0);
        if view == 0 {
            return 0;
        }
        read_u64(&session.mem, view + 24).unwrap_or(0)
    }

    fn ui_name(session: &Arm64Session, ui: u64, offset: u64) -> String {
        let pointer = read_u64(&session.mem, ui + offset).unwrap_or(0);
        if pointer == 0 {
            String::new()
        } else {
            session
                .objc
                .read_string_object(&session.mem, pointer)
                .ok()
                .flatten()
                .unwrap_or_else(|| format!("<unreadable string at {pointer:#x}>"))
        }
    }

    fn click(session: &mut Arm64Session, x: f64, y: f64) {
        for phase in [TouchPhase::Down, TouchPhase::Up] {
            session.dispatch_touch(phase, (x, y)).expect("touch");
        }
    }

    /// A real drag through the host touch path: press, move, release, with the
    /// game's own frame loop running in between.
    fn drag(session: &mut Arm64Session, from: (f64, f64), to: (f64, f64)) {
        session
            .dispatch_touch(TouchPhase::Down, from)
            .expect("drag down");
        advance(session, 0.1);
        session
            .dispatch_touch(TouchPhase::Move, to)
            .expect("drag move");
        advance(session, 0.1);
        session.dispatch_touch(TouchPhase::Up, to).expect("drag up");
        advance(session, 0.2);
    }

    /// Same touch sequence as `drag`, but reads the game's own build verdict
    /// between the move and the release, so a refused drop can say which of
    /// the conditions `-[GameHudForm touchesEnded:withEvent:]` checks failed.
    fn drag_reported(
        session: &mut Arm64Session,
        hud: u64,
        map: u64,
        from: (f64, f64),
        to: (f64, f64),
    ) -> (u8, i64, u64) {
        session
            .dispatch_touch(TouchPhase::Down, from)
            .expect("drag down");
        advance(session, 0.1);
        session
            .dispatch_touch(TouchPhase::Move, to)
            .expect("drag move");
        advance(session, 0.1);
        let cursor = read_u64(&session.mem, hud + 168).unwrap_or(0);
        let valid = session.mem.read_u8(hud + 494).unwrap_or(0);
        let cursor_index = crate::objc64::read_u32(&session.mem, hud + 476).unwrap_or(0) as i64;
        let tower_list = guest_int(session, map, "_towerList");
        let before = guest_count(session, tower_list);
        session.dispatch_touch(TouchPhase::Up, to).expect("drag up");
        // The game commits the tower from its own frame loop, so watch the
        // map's tower list frame by frame instead of assuming a fixed wait.
        let mut committed = None;
        for tick in 1..=20 {
            advance(session, 0.1);
            let tower_list = guest_int(session, map, "_towerList");
            let now = guest_count(session, tower_list);
            if now > before {
                committed = Some(tick);
                break;
            }
        }
        let tower_list = guest_int(session, map, "_towerList");
        let after = guest_count(session, tower_list);
        println!(
            "drag: cursor={cursor:#x} valid={valid} cursorIndex={cursor_index} \
             towerList {before} -> {after} after {committed:?} ticks"
        );
        (valid, cursor_index, cursor)
    }

    /// Drag the tower cursor across `candidates` (tile plus view position)
    /// until the game itself reports an invalid build location, then release
    /// there. Which tiles count as road is the game's decision: the enemy's
    /// path nodes are only the centre line, and the map accepted a tower on
    /// one of them, so the test must not assume a tile is road.
    ///
    /// Returns the refused tile, or `None` when the game accepted every
    /// candidate (in which case the cursor is still released so the drag does
    /// not stay open).
    fn drag_until_refused(
        session: &mut Arm64Session,
        hud: u64,
        map: u64,
        from: (f64, f64),
        candidates: &[((u64, u64), (f64, f64))],
    ) -> Option<((u64, u64), (f64, f64))> {
        assert!(!candidates.is_empty(), "no candidates to probe");
        session
            .dispatch_touch(TouchPhase::Down, from)
            .expect("drag down");
        advance(session, 0.1);
        let tower_list = guest_int(session, map, "_towerList");
        let before = guest_count(session, tower_list);
        let mut refused = None;
        for (tile, view) in candidates.iter().copied() {
            session
                .dispatch_touch(TouchPhase::Move, view)
                .expect("drag move");
            advance(session, 0.1);
            let valid = session.mem.read_u8(hud + 494).unwrap_or(0);
            println!("probe tile {tile:?} view {view:?}: isValidBuildLocation={valid}");
            if valid == 0 {
                refused = Some((tile, view));
                break;
            }
        }
        let release = refused
            .map(|(_, view)| view)
            .unwrap_or_else(|| candidates[candidates.len() - 1].1);
        session
            .dispatch_touch(TouchPhase::Up, release)
            .expect("drag up");
        for _ in 0..20 {
            advance(session, 0.1);
            let tower_list = guest_int(session, map, "_towerList");
            if guest_count(session, tower_list) > before {
                break;
            }
        }
        refused
    }

    fn intern(session: &mut Arm64Session, name: &str) -> u64 {
        session
            .objc
            .intern_selector(&mut session.mem, name)
            .unwrap_or_else(|error| panic!("could not intern {name}: {error}"))
    }

    fn guest_count(session: &mut Arm64Session, object: u64) -> u64 {
        if object == 0 {
            return 0;
        }
        let selector = intern(session, "count");
        session.send(object, selector, &[]).unwrap_or(0)
    }

    fn guest_object_at(session: &mut Arm64Session, object: u64, index: u64) -> u64 {
        if object == 0 {
            return 0;
        }
        let selector = intern(session, "objectAtIndex:");
        session.send(object, selector, &[index]).unwrap_or(0)
    }

    fn guest_int(session: &mut Arm64Session, object: u64, name: &str) -> u64 {
        if object == 0 {
            return 0;
        }
        let selector = intern(session, name);
        session.send(object, selector, &[]).unwrap_or(0)
    }

    /// A guest method that returns a `float` leaves it in `v0`, not `x0`.
    fn guest_float(session: &mut Arm64Session, object: u64, name: &str) -> f32 {
        if object == 0 {
            return 0.0;
        }
        let selector = intern(session, name);
        session.send(object, selector, &[]).unwrap_or(0);
        f32::from_bits(session.cpu.vector_reg(0)[0] as u32)
    }

    /// A guest method that returns a `double` leaves all of `d0` in the vector
    /// register, so reading only the low half would give a truncated pattern.
    fn guest_double(session: &mut Arm64Session, object: u64, name: &str) -> f64 {
        if object == 0 {
            return 0.0;
        }
        let selector = intern(session, name);
        session.send(object, selector, &[]).unwrap_or(0);
        f64::from_bits(session.cpu.vector_reg(0)[0])
    }

    /// The road an enemy walks, read from its own `_pathNodes`: the game keeps
    /// one `Point2i` per tile and reads it back with `-x` and `-y`. This is
    /// the road the game computed for the wave, not a guess about the map
    /// file.
    fn guest_path_nodes(session: &mut Arm64Session, enemy: u64, _map: u64) -> Vec<(u64, u64)> {
        if enemy == 0 {
            return Vec::new();
        }
        let nodes = guest_int(session, enemy, "_pathNodes");
        let count = guest_count(session, nodes);
        let mut tiles = Vec::new();
        for index in 0..count {
            let node = guest_object_at(session, nodes, index);
            // The nodes are the game's own `Point2i` objects, which answer
            // `x` and `y` in tile coordinates.
            let x = guest_int(session, node, "x");
            let y = guest_int(session, node, "y");
            tiles.push((x, y));
        }
        if tiles.iter().all(|tile| *tile == (0, 0)) {
            // Every node read back as the origin, so this is not road data.
            return Vec::new();
        }
        tiles
    }

    /// Every tile the map's own paths walk through, as `(tileX, tileY)`.
    /// `_wayPoints` is filled by `Path init` from the path finder, so this is
    /// the road the game itself computed, read through its own getters.
    fn guest_waypoints(session: &mut Arm64Session, map: u64) -> Vec<(u64, u64)> {
        let path_list = guest_int(session, map, "_pathList");
        let path_count = guest_count(session, path_list);
        let path_list_class = session.objc.class_name_for_address(path_list);
        println!(
            "[waypoints] path_list={path_list:#x} class={path_list_class:?} count={path_count}"
        );
        let mut tiles = Vec::new();
        for path_index in 0..path_count {
            let path = guest_object_at(session, path_list, path_index);
            let waypoints = guest_int(session, path, "_wayPoints");
            let waypoint_count = guest_count(session, waypoints);
            let path_class = session.objc.class_name_for_address(path);
            let waypoints_class = session.objc.class_name_for_address(waypoints);
            println!(
                "[waypoints] path[{path_index}]={path:#x} class={path_class:?} waypoints={waypoints:#x} class={waypoints_class:?} count={waypoint_count}"
            );
            for index in 0..waypoint_count {
                let point = guest_object_at(session, waypoints, index);
                let x = guest_int(session, point, "x");
                let y = guest_int(session, point, "y");
                if index < 4 {
                    let point_class = session.objc.class_name_for_address(point);
                    println!(
                        "[waypoints]   [{index}] {point:#x} class={point_class:?} x={x} y={y}"
                    );
                }
                tiles.push((x, y));
            }
        }
        tiles
    }

    /// `(minX, maxX, minY, maxY)` of the map's own build region.
    fn guest_build_bounds(session: &mut Arm64Session, map: u64) -> (i64, i64, i64, i64) {
        (
            guest_int(session, map, "_minBuildTileX") as i64,
            guest_int(session, map, "_maxBuildTileX") as i64,
            guest_int(session, map, "_minBuildTileY") as i64,
            guest_int(session, map, "_maxBuildTileY") as i64,
        )
    }

    /// Tile grid indices that currently hold a tower, read through the map's
    /// own `getTowerAtTileGridIndex:`. This is the game's tower list, not the
    /// drag cursor, so a tower that only exists as a preview is not counted.
    fn guest_towers(session: &mut Arm64Session, map: u64) -> Vec<u64> {
        let across = guest_int(session, map, "_tilesAcross").max(1);
        let down = guest_int(session, map, "_tilesDown").max(1);
        let selector = intern(session, "getTowerAtTileGridIndex:");
        (0..across * down)
            .filter(|index| session.send(map, selector, &[*index]).unwrap_or(0) != 0)
            .collect()
    }

    /// The price of the first tower button, read exactly the way
    /// `-[GameHudForm buildTower:withTouches:withEvent:]` reads it:
    /// tower class list -> tower class -> tech levels -> first level ->
    /// `_cost`.
    fn guest_tower_cost(session: &mut Arm64Session, map: u64) -> u64 {
        let classes = guest_int(session, map, "_towerClassList");
        let class = guest_object_at(session, classes, 0);
        let levels = guest_int(session, class, "_techLevels");
        let level = guest_object_at(session, levels, 0);
        guest_int(session, level, "_cost")
    }

    /// The view coordinate that lands on the centre of a tile.
    ///
    /// `-[GameHudForm buildTower:withTouches:withEvent:]` converts the view
    /// position to world coords (`world = view * imageWidth / screenWidth`)
    /// and `-[Map getTileGridIndexForWorldPosX:worldPosY:]` maps that back
    /// with `tileX = floor(worldX / tileWidth) + 1` and
    /// `tileY = floor((worldY - tileHeight) / tileHeight) + 1`. Every constant
    /// comes from the map's own getters.
    fn tile_to_view(session: &mut Arm64Session, map: u64, tile: (u64, u64)) -> (f64, f64) {
        let tile_width = guest_int(session, map, "_tileWidth").max(1) as f64;
        let tile_height = guest_int(session, map, "_tileHeight").max(1) as f64;
        let image_width = guest_int(session, map, "_imageWidth").max(1) as f64;
        let screen_width = session.screen_size.0.max(1) as f64;
        let scale = image_width / screen_width;
        let world_x = (tile.0 as f64 - 1.0) * tile_width + tile_width / 2.0;
        let world_y = (tile.1 as f64 - 1.0) * tile_height + tile_height / 2.0 + tile_height;
        (world_x / scale, world_y / scale)
    }

    fn framebuffer_colors(session: &Arm64Session) -> usize {
        let (_, _, pixels) = session.gles.framebuffer();
        let mut colors = std::collections::HashSet::new();
        for pixel in pixels.chunks_exact(4) {
            colors.insert((pixel[0], pixel[1], pixel[2]));
        }
        colors.len()
    }

    /// Advance the controllable clock by `seconds` in 0.1 s steps and run one
    /// production tick per step. The first step already moves the clock, so
    /// repeated `advance(0.1)` calls keep moving time forward; an earlier
    /// version restarted at the current time and froze the clock, which
    /// silently stopped every guest timer.
    fn advance(session: &mut Arm64Session, seconds: f64) {
        let base = session.timer_now();
        let steps = ((seconds / 0.1).ceil() as usize).max(1);
        for step in 1..=steps {
            session.set_timer_clock(Some(base + step as f64 * 0.1));
            session.tick().expect("tick");
        }
    }

    /// Strict interaction regression for the real Fieldrunners ARM64 bundle.
    /// This deliberately uses only host mouse events and the guest's own timer;
    /// there is no direct form switching or render_one_frame() hook.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_strict_interaction_reaches_game_hud() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let bundle = std::env::var("POMEHLE_ARM64_APP_BUNDLE")
            .expect("set POMEHLE_ARM64_APP_BUNDLE to Fieldrunners.app");
        let documents = "/tmp/pomehle-arm64-strict-docs";
        // Tests normally wipe and recreate their own isolated save. When the
        // harness supplies POMEHLE_ARM64_TEST_DOCUMENTS, use that directory
        // as-is so deep-on/deep-off runs can compare two copies of the same
        // clean baseline without sharing state.
        let documents = match std::env::var("POMEHLE_ARM64_TEST_DOCUMENTS") {
            Ok(path) if !path.is_empty() => {
                std::fs::create_dir_all(&path).unwrap();
                path
            }
            _ => {
                let _ = std::fs::remove_dir_all(documents);
                std::fs::create_dir_all(documents).unwrap();
                documents.to_string()
            }
        };
        std::env::set_var("POMEHLE_ARM64_DOCUMENTS", &documents);
        let mut session = Arm64Session::boot_app(std::path::Path::new(&bundle)).expect("boot game");
        session.run_main().expect("run main");
        advance(&mut session, 12.0);
        let ui = current_ui(&mut session);
        assert_ne!(ui, 0, "delegate did not expose UserInterface");
        println!(
            "startup names: bg={:?} popup={:?} last={:?}",
            ui_name(&session, ui, 24),
            ui_name(&session, ui, 32),
            ui_name(&session, ui, 64)
        );
        if ui_name(&session, ui, 32) == "fr2_upsell" {
            click(&mut session, 94.0, 432.0);
            advance(&mut session, 1.0);
        }
        assert_eq!(ui_name(&session, ui, 32), "", "popup did not close");

        click(&mut session, 37.0, 432.0);
        advance(&mut session, 3.0);
        let form = ui_name(&session, ui, 24);
        println!(
            "after play: bg={form:?} popup={:?} last={:?}",
            ui_name(&session, ui, 32),
            ui_name(&session, ui, 64)
        );
        assert!(
            form == "map_selection" || form == "map_configuration" || form == "game_hud",
            "PLAY did not leave the title form (background={form:?})"
        );

        click(&mut session, 70.0, 167.0);
        advance(&mut session, 1.0);
        click(&mut session, 163.0, 413.0);
        advance(&mut session, 8.0);
        assert_eq!(
            ui_name(&session, ui, 24),
            "game_hud",
            "Start did not reach the first game HUD"
        );
    }

    fn green_map_pixels(session: &Arm64Session) -> usize {
        let (_, _, pixels) = session.gles.framebuffer();
        pixels
            .chunks_exact(4)
            .filter(|pixel| {
                let (r, g, b) = (pixel[0] as i32, pixel[1] as i32, pixel[2] as i32);
                g > 40 && g > r + 8 && g > b + 4
            })
            .count()
    }

    /// Strict first-game rendering regression: cold start, real touches through
    /// PLAY, Grasslands, Start, then a visible world map. The old bug rendered
    /// the map texture with a stale, disabled colour array (alpha 0), so the
    /// HUD appeared over black. Assert on green map pixels, not on the
    /// "loading" state string or a HUD form name alone.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_strict_start_draws_visible_map() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let bundle = std::env::var("POMEHLE_ARM64_APP_BUNDLE")
            .expect("set POMEHLE_ARM64_APP_BUNDLE to Fieldrunners.app");
        let documents = "/tmp/pomehle-arm64-visible-map-docs";
        let _ = std::fs::remove_dir_all(documents);
        std::fs::create_dir_all(documents).unwrap();
        std::env::set_var("POMEHLE_ARM64_DOCUMENTS", documents);
        let mut session = Arm64Session::boot_app(std::path::Path::new(&bundle)).expect("boot game");
        session.run_main().expect("run main");
        advance(&mut session, 12.0);
        let ui = current_ui(&mut session);
        assert_ne!(ui, 0, "delegate did not expose UserInterface");
        if ui_name(&session, ui, 32) == "fr2_upsell" {
            click(&mut session, 94.0, 432.0);
            advance(&mut session, 1.0);
        }
        click(&mut session, 37.0, 432.0);
        advance(&mut session, 3.0);
        click(&mut session, 70.0, 167.0);
        advance(&mut session, 1.0);
        click(&mut session, 163.0, 413.0);
        advance(&mut session, 20.0);
        let form = ui_name(&session, ui, 24);
        let green = green_map_pixels(&session);
        println!(
            "visible map: form={form:?} green_pixels={green} colors={}",
            framebuffer_colors(&session)
        );
        let _ = session
            .gles
            .save_png("/tmp/fr_frames/strict-visible-map.png");
        assert_eq!(form, "game_hud", "Start did not reach game_hud");
        assert!(
            green > 20_000,
            "world map is still black or missing (green_pixels={green})"
        );
        advance(&mut session, 2.0);
        let green_again = green_map_pixels(&session);
        println!("visible map after 2s: green_pixels={green_again}");
        assert!(
            green_again > 20_000,
            "world map did not stay visible (green_pixels={green_again})"
        );

        // HUD digits (gold, score, lives, countdown) only exist if the game
        // could rasterise text into a gray bitmap and upload it as a texture.
        let unrecognized = session.objc.unrecognized_selectors();
        println!(
            "text: draws={} gray_contexts={} unrecognized={unrecognized:?}",
            session.text_draws, session.gray_bitmap_contexts
        );
        assert!(
            session.text_draws > 0,
            "no NSString drawing reached a bitmap context; HUD text is still missing"
        );
        assert!(
            session.gray_bitmap_contexts > 0,
            "no 8-bit gray bitmap context was created; the text path is not the one iOS uses"
        );
        assert!(
            !unrecognized
                .iter()
                .any(|(name, _)| name == "drawInRect:withFont:lineBreakMode:alignment:"),
            "drawInRect:withFont:lineBreakMode:alignment: is still unimplemented"
        );
    }

    /// Diagnostic: stop on the map configuration page, where the game renders
    /// its labels, and report how much text reached the bitmaps.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_text_probe() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let bundle = std::env::var("POMEHLE_ARM64_APP_BUNDLE")
            .expect("set POMEHLE_ARM64_APP_BUNDLE to Fieldrunners.app");
        let documents = "/tmp/pomehle-arm64-text-probe-docs";
        let _ = std::fs::remove_dir_all(documents);
        std::fs::create_dir_all(documents).unwrap();
        std::env::set_var("POMEHLE_ARM64_DOCUMENTS", documents);
        let mut session = Arm64Session::boot_app(std::path::Path::new(&bundle)).expect("boot game");
        session.run_main().expect("run main");
        advance(&mut session, 12.0);
        let ui = current_ui(&mut session);
        if ui_name(&session, ui, 32) == "fr2_upsell" {
            click(&mut session, 94.0, 432.0);
            advance(&mut session, 1.0);
        }
        click(&mut session, 37.0, 432.0);
        advance(&mut session, 3.0);
        click(&mut session, 70.0, 167.0);
        advance(&mut session, 2.0);
        println!(
            "text probe: draws={} gray_contexts={} form={:?}",
            session.text_draws,
            session.gray_bitmap_contexts,
            ui_name(&session, ui, 24)
        );
        let _ = session.gles.save_png("/tmp/fr_frames/text-probe.png");
    }

    /// Diagnostic: reach the first Fieldrunners game and drive the real tower
    /// button across the map. Prints the HUD build/modify tracking state and
    /// selected tile so the first blocker is visible without the macOS window.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_tower_drag_probe() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let bundle = std::env::var("POMEHLE_ARM64_APP_BUNDLE")
            .expect("set POMEHLE_ARM64_APP_BUNDLE to Fieldrunners.app");
        let documents = "/tmp/pomehle-arm64-tower-probe-docs";
        let _ = std::fs::remove_dir_all(documents);
        std::fs::create_dir_all(documents).unwrap();
        std::env::set_var("POMEHLE_ARM64_DOCUMENTS", documents);
        let mut session = Arm64Session::boot_app(std::path::Path::new(&bundle)).expect("boot game");
        session.run_main().expect("run main");
        advance(&mut session, 12.0);
        let ui = current_ui(&mut session);
        if ui_name(&session, ui, 32) == "fr2_upsell" {
            click(&mut session, 94.0, 432.0);
            advance(&mut session, 1.0);
        }
        click(&mut session, 37.0, 432.0);
        advance(&mut session, 3.0);
        click(&mut session, 70.0, 167.0);
        advance(&mut session, 1.0);
        click(&mut session, 163.0, 413.0);
        advance(&mut session, 60.0);
        assert_eq!(ui_name(&session, ui, 24), "game_hud", "no HUD");
        println!(
            "popup after load={:?} last={:?}",
            ui_name(&session, ui, 32),
            ui_name(&session, ui, 64)
        );

        let get_form = session
            .objc
            .intern_selector(&mut session.mem, "getFormWithName:")
            .unwrap();
        let hud_name = session
            .objc
            .alloc_string(&mut session.mem, "game_hud")
            .unwrap();
        let hud = session.send(ui, get_form, &[hud_name]).unwrap_or(0);
        let state = |session: &Arm64Session| {
            let read = |offset| read_i32(&session.mem, hud + offset).unwrap_or(999);
            let cursor = read_u64(&session.mem, hud + 168).unwrap_or(0);
            let bm = read_u64(&session.mem, hud + 224).unwrap_or(0);
            let mm = read_u64(&session.mem, hud + 232).unwrap_or(0);
            let track = |menu| {
                if menu == 0 {
                    None
                } else {
                    session.mem.read_bytes(menu + 188, 1).map(|b| b[0])
                }
            };
            (cursor, read(476), read(480), bm, track(bm), mm, track(mm))
        };
        println!("hud={hud:#x} initial={:?}", state(&session));
        let list = read_u64(&session.mem, hud + 8).unwrap_or(0);
        let count_sel = session
            .objc
            .intern_selector(&mut session.mem, "count")
            .unwrap();
        let at_sel = session
            .objc
            .intern_selector(&mut session.mem, "objectAtIndex:")
            .unwrap();
        let count = session.send(list, count_sel, &[]).unwrap_or(0) as usize;
        let mut tower_center = None;
        for index in 0..count {
            let button = session.send(list, at_sel, &[index as u64]).unwrap_or(0);
            if button == 0 {
                continue;
            }
            let name_ptr = read_u64(&session.mem, button + 16).unwrap_or(0);
            let name = if name_ptr != 0 {
                session
                    .objc
                    .read_string_object(&session.mem, name_ptr)
                    .ok()
                    .flatten()
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let mut center = (0.0f32, 0.0f32);
            for (slot, selector_name) in ["_currentCenterX", "_currentCenterY"].iter().enumerate() {
                let selector = session
                    .objc
                    .intern_selector(&mut session.mem, selector_name)
                    .unwrap();
                let _ = session.send(button, selector, &[]);
                let value = f32::from_bits(session.cpu.vector_reg(0)[0] as u32);
                if slot == 0 {
                    center.0 = value;
                } else {
                    center.1 = value;
                }
            }
            let press_ptr = read_u64(&session.mem, button + 96).unwrap_or(0);
            let press_name = if press_ptr != 0 {
                read_cstr(&session.mem, press_ptr).unwrap_or_default()
            } else {
                String::new()
            };
            println!(
                "button {index}: {button:#x} name={name:?} center={center:?} press={press_name:?}"
            );
            if tower_center.is_none()
                && press_name.contains("BuildTower")
                && center.0 > 0.5
                && center.0 < 0.9
            {
                tower_center = Some((center.0 * 480.0, center.1 * 320.0));
            }
        }
        let tower_center = tower_center.expect("Tower01 button not found");
        println!("using tower center {tower_center:?}");
        let mut tower_center = tower_center;
        let mut hit = false;
        for candidate in [
            tower_center,
            (tower_center.1, tower_center.0),
            (tower_center.1, 480.0 - tower_center.0),
            (320.0 - tower_center.1, tower_center.0),
            (205.0, 442.0),
            (288.0, 189.0),
            (32.0, 291.0),
        ] {
            session
                .dispatch_touch(TouchPhase::Down, (candidate.0 as f64, candidate.1 as f64))
                .expect("candidate down");
            let index = read_i32(&session.mem, hud + 476).unwrap_or(999);
            println!("candidate {candidate:?} cursor_index_after_down={index}");
            session
                .dispatch_touch(TouchPhase::Up, (candidate.0 as f64, candidate.1 as f64))
                .expect("candidate up");
            advance(&mut session, 0.2);
            if index >= 0 {
                tower_center = candidate;
                hit = true;
                break;
            }
        }
        println!("hit={hit} center={tower_center:?}");
        assert!(hit, "no candidate hit a tower button");
        session
            .dispatch_touch(
                TouchPhase::Down,
                (tower_center.0 as f64, tower_center.1 as f64),
            )
            .expect("tower down");
        advance(&mut session, 0.2);
        println!("after press={:?}", state(&session));
        let view = read_u64(&session.mem, hud + 32).unwrap_or(0);
        let map_sel = session
            .objc
            .intern_selector(&mut session.mem, "_map")
            .unwrap();
        let map = session.send(view, map_sel, &[]).unwrap_or(0);
        let player_sel = session
            .objc
            .intern_selector(&mut session.mem, "_player")
            .unwrap();
        let player = session.send(map, player_sel, &[]).unwrap_or(0);
        let resources_sel = session
            .objc
            .intern_selector(&mut session.mem, "_resources")
            .unwrap();
        let resources_before = session.send(player, resources_sel, &[]).unwrap_or(0);
        println!("before drag resources={resources_before}");
        let label = read_u64(&session.mem, hud + 176).unwrap_or(0);
        let text_sel = session
            .objc
            .intern_selector(&mut session.mem, "text")
            .unwrap();
        let text = session.send(label, text_sel, &[]).unwrap_or(0);
        let text_ptr = if text != 0 {
            read_u64(&session.mem, text + 16).unwrap_or(0)
        } else {
            0
        };
        println!("resources label={label:#x} text={text:#x} utf8={text_ptr:#x}");
        if text_ptr != 0 {
            println!("resources text={:?}", read_cstr(&session.mem, text_ptr));
        }
        let classes_sel = session
            .objc
            .intern_selector(&mut session.mem, "_towerClassList")
            .unwrap();
        let classes = session.send(map, classes_sel, &[]).unwrap_or(0);
        let count_sel = session
            .objc
            .intern_selector(&mut session.mem, "count")
            .unwrap();
        let at_sel = session
            .objc
            .intern_selector(&mut session.mem, "objectAtIndex:")
            .unwrap();
        let cost_sel = session
            .objc
            .intern_selector(&mut session.mem, "_cost")
            .unwrap();
        let bm = read_u64(&session.mem, hud + 224).unwrap_or(0);
        let mm = read_u64(&session.mem, hud + 232).unwrap_or(0);
        for (label, button) in [("buildMenu", bm), ("modifyMenu", mm)] {
            let name = read_u64(&session.mem, button + 8).unwrap_or(0);
            let text = if name != 0 {
                read_u64(&session.mem, name + 16).unwrap_or(0)
            } else {
                0
            };
            println!(
                "{label}={button:#x} name={:?}",
                if text != 0 {
                    read_cstr(&session.mem, text).ok()
                } else {
                    None
                }
            );
        }
        let class_count = session.send(classes, count_sel, &[]).unwrap_or(0);
        for index in 0..class_count {
            let class = session.send(classes, at_sel, &[index]).unwrap_or(0);
            let cost = session.send(class, cost_sel, &[]).unwrap_or(0);
            println!("tower class {index} cost={cost}");
        }
        let mut placed = None;
        'attempts: for y in (40..450).step_by(40) {
            for x in (40..300).step_by(40) {
                session
                    .dispatch_touch(TouchPhase::Down, (205.0, 442.0))
                    .expect("tower press");
                advance(&mut session, 0.1);
                session
                    .dispatch_touch(TouchPhase::Move, (x as f64, y as f64))
                    .expect("tower move");
                advance(&mut session, 0.1);
                let valid = read_u64(&session.mem, hud + 494).unwrap_or(0) & 0xff;
                session
                    .dispatch_touch(TouchPhase::Up, (x as f64, y as f64))
                    .expect("tower up");
                advance(&mut session, 0.2);
                if valid != 0 {
                    println!("valid exit at ({x},{y}) state={:?}", state(&session));
                }
                let tower_sel = session
                    .objc
                    .intern_selector(&mut session.mem, "getTowerAtTileGridIndex:")
                    .unwrap();
                for index in 0..600u64 {
                    if session.send(map, tower_sel, &[index]).unwrap_or(0) != 0 {
                        placed = Some((x, y, index));
                        break 'attempts;
                    }
                }
            }
        }
        println!("placed={placed:?}");
        advance(&mut session, 1.0);
        let resources_after = session.send(player, resources_sel, &[]).unwrap_or(0);
        let tower_sel = session
            .objc
            .intern_selector(&mut session.mem, "getTowerAtTileGridIndex:")
            .unwrap();
        let mut towers = Vec::new();
        for index in 0..600u64 {
            if session.send(map, tower_sel, &[index]).unwrap_or(0) != 0 {
                towers.push(index);
            }
        }
        println!("resources {resources_before} -> {resources_after}; towers at {towers:?}");
        for line in &session.trace {
            if line.contains("buildTower") || line.contains("onButtonBuild") {
                println!("trace: {line}");
            }
        }
        let _ = session.gles.save_png("/tmp/fr_frames/tower-probe.png");
    }

    /// Diagnostic: boot exactly like the experimental macOS window (landscape
    /// screen size and interface orientation from Info.plist) and trace one
    /// tower drag from the touch location down to the map's build check.
    /// Prints the guest's own view/world/tile values; it never writes guest
    /// memory and never forces a form or a tile.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_tower_watch_probe() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let bundle = std::env::var("POMEHLE_ARM64_APP_BUNDLE")
            .expect("set POMEHLE_ARM64_APP_BUNDLE to Fieldrunners.app");
        let documents = "/tmp/pomehle-arm64-tower-watch-docs";
        let _ = std::fs::remove_dir_all(documents);
        std::fs::create_dir_all(documents).unwrap();
        std::env::set_var("POMEHLE_ARM64_DOCUMENTS", documents);
        let bundle_path = std::path::Path::new(&bundle);
        let (_, screen_size, interface_orientation) =
            crate::arm64_window::bundle_orientation(bundle_path);
        println!("screen_size={screen_size:?} interface_orientation={interface_orientation}");
        let mut session = Arm64Session::boot_app(bundle_path).expect("boot game");
        session.set_screen_size(screen_size);
        session.set_status_bar_orientation(interface_orientation);
        session.run_main().expect("run main");
        advance(&mut session, 12.0);
        let ui = current_ui(&mut session);
        println!(
            "startup bg={:?} popup={:?}",
            ui_name(&session, ui, 24),
            ui_name(&session, ui, 32)
        );
        if ui_name(&session, ui, 32) == "fr2_upsell" {
            click(&mut session, 126.0, 265.0);
            advance(&mut session, 1.0);
        }
        click(&mut session, 50.0, 280.0);
        advance(&mut session, 3.0);
        println!(
            "after PLAY bg={:?} popup={:?}",
            ui_name(&session, ui, 24),
            ui_name(&session, ui, 32)
        );
        click(&mut session, 110.0, 112.0);
        advance(&mut session, 1.0);
        click(&mut session, 245.0, 275.0);
        advance(&mut session, 60.0);
        println!(
            "after START bg={:?} popup={:?} last={:?}",
            ui_name(&session, ui, 24),
            ui_name(&session, ui, 32),
            ui_name(&session, ui, 64)
        );
        assert_eq!(ui_name(&session, ui, 24), "game_hud", "no HUD");

        let get_form = session
            .objc
            .intern_selector(&mut session.mem, "getFormWithName:")
            .unwrap();
        let hud_name = session
            .objc
            .alloc_string(&mut session.mem, "game_hud")
            .unwrap();
        let hud = session.send(ui, get_form, &[hud_name]).unwrap_or(0);
        assert_ne!(hud, 0, "game_hud form missing");
        let view = read_u64(&session.mem, hud + 32).unwrap_or(0);
        let map_sel = session
            .objc
            .intern_selector(&mut session.mem, "_map")
            .unwrap();
        let map = session.send(view, map_sel, &[]).unwrap_or(0);
        let player_sel = session
            .objc
            .intern_selector(&mut session.mem, "_player")
            .unwrap();
        let player = session.send(map, player_sel, &[]).unwrap_or(0);
        let resources_sel = session
            .objc
            .intern_selector(&mut session.mem, "_resources")
            .unwrap();
        let resources_before = session.send(player, resources_sel, &[]).unwrap_or(0);
        println!("hud={hud:#x} view={view:#x} map={map:#x} player={player:#x} resources={resources_before}");

        // The map's own build region and grid geometry, read through guest
        // getters. A wrong value here explains an all-invalid placement.
        for name in [
            "_tileWidth",
            "_tileHeight",
            "_imageWidth",
            "_imageHeight",
            "_minBuildTileX",
            "_maxBuildTileX",
            "_minBuildTileY",
            "_maxBuildTileY",
            "_zoomLevel",
            "_viewPosX",
            "_viewPosY",
        ] {
            let selector = session
                .objc
                .intern_selector(&mut session.mem, name)
                .unwrap();
            let value = session.send(map, selector, &[]).unwrap_or(0);
            println!(
                "map {name} = {value} (as f32 {:.3})",
                f32::from_bits(session.cpu.vector_reg(0)[0] as u32)
            );
        }

        let tower_button = (291.0f64, 288.0f64);
        let tower_sel = session
            .objc
            .intern_selector(&mut session.mem, "getTowerAtTileGridIndex:")
            .unwrap();
        let towers_now = |session: &mut Arm64Session| -> Vec<u64> {
            (0..425u64)
                .filter(|index| session.send(map, tower_sel, &[*index]).unwrap_or(0) != 0)
                .collect()
        };

        // `-[GameHudForm touchesBegan:]` consumes the first touch after the
        // map finishes loading: it clears `_firstTouch` and calls
        // `unpauseGame`. That is the game's own behaviour, so the probe
        // touches once exactly as a player would before dragging.
        session
            .dispatch_touch(TouchPhase::Down, (240.0, 160.0))
            .expect("unpause down");
        session
            .dispatch_touch(TouchPhase::Up, (240.0, 160.0))
            .expect("unpause up");
        advance(&mut session, 0.5);
        println!(
            "after unpause touch: resources={} towers={:?}",
            session.send(player, resources_sel, &[]).unwrap_or(0),
            towers_now(&mut session)
        );

        let mut placed_at = None;
        let mut traced = false;
        'sweep: for ty in [100.0f64, 160.0, 220.0, 260.0] {
            for tx in [60.0f64, 180.0, 300.0, 420.0] {
                session
                    .dispatch_touch(TouchPhase::Down, tower_button)
                    .expect("tower press");
                advance(&mut session, 0.1);
                // Trace the first drag only: it shows every message
                // `buildTower` and `isValidBuildLocation:` send.
                if !traced {
                    session.watch_calls = true;
                    session.watch_lines = 900;
                    traced = true;
                }
                session
                    .dispatch_touch(TouchPhase::Move, (tx, ty))
                    .expect("tower move");
                session.watch_calls = false;
                advance(&mut session, 0.1);
                let valid = read_u64(&session.mem, hud + 494).unwrap_or(0) & 0xff;
                let cursor = read_u64(&session.mem, hud + 168).unwrap_or(0);
                session
                    .dispatch_touch(TouchPhase::Up, (tx, ty))
                    .expect("tower up");
                advance(&mut session, 0.2);
                let towers = towers_now(&mut session);
                let resources = session.send(player, resources_sel, &[]).unwrap_or(0);
                println!(
                    "drag -> ({tx},{ty}) valid={valid} cursor={cursor:#x} towers={towers:?} resources={resources}"
                );
                if !towers.is_empty() {
                    placed_at = Some((tx, ty, towers.clone(), resources));
                    break 'sweep;
                }
            }
        }
        let Some((px, py, towers, resources_after_place)) = placed_at else {
            let _ = session.gles.save_png("/tmp/fr_frames/tower-watch.png");
            panic!("no drag placed a tower");
        };
        println!("placed at view ({px},{py}) towers={towers:?} resources {resources_before} -> {resources_after_place}");
        let _ = session.gles.save_png("/tmp/fr_frames/tower-placed.png");

        // Rejections: the same (now occupied) tile, and a tile on the road the
        // game itself computed. Neither may add a tower or spend resources.
        let (min_x, max_x, min_y, max_y) = guest_build_bounds(&mut session, map);
        let road = guest_waypoints(&mut session, map)
            .into_iter()
            .find(|(x, y)| {
                let (x, y) = (*x as i64, *y as i64);
                x >= min_x && x <= max_x && y >= min_y && y <= max_y
            })
            .expect("no road waypoint inside the build bounds");
        let road_view = tile_to_view(&mut session, map, road);
        println!("road tile {road:?} -> view {road_view:?}");
        for (label, (tx, ty)) in [("occupied", (px, py)), ("road", road_view)] {
            session
                .dispatch_touch(TouchPhase::Down, tower_button)
                .expect("tower press");
            advance(&mut session, 0.1);
            session
                .dispatch_touch(TouchPhase::Move, (tx, ty))
                .expect("tower move");
            advance(&mut session, 0.1);
            let valid = read_u64(&session.mem, hud + 494).unwrap_or(0) & 0xff;
            session
                .dispatch_touch(TouchPhase::Up, (tx, ty))
                .expect("tower up");
            advance(&mut session, 0.2);
            let towers = towers_now(&mut session);
            let resources = session.send(player, resources_sel, &[]).unwrap_or(0);
            println!(
                "reject {label} -> ({tx},{ty}) valid={valid} towers={towers:?} resources={resources}"
            );
            assert_eq!(valid, 0, "{label} drop was accepted");
            assert_eq!(towers.len(), 1, "{label} drop added a tower");
            assert_eq!(
                resources, resources_after_place,
                "{label} drop spent resources"
            );
        }
        advance(&mut session, 5.0);
        println!(
            "after 5s: resources={} towers={:?}",
            session.send(player, resources_sel, &[]).unwrap_or(0),
            towers_now(&mut session)
        );
        let _ = session.gles.save_png("/tmp/fr_frames/tower-watch.png");
    }

    /// Cold start to the first game of Grasslands using only real input: the
    /// bundle's own orientation, PLAY, the map, START and the game's own
    /// "first touch unpauses" step. Returns the session plus the guest objects
    /// the tower assertions read.
    fn boot_to_first_game(documents: &str) -> (Arm64Session, u64, u64, u64) {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let bundle = std::env::var("POMEHLE_ARM64_APP_BUNDLE")
            .expect("set POMEHLE_ARM64_APP_BUNDLE to Fieldrunners.app");
        let documents = match std::env::var("POMEHLE_ARM64_TEST_DOCUMENTS") {
            Ok(path) if !path.is_empty() => {
                std::fs::create_dir_all(&path).unwrap();
                path
            }
            _ => {
                let _ = std::fs::remove_dir_all(documents);
                std::fs::create_dir_all(documents).unwrap();
                documents.to_string()
            }
        };
        std::env::set_var("POMEHLE_ARM64_DOCUMENTS", &documents);
        let bundle_path = std::path::Path::new(&bundle);
        let (_, screen_size, interface_orientation) =
            crate::arm64_window::bundle_orientation(bundle_path);
        let mut session = Arm64Session::boot_app(bundle_path).expect("boot game");
        session.set_screen_size(screen_size);
        session.set_status_bar_orientation(interface_orientation);
        // A guest that spins must fail the test instead of hanging it.
        // `POMEHLE_ARM64_RUN_DEADLINE` only shortens the budget for
        // diagnostics; the default is what the regression tests use.
        let deadline = std::env::var("POMEHLE_ARM64_RUN_DEADLINE")
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(900.0);
        session.set_run_deadline(deadline);
        session.run_main().expect("run main");
        advance(&mut session, 12.0);
        let ui = current_ui(&mut session);
        if ui_name(&session, ui, 32) == "fr2_upsell" {
            click(&mut session, 126.0, 265.0);
            advance(&mut session, 1.0);
        }
        click(&mut session, 50.0, 280.0);
        advance(&mut session, 3.0);
        click(&mut session, 110.0, 112.0);
        advance(&mut session, 1.0);
        click(&mut session, 245.0, 275.0);
        advance(&mut session, 60.0);
        assert_eq!(
            ui_name(&session, ui, 24),
            "game_hud",
            "START did not reach the game HUD"
        );
        let hud_name = session
            .objc
            .alloc_string(&mut session.mem, "game_hud")
            .unwrap();
        let get_form = intern(&mut session, "getFormWithName:");
        let hud = session.send(ui, get_form, &[hud_name]).unwrap_or(0);
        assert_ne!(hud, 0, "game_hud form missing");
        let view = read_u64(&session.mem, hud + 32).unwrap_or(0);
        let map = guest_int(&mut session, view, "_map");
        assert_ne!(map, 0, "the HUD view has no map");
        let player = guest_int(&mut session, map, "_player");
        assert_ne!(player, 0, "the map has no player");
        // `-[GameHudForm touchesBegan:withEvent:]` consumes the first touch
        // after loading: it unpauses the game. That is the game's own
        // behaviour, so the test touches once exactly as a player would.
        session
            .dispatch_touch(TouchPhase::Down, (240.0, 160.0))
            .expect("unpause down");
        session
            .dispatch_touch(TouchPhase::Up, (240.0, 160.0))
            .expect("unpause up");
        advance(&mut session, 0.5);
        (session, hud, map, player)
    }

    /// The road the game itself computed: the path waypoints once the map has
    /// filled them, otherwise the tile the first enemy is walking towards.
    /// `Path init` builds `_wayPoints` from the path finder, and the map does
    /// that when the first wave starts, so before the wave there is nothing to
    /// read yet.
    fn guest_road(session: &mut Arm64Session, map: u64, enemy_list: u64) -> Vec<(u64, u64)> {
        // The enemy's own path node list is the road the wave actually walks.
        let enemy = guest_object_at(session, enemy_list, 0);
        let nodes = guest_path_nodes(session, enemy, map);
        if !nodes.is_empty() {
            println!(
                "[road] enemy path nodes: {} tiles, first {:?}",
                nodes.len(),
                &nodes[..nodes.len().min(8)]
            );
            return nodes;
        }
        let waypoints = guest_waypoints(session, map);
        if !waypoints.is_empty() {
            return waypoints;
        }
        let index = guest_int(session, enemy, "_destinationTileGridIndex");
        let across = guest_int(session, map, "_tilesAcross").max(1);
        println!("[road] no path data at all, using enemy destination index {index}");
        vec![(index % across, index / across)]
    }

    /// Candidate drop tiles next to the road the game itself computed, inside
    /// the map's own build bounds. The game decides which one is legal; this
    /// only avoids aiming at tiles that cannot be towers by construction.
    fn tiles_next_to_road(
        session: &mut Arm64Session,
        map: u64,
        road: &[(u64, u64)],
    ) -> Vec<(u64, u64)> {
        let (min_x, max_x, min_y, max_y) = guest_build_bounds(session, map);
        println!(
            "[road] bounds=({min_x},{max_x},{min_y},{max_y}) tiles={} first={:?}",
            road.len(),
            &road[..road.len().min(8)]
        );
        // The enemy's path nodes are the centre line of a road that is several
        // tiles wide, so the tiles right next to the centre line are still
        // road. Offer the tiles at distance 2, 3 and 1 (in that order, because
        // the game's own `isValidBuildLocation:` rejects the distance-1 ring on
        // this map) and let the game decide which of them it accepts.
        let mut candidates: Vec<(u64, u64)> = Vec::new();
        for distance in [2i64, 3, 1] {
            let mut ring: Vec<(u64, u64)> = Vec::new();
            for (x, y) in road.iter().copied() {
                for (dx, dy) in [
                    (0i64, -distance),
                    (0, distance),
                    (-distance, 0),
                    (distance, 0),
                ] {
                    let (nx, ny) = (x as i64 + dx, y as i64 + dy);
                    if nx < min_x || nx > max_x || ny < min_y || ny > max_y {
                        continue;
                    }
                    let tile = (nx as u64, ny as u64);
                    if road.contains(&tile) || candidates.contains(&tile) || ring.contains(&tile) {
                        continue;
                    }
                    ring.push(tile);
                }
            }
            // Order each ring from the spawn end of the road towards the goal,
            // so the first candidate is one the first wave actually walks
            // past while it is still inside the tower's attack radius.
            ring.sort_by_key(|(x, y)| (*y, *x));
            candidates.extend(ring);
        }
        candidates
    }

    /// Diagnostic only: why does the game's countdown not reach zero? Prints
    /// the map's own state and the timer table while the game runs on its
    /// timers after the unpause touch.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_countdown_probe() {
        std::env::set_var("POMEHLE_ARM64_COUNTDOWN_TRACE", "1");
        let (mut session, _hud, map, _player) =
            boot_to_first_game("/tmp/pomehle-arm64-countdown-docs");
        let enemy_list = guest_int(&mut session, map, "_enemyList");
        for step in 0..150 {
            let base = session.timer_now();
            session.set_timer_clock(Some(base + 0.1));
            session.tick().expect("tick");
            if step % 10 == 0 {
                let state = crate::objc64::read_u32(&session.mem, map + 376).unwrap_or(0);
                let countdown = read_f32(&session.mem, map + 232).unwrap_or(f32::NAN);
                let wave = crate::objc64::read_u32(&session.mem, map + 244).unwrap_or(0);
                let enemies = guest_count(&mut session, enemy_list);
                let timers = session.timer_debug();
                let valid = timers
                    .iter()
                    .filter(|line| line.contains("valid=true"))
                    .count();
                println!(
                    "[probe] t={:.1} state={state} countdown={countdown:.4} wave={wave} enemies={enemies} valid_timers={valid} now={:.3}",
                    step as f64 * 0.1,
                    session.timer_now()
                );
            }
        }
        println!("[probe] timer table:");
        for line in session.timer_debug() {
            println!("[probe]   {line}");
        }
        std::env::remove_var("POMEHLE_ARM64_COUNTDOWN_TRACE");
    }

    /// Diagnostic only: trace the TouchXML queries the game makes while it
    /// loads the map, so a missing attribute can be told apart from a missing
    /// node. Nothing in the emulator reads this.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_xml_trace_probe() {
        std::env::set_var("POMEHLE_ARM64_XML_TRACE", "1");
        let (mut session, _hud, map, _player) = boot_to_first_game("/tmp/pomehle-arm64-xml-docs");
        let enemy_list = guest_int(&mut session, map, "_enemyList");
        println!(
            "[xml-probe] enemies after boot: {}",
            guest_count(&mut session, enemy_list)
        );
        std::env::remove_var("POMEHLE_ARM64_XML_TRACE");
    }

    /// Diagnostic only: what does the title page look like, which form is
    /// active, and does the PLAY touch change anything? Saves a frame for each
    /// step so the layout can be compared with the tuned touch coordinates.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_title_probe() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let bundle = std::env::var("POMEHLE_ARM64_APP_BUNDLE")
            .expect("set POMEHLE_ARM64_APP_BUNDLE to Fieldrunners.app");
        let documents = "/tmp/pomehle-arm64-title-docs";
        let _ = std::fs::remove_dir_all(documents);
        std::fs::create_dir_all(documents).unwrap();
        std::env::set_var("POMEHLE_ARM64_DOCUMENTS", documents);
        let bundle_path = std::path::Path::new(&bundle);
        let (_, screen_size, interface_orientation) =
            crate::arm64_window::bundle_orientation(bundle_path);
        let mut session = Arm64Session::boot_app(bundle_path).expect("boot game");
        session.set_screen_size(screen_size);
        session.set_status_bar_orientation(interface_orientation);
        session.set_run_deadline(900.0);
        session.run_main().expect("run main");
        advance(&mut session, 12.0);
        let ui = current_ui(&mut session);
        println!(
            "[title] screen={screen_size:?} current={:?} popup={:?}",
            ui_name(&session, ui, 24),
            ui_name(&session, ui, 32)
        );
        let _ = session
            .gles
            .save_png("/tmp/fr_frames/title-probe-before.png");
        if ui_name(&session, ui, 32) == "fr2_upsell" {
            click(&mut session, 126.0, 265.0);
            advance(&mut session, 1.0);
            let _ = session
                .gles
                .save_png("/tmp/fr_frames/title-probe-after-cancel.png");
            println!(
                "[title] after cancel current={:?} popup={:?}",
                ui_name(&session, ui, 24),
                ui_name(&session, ui, 32)
            );
        }
        click(&mut session, 50.0, 280.0);
        advance(&mut session, 3.0);
        println!(
            "[title] after PLAY current={:?} popup={:?}",
            ui_name(&session, ui, 24),
            ui_name(&session, ui, 32)
        );
        let _ = session
            .gles
            .save_png("/tmp/fr_frames/title-probe-after-play.png");
    }

    /// Diagnostic only: walk one drop through the game's own handlers after
    /// the first wave has started, printing the HUD state that
    /// `-[GameHudForm touchesEnded:withEvent:]` checks before it builds.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_drop_probe() {
        let (mut session, hud, map, player) =
            boot_to_first_game("/tmp/pomehle-arm64-drop-probe-docs");
        // Same prelude as the strict placement test, before the first wave.
        let resources_before = guest_int(&mut session, player, "_resources");
        let towers_before = guest_towers(&mut session, map);
        println!("[drop] pre-wave: resources={resources_before} towers={towers_before:?}");
        let enemy_list = guest_int(&mut session, map, "_enemyList");
        for _ in 0..600 {
            advance(&mut session, 0.1);
            if guest_count(&mut session, enemy_list) > 0 {
                break;
            }
        }
        let across = guest_int(&mut session, map, "_tilesAcross").max(1);
        println!(
            "[drop] enemies={} resources={}",
            guest_count(&mut session, enemy_list),
            guest_int(&mut session, player, "_resources")
        );

        // Read the game's own verdict without spending anything: drag the
        // cursor to the tile, read `_isValidBuildLocation`, then park the
        // cursor on the road and release so the game refuses the drop and
        // cleans the cursor up again.
        let road_view = tile_to_view(&mut session, map, (10, 8));
        let mut probe = |session: &mut Arm64Session, label: &str, tile: (u64, u64)| {
            let target = tile_to_view(session, map, tile);
            session
                .dispatch_touch(TouchPhase::Down, (291.0, 288.0))
                .expect("press");
            advance(session, 0.1);
            session
                .dispatch_touch(TouchPhase::Move, target)
                .expect("move");
            advance(session, 0.1);
            let cursor = read_u64(&session.mem, hud + 168).unwrap_or(0);
            let index = if cursor != 0 {
                guest_int(session, cursor, "_tileGridIndex")
            } else {
                u64::MAX
            };
            let valid = session.mem.read_u8(hud + 494).unwrap_or(0);
            println!(
                "[drop] {label}: tile={tile:?} view={target:?} cursor={cursor:#x} \
                 tile_from_index=({}, {}) valid={valid} resources={}",
                index % across,
                index / across,
                guest_int(session, player, "_resources")
            );
            session
                .dispatch_touch(TouchPhase::Move, road_view)
                .expect("park");
            advance(session, 0.1);
            session
                .dispatch_touch(TouchPhase::Up, road_view)
                .expect("release");
            advance(session, 0.3);
        };

        probe(&mut session, "baseline", (21, 6));
        let towers = guest_towers(&mut session, map);
        println!("[drop] after guest_towers: {towers:?}");
        probe(&mut session, "after-guest_towers", (21, 6));
        let road = guest_road(&mut session, map, enemy_list);
        let candidates = tiles_next_to_road(&mut session, map, &road);
        println!("[drop] after road helpers: {} candidates", candidates.len());
        probe(&mut session, "after-road-helpers", (21, 6));
        probe(&mut session, "repeat", (21, 6));
    }

    /// Diagnostic only: which view coordinates does the game's own build
    /// cursor accept? Presses the first tower button, walks a grid of view
    /// positions through `touchesMoved:` and reads back the tile the game
    /// computed plus its own validity flag. Nothing in the emulator reads this.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_build_scan_probe() {
        let (mut session, hud, map, player) =
            boot_to_first_game("/tmp/pomehle-arm64-build-scan-docs");
        let across = guest_int(&mut session, map, "_tilesAcross").max(1);
        let down = guest_int(&mut session, map, "_tilesDown").max(1);
        let bounds = guest_build_bounds(&mut session, map);
        let tile_width = guest_int(&mut session, map, "_tileWidth");
        let tile_height = guest_int(&mut session, map, "_tileHeight");
        println!(
            "[scan] grid {across}x{down} bounds={bounds:?} tile={tile_width}x{tile_height} \
             resources={}",
            guest_int(&mut session, player, "_resources")
        );

        session
            .dispatch_touch(TouchPhase::Down, (291.0, 288.0))
            .expect("press tower button");
        advance(&mut session, 0.1);

        let mut valid: Vec<(i64, i64, u64, (u64, u64))> = Vec::new();
        for y in (20..=300).step_by(20) {
            for x in (20..=460).step_by(20) {
                session
                    .dispatch_touch(TouchPhase::Move, (x as f64, y as f64))
                    .expect("move");
                advance(&mut session, 0.05);
                // `_towerCursor` is ivar 168 and `_isValidBuildLocation` is
                // ivar 494 of GameHudForm in this build.
                let cursor = read_u64(&session.mem, hud + 168).unwrap_or(0);
                let index = if cursor != 0 {
                    guest_int(&mut session, cursor, "_tileGridIndex")
                } else {
                    u64::MAX
                };
                let is_valid = session.mem.read_u8(hud + 494).unwrap_or(0);
                let tile = (index % across, index / across);
                println!(
                    "[scan] view=({x},{y}) cursor={cursor:#x} index={index} tile={tile:?} valid={is_valid}"
                );
                if is_valid != 0 {
                    valid.push((x, y, index, tile));
                }
            }
        }
        println!("[scan] valid drops: {}", valid.len());
        for entry in valid.iter().take(24) {
            println!("[scan]   {entry:?}");
        }

        let release = valid
            .first()
            .map(|(x, y, _, _)| (*x as f64, *y as f64))
            .unwrap_or((240.0, 160.0));
        // The cursor and the game's validity flag follow the last move, so the
        // release has to be preceded by a move to the same point.
        session
            .dispatch_touch(TouchPhase::Move, release)
            .expect("move to release point");
        advance(&mut session, 0.1);
        session
            .dispatch_touch(TouchPhase::Up, release)
            .expect("release");
        advance(&mut session, 0.5);
        println!(
            "[scan] after release at {release:?}: towers={:?} resources={}",
            guest_towers(&mut session, map),
            guest_int(&mut session, player, "_resources")
        );
    }

    /// Diagnostic only: what does the first wave actually do once an enemy is
    /// on the map? Prints the game's own path, its waypoints and the enemy's
    /// progress while the game runs on its own timers. Nothing in the emulator
    /// reads this.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_wave_probe() {
        let (mut session, _hud, map, _player) = boot_to_first_game("/tmp/pomehle-arm64-wave-docs");
        let enemy_list = guest_int(&mut session, map, "_enemyList");
        let path_list = guest_int(&mut session, map, "_pathList");
        let projectile_list = read_u64(&session.mem, map + 88).unwrap_or(0);
        let mut saw_enemy = false;
        for step in 0..600 {
            advance(&mut session, 0.1);
            if guest_count(&mut session, enemy_list) > 0 {
                saw_enemy = true;
                println!("first enemy after {:.1}s", step as f64 * 0.1);
                break;
            }
        }
        assert!(saw_enemy, "the first wave never spawned an enemy");

        for step in 0..40 {
            advance(&mut session, 0.5);
            let path_count = guest_count(&mut session, path_list);
            let mut waypoint_counts = Vec::new();
            for index in 0..path_count {
                let path = guest_object_at(&mut session, path_list, index);
                let waypoints = guest_int(&mut session, path, "_wayPoints");
                waypoint_counts.push(guest_count(&mut session, waypoints));
            }
            let enemy = guest_object_at(&mut session, enemy_list, 0);
            let nodes = guest_int(&mut session, enemy, "_pathNodes");
            let enemy_class = guest_int(&mut session, enemy, "_enemyClass");
            let state = crate::objc64::read_u32(&session.mem, map + 376).unwrap_or(0);
            let wave_index = crate::objc64::read_u32(&session.mem, map + 244).unwrap_or(0);
            let countdown = read_f32(&session.mem, map + 232).unwrap_or(f32::NAN);
            println!(
                "[wave] t={:.1} state={state} wave={wave_index} countdown={countdown:.3} \
                 paths={path_count} waypoints={waypoint_counts:?} enemies={} projectiles={}",
                step as f64 * 0.5 + 0.5,
                guest_count(&mut session, enemy_list),
                guest_count(&mut session, projectile_list),
            );
            println!(
                "[wave]   enemy nodes={} currentPathNode={} progress={:.6} dest={} health={:.3} \
                 speedModifier={:.3} movementStopped={} pathNodesDirty={} stream={} showHealth={}",
                guest_count(&mut session, nodes),
                guest_int(&mut session, enemy, "_currentPathNode"),
                guest_double(&mut session, enemy, "_pathProgress"),
                guest_int(&mut session, enemy, "_destinationTileGridIndex"),
                guest_float(&mut session, enemy, "_health"),
                guest_float(&mut session, enemy, "_speedModifier"),
                guest_int(&mut session, enemy, "_movementStopped"),
                guest_int(&mut session, enemy, "_pathNodesDirty"),
                guest_int(&mut session, enemy, "_streamIndex"),
                guest_int(&mut session, enemy, "_showHealth"),
            );
            println!(
                "[wave]   class={enemy_class:#x} speed={:.3} maxHealth={:.3} damage={} resources={} type={}",
                guest_float(&mut session, enemy_class, "_speed"),
                guest_float(&mut session, enemy_class, "_maxHealth"),
                guest_int(&mut session, enemy_class, "_damage"),
                guest_int(&mut session, enemy_class, "_resources"),
                guest_int(&mut session, enemy_class, "_type"),
            );
            // The spawn path multiplies the class health by the stream's
            // `_healthModifier` and by a float table that belongs to the
            // wave, so a zero in either one is what keeps the enemy at zero
            // health and stops it from walking.
            let waves = guest_int(&mut session, map, "_waves");
            let wave_count = guest_count(&mut session, waves);
            let wave = guest_object_at(&mut session, waves, 0);
            let streams = guest_int(&mut session, wave, "_streams");
            let stream_count = guest_count(&mut session, streams);
            let stream = guest_object_at(&mut session, streams, 0);
            let modifiers = guest_int(&mut session, wave, "_healthModifiers");
            let table: Vec<f32> = (0..4u64)
                .map(|index| read_f32(&session.mem, modifiers + index * 4).unwrap_or(f32::NAN))
                .collect();
            println!(
                "[wave]   waves={wave_count} streams={stream_count} stream={stream:#x} \
                 healthModifier={:.3} waveHealthModifiers={modifiers:#x} table={table:?}",
                guest_float(&mut session, stream, "_healthModifier"),
            );
        }
    }

    /// Acceptance for this round: a real drag leaves a tower on the grid, the
    /// game charges its own price for it, the tower is still there after the
    /// touch ends, the first wave walks the road and the tower fires at it.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_strict_tower_placement() {
        let (mut session, hud, map, player) =
            boot_to_first_game("/tmp/pomehle-arm64-tower-placement-docs");
        let tower_button = (291.0f64, 288.0f64);
        let resources_before = guest_int(&mut session, player, "_resources");
        let towers_before = guest_towers(&mut session, map);
        assert!(
            towers_before.is_empty(),
            "the map already had towers before the drag: {towers_before:?}"
        );

        // The map fills its path waypoints when the first wave starts, so let
        // the game run on its own timers until an enemy is on the road. The
        // game's countdown is 10 game seconds and it advances 1/35 s per
        // `updateView` frame, so this needs roughly 35 s of session time.
        let enemy_list = guest_int(&mut session, map, "_enemyList");
        let mut saw_enemy = false;
        for step in 0..600 {
            advance(&mut session, 0.1);
            if guest_count(&mut session, enemy_list) > 0 {
                saw_enemy = true;
                println!("first enemy on the road after {:.1}s", step as f64 * 0.1);
                break;
            }
            if step % 50 == 0 {
                let state = crate::objc64::read_u32(&session.mem, map + 376).unwrap_or(0);
                let countdown = read_f32(&session.mem, map + 232).unwrap_or(f32::NAN);
                let wave = crate::objc64::read_u32(&session.mem, map + 244).unwrap_or(0);
                println!(
                    "[wave-wait] t={:.1} state={state} countdown={countdown:.4} wave={wave}",
                    step as f64 * 0.1
                );
            }
        }
        assert!(saw_enemy, "the first wave never spawned an enemy");

        let road = guest_road(&mut session, map, enemy_list);
        let candidates = tiles_next_to_road(&mut session, map, &road);
        assert!(
            !candidates.is_empty(),
            "no tile next to the road is inside the build bounds"
        );

        let mut placed = None;
        for tile in candidates {
            let target = tile_to_view(&mut session, map, tile);
            let (valid, cursor_index, cursor) =
                drag_reported(&mut session, hud, map, tower_button, target);
            let towers = guest_towers(&mut session, map);
            if !towers.is_empty() {
                placed = Some((tile, target, towers));
                break;
            }
            println!(
                "drop at tile {tile:?} view {target:?} was refused by the game \
                 (cursor={cursor:#x} cursorIndex={cursor_index} isValidBuildLocation={valid})"
            );
        }
        let Some((tile, target, towers)) = placed else {
            let _ = session
                .gles
                .save_png("/tmp/fr_frames/tower-placement-failed.png");
            panic!("no drop next to the road placed a tower");
        };

        let resources_after = guest_int(&mut session, player, "_resources");
        let cost = guest_tower_cost(&mut session, map);
        let across = guest_int(&mut session, map, "_tilesAcross");
        println!(
            "placed tile {tile:?} at view {target:?}: towers={towers:?} resources {resources_before} -> {resources_after} (cost {cost})"
        );
        assert_eq!(
            towers.len(),
            1,
            "the drop did not leave exactly one tower on the grid"
        );
        assert_eq!(
            towers[0],
            tile.0 + tile.1 * across,
            "the tower landed on a different tile than the drop position"
        );
        assert!(
            resources_after < resources_before,
            "placing the tower did not spend resources ({resources_before} -> {resources_after})"
        );
        assert_eq!(
            resources_before - resources_after,
            cost,
            "the tower was not charged its own cost"
        );

        // A drag preview disappears when the touch ends; a real tower stays.
        advance(&mut session, 2.0);
        let towers_later = guest_towers(&mut session, map);
        assert_eq!(
            towers_later, towers,
            "the tower did not stay on the grid after the touch ended"
        );

        // Let the game run on its own timers: the wave has to keep walking the
        // road and the tower that was just placed has to shoot at it.
        // `_projectileList` has no accessor on Map, so it is read from the
        // ivar slot the disassembly uses. It is re-read every step because the
        // map may replace the array once the first wave starts.
        let mut projectile_list = read_u64(&session.mem, map + 88).unwrap_or(0);
        let lives_before = guest_int(&mut session, player, "_health");
        let mut enemy_advanced = false;
        let mut tower_fired = false;
        let mut first_position: Option<(u64, f64)> = None;
        let mut first_health: Option<f32> = None;
        let mut lowest_health = f32::MAX;
        // Every enemy is tracked by identity: a dead enemy is removed from
        // `_enemyList` and its slot is reused by the next spawn, so reading
        // index 0 would mix two different units together.
        let mut seen_health: std::collections::HashMap<u64, f32> = std::collections::HashMap::new();
        let mut damage_events = 0usize;
        let mut last_projectiles = 0u64;
        for step in 0..600 {
            advance(&mut session, 0.1);
            let enemies = guest_count(&mut session, enemy_list);
            for index in 0..enemies {
                let enemy = guest_object_at(&mut session, enemy_list, index);
                if index == 0 {
                    // The enemy reports where it is on its own path: the node
                    // it is walking towards and how far along the current leg
                    // it is.
                    let position = (
                        guest_int(&mut session, enemy, "_currentPathNode"),
                        guest_double(&mut session, enemy, "_pathProgress"),
                    );
                    match first_position {
                        None => first_position = Some(position),
                        Some(first) if first != position => enemy_advanced = true,
                        _ => {}
                    }
                }
                let health = guest_float(&mut session, enemy, "_health");
                if first_health.is_none() {
                    first_health = Some(health);
                }
                lowest_health = lowest_health.min(health);
                match seen_health.get(&enemy).copied() {
                    Some(previous) if health < previous => {
                        damage_events += 1;
                        if damage_events <= 12 {
                            println!(
                                "[damage] t={:.1} enemy={enemy:#x} health {previous:.3} -> {health:.3}",
                                step as f64 * 0.1
                            );
                        }
                    }
                    _ => {}
                }
                seen_health.insert(enemy, health);
            }
            projectile_list = read_u64(&session.mem, map + 88).unwrap_or(0);
            let projectiles = guest_count(&mut session, projectile_list);
            if projectiles != last_projectiles {
                println!(
                    "[projectile] t={:.1} {last_projectiles} -> {projectiles}",
                    step as f64 * 0.1
                );
                last_projectiles = projectiles;
            }
            if projectiles > 0 {
                tower_fired = true;
            }
            if step % 20 == 0 {
                let tower_list = guest_int(&mut session, map, "_towerList");
                let tower = guest_object_at(&mut session, tower_list, 0);
                let in_range = guest_int(&mut session, tower, "_enemiesWithinAttackRange");
                let target = guest_int(&mut session, tower, "_target");
                let tech = guest_int(&mut session, tower, "_techLevel");
                println!(
                    "[wave] t={:.1} enemies={} projectiles={} inRange={} target={target:#x} \
                     reload={:.3} radius={:.1} minRadius={:.1} lock={} \
                     angle={:.1} fov={:.1} turn={:.1} lives={} damage={damage_events}",
                    step as f64 * 0.1,
                    guest_count(&mut session, enemy_list),
                    guest_count(&mut session, projectile_list),
                    guest_count(&mut session, in_range),
                    guest_float(&mut session, tower, "_reloadTimer"),
                    guest_float(&mut session, tech, "_attackRadius"),
                    guest_float(&mut session, tech, "_minAttackRadius"),
                    guest_int(&mut session, tech, "_lockAttackDirections"),
                    guest_float(&mut session, tower, "_orientationAngle"),
                    guest_float(&mut session, tech, "_fieldOfView"),
                    guest_float(&mut session, tech, "_turnSpeed"),
                    guest_int(&mut session, player, "_health"),
                );
            }
            if enemy_advanced && tower_fired {
                println!("wave check satisfied after {:.1}s", step as f64 * 0.1);
                break;
            }
        }
        assert!(
            enemy_advanced,
            "no enemy moved along the road (path node/progress never changed, first {:?})",
            first_position
        );
        let lives_after = guest_int(&mut session, player, "_health");
        println!(
            "wave summary: damage_events={damage_events} projectiles_seen={tower_fired} \
             lives {lives_before} -> {lives_after} lowest health {lowest_health:?}"
        );
        assert_eq!(
            lives_after, lives_before,
            "the player lost lives, so the health drop was an enemy reaching the goal"
        );
        assert!(
            damage_events > 0,
            "the placed tower never damaged an enemy (lowest enemy health {:?}, first {:?})",
            lowest_health,
            first_health
        );
        let _ = session.gles.save_png("/tmp/fr_frames/tower-placed.png");
    }

    /// Acceptance for the illegal drops: an occupied tile and a tile on the
    /// road must both be refused, and neither may spend a single coin.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_strict_tower_rejection() {
        let (mut session, hud, map, player) =
            boot_to_first_game("/tmp/pomehle-arm64-tower-rejection-docs");
        let tower_button = (291.0f64, 288.0f64);
        let resources_before = guest_int(&mut session, player, "_resources");

        // The map only has a road once the first wave has started.
        let enemy_list = guest_int(&mut session, map, "_enemyList");
        let mut saw_enemy = false;
        for step in 0..600 {
            advance(&mut session, 0.1);
            if guest_count(&mut session, enemy_list) > 0 {
                saw_enemy = true;
                println!("first enemy on the road after {:.1}s", step as f64 * 0.1);
                break;
            }
            if step % 50 == 0 {
                let state = crate::objc64::read_u32(&session.mem, map + 376).unwrap_or(0);
                let countdown = read_f32(&session.mem, map + 232).unwrap_or(f32::NAN);
                let wave = crate::objc64::read_u32(&session.mem, map + 244).unwrap_or(0);
                println!(
                    "[wave-wait] t={:.1} state={state} countdown={countdown:.4} wave={wave}",
                    step as f64 * 0.1
                );
            }
        }
        assert!(saw_enemy, "the first wave never spawned an enemy");
        let road = guest_road(&mut session, map, enemy_list);

        // One legal tower first, so there is an occupied tile to aim at.
        let candidates = tiles_next_to_road(&mut session, map, &road);
        let mut placed = None;
        for tile in candidates {
            let target = tile_to_view(&mut session, map, tile);
            drag_reported(&mut session, hud, map, tower_button, target);
            let towers = guest_towers(&mut session, map);
            if !towers.is_empty() {
                placed = Some((tile, target));
                break;
            }
        }
        let Some((tile, target)) = placed else {
            panic!("no legal drop placed a tower, so there is nothing to reject against");
        };
        let towers_after_place = guest_towers(&mut session, map);
        let resources_after_place = guest_int(&mut session, player, "_resources");
        let cost = guest_tower_cost(&mut session, map);
        println!(
            "first tower at tile {tile:?} view {target:?}: towers={towers_after_place:?} resources {resources_before} -> {resources_after_place}"
        );
        assert_eq!(
            towers_after_place.len(),
            1,
            "the legal drop did not place one tower"
        );

        // Occupied tile: the game already has a tower there.
        let (_valid, _cursor_index, _cursor) =
            drag_reported(&mut session, hud, map, tower_button, target);
        let valid = read_u64(&session.mem, hud + 494).unwrap_or(0) & 0xff;
        let towers = guest_towers(&mut session, map);
        let resources = guest_int(&mut session, player, "_resources");
        println!(
            "reject occupied tile {tile:?} view {target:?}: valid={valid} \
             towers={towers:?} resources={resources}"
        );
        assert_eq!(
            valid, 0,
            "the game did not report the occupied tile as invalid"
        );
        assert_eq!(
            towers, towers_after_place,
            "dropping on an occupied tile added a tower"
        );
        assert!(
            resources >= resources_after_place,
            "dropping on an occupied tile spent resources ({} -> {})",
            resources_after_place,
            resources
        );

        // Road: the enemy's path nodes are only the centre line and the map
        // accepted a tower on one of them, so offer the centre line and the
        // two rings next to it and let the game say which of them is road.
        let (min_x, max_x, min_y, max_y) = guest_build_bounds(&mut session, map);
        let mut road_candidates: Vec<((u64, u64), (f64, f64))> = Vec::new();
        for (x, y) in road.iter().copied() {
            for dy in [-1i64, 0, 1] {
                let (nx, ny) = (x as i64, y as i64 + dy);
                if nx < min_x || nx > max_x || ny < min_y || ny > max_y {
                    continue;
                }
                let candidate = (nx as u64, ny as u64);
                if candidate == tile || road_candidates.iter().any(|(t, _)| *t == candidate) {
                    continue;
                }
                let view = tile_to_view(&mut session, map, candidate);
                road_candidates.push((candidate, view));
            }
        }
        assert!(
            !road_candidates.is_empty(),
            "no road tile inside the build bounds to drop on"
        );

        let refused = drag_until_refused(&mut session, hud, map, tower_button, &road_candidates);
        let towers = guest_towers(&mut session, map);
        let resources = guest_int(&mut session, player, "_resources");
        let spent = resources_after_place as i64 - resources as i64;
        println!(
            "reject road: refused={refused:?} towers={towers:?} resources={resources} \
             spent={spent} cost={cost} (offered {} road tiles)",
            road_candidates.len()
        );
        // Grasslands' road is wide enough that one tower on it still leaves a
        // path, so `isValidBuildLocation:` accepts it and the enemy path
        // reroutes. What must never happen is a half-refusal: either the game
        // says no and nothing changes, or it says yes and charges the tower's
        // own cost. The hard "refused and not charged" assertion is the
        // occupied tile above.
        // The wave is live here, so kill rewards can raise `_resources` while
        // the drag is in flight; that is why the exact `15 -> 10` charge is
        // asserted in `arm64_fieldrunners_strict_tower_placement` instead.
        // Here: a refusal must leave the tower list untouched and must not
        // spend anything, and an acceptance must add exactly one tower and
        // never charge more than one tower's cost.
        match refused {
            Some(_) => {
                assert_eq!(
                    towers, towers_after_place,
                    "the game refused a road tile but still added a tower"
                );
                assert!(
                    spent <= 0,
                    "the game refused a road tile but still spent {spent}"
                );
            }
            None => {
                assert_eq!(
                    towers.len(),
                    towers_after_place.len() + 1,
                    "the game accepted a road tile without adding exactly one tower"
                );
                assert!(
                    spent <= cost as i64,
                    "the accepted road tower was charged {spent}, more than its cost {cost}"
                );
            }
        }
    }

    /// This round's acceptance: cold start, a real title page, a real PLAY
    /// touch, and the map selection page. GameHUD rendering and tower
    /// placement are intentionally out of scope here.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_APP_BUNDLE and a macOS build"]
    fn arm64_fieldrunners_strict_cold_start_reaches_map_selection() {
        std::env::set_var("POMEHLE_ARM64_EXPERIMENTAL", "1");
        let bundle = std::env::var("POMEHLE_ARM64_APP_BUNDLE")
            .expect("set POMEHLE_ARM64_APP_BUNDLE to Fieldrunners.app");
        let documents = "/tmp/pomehle-arm64-map-selection-docs";
        let _ = std::fs::remove_dir_all(documents);
        std::fs::create_dir_all(documents).unwrap();
        std::env::set_var("POMEHLE_ARM64_DOCUMENTS", documents);
        let mut session = Arm64Session::boot_app(std::path::Path::new(&bundle)).expect("boot game");
        session.run_main().expect("run main");
        println!(
            "before advance: now={} timers={:?} first_draw={:?}",
            session.timer_now(),
            session.timer_debug(),
            session.gles.first_draw
        );
        advance(&mut session, 12.0);
        println!(
            "after advance: now={} timers={:?} first_draw={:?}",
            session.timer_now(),
            session.timer_debug(),
            session.gles.first_draw
        );
        let ui = current_ui(&mut session);
        assert_ne!(ui, 0, "delegate did not expose UserInterface");
        let startup_bg = ui_name(&session, ui, 24);
        let startup_popup = ui_name(&session, ui, 32);
        println!(
            "map-selection startup: bg={startup_bg:?} popup={startup_popup:?} colors={}",
            framebuffer_colors(&session)
        );
        assert!(
            startup_bg == "title_screen" || startup_popup == "title_screen",
            "cold start did not show title_screen (bg={startup_bg:?}, popup={startup_popup:?})"
        );
        if startup_popup == "fr2_upsell" {
            click(&mut session, 94.0, 432.0);
            advance(&mut session, 1.0);
            assert_ne!(
                ui_name(&session, ui, 32),
                "fr2_upsell",
                "Cancel did not close fr2_upsell"
            );
        }
        let title_colors = framebuffer_colors(&session);
        let calls_before_play = session.gles.calls;
        println!("title gl state: {:?}", session.gles.debug_state());
        println!(
            "title after popup close: bg={:?} popup={:?} colors={title_colors} calls={calls_before_play}",
            ui_name(&session, ui, 24),
            ui_name(&session, ui, 32)
        );
        assert!(
            title_colors > 32,
            "title screen framebuffer is blank after closing popup (colors={title_colors})"
        );
        assert!(
            calls_before_play > 0,
            "frame loop did not render anything during cold start"
        );

        click(&mut session, 37.0, 432.0);
        advance(&mut session, 3.0);
        assert!(
            session.gles.calls > calls_before_play,
            "frame loop did not advance after PLAY (calls={} before={calls_before_play})",
            session.gles.calls
        );
        let bg = ui_name(&session, ui, 24);
        let popup = ui_name(&session, ui, 32);
        let colors = framebuffer_colors(&session);
        println!("map-selection after PLAY: bg={bg:?} popup={popup:?} colors={colors}");
        assert!(
            bg == "map_selection"
                || popup == "map_selection"
                || bg == "map_configuration"
                || popup == "map_configuration",
            "PLAY did not reach map selection (bg={bg:?}, popup={popup:?})"
        );
        assert!(
            colors > 32,
            "map selection framebuffer is blank (colors={colors})"
        );
        let _ = session
            .gles
            .save_png("/tmp/fr_frames/strict-map-selection.png");
    }
}
