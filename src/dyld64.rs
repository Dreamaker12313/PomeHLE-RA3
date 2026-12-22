/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Minimal dyld binding for the experimental ARM64 path.
//!
//! iOS 11-era ARM64 images use `LC_DYLD_INFO_ONLY` byte-code streams for
//! rebasing and binding. This module interprets those streams and points each
//! imported pointer at an HLE trampoline: a tiny guest-code sequence
//! `svc #index; ret` that the AArch64 CPU turns into a host call, returning to
//! the caller via `x30` exactly like a normal function.
//!
//! Deliberately not implemented yet:
//! - chained fixups (iOS 13+); detected and rejected with a clear error,
//! - export trie (`dlsym` of the main image),
//! - lazy binding on first use (we bind all lazy pointers eagerly; the guest
//!   cannot observe the difference because the stub just loads the pointer).

use crate::mach_o64::{LoadedImage64, Segment64Info};
use crate::mem64::Mem64;
use std::collections::HashMap;
use std::rc::Rc;

/// HLE trampoline arenas live here, away from the app's `__TEXT`
/// (0x1_0000_0000), the future stack (0x7_...) and heap.
pub const TRAMPOLINE_BASE: u64 = 0x5_0000_0000;
const TRAMPOLINE_ARENA_SIZE: u64 = 64 * 1024;
const TRAMPOLINE_SLOT_SIZE: u64 = 8;
const MAX_SVC_INDEX: u32 = 0xffff;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundSymbol {
    pub name: String,
    /// Guest address of the pointer that was written.
    pub address: u64,
    /// Guest address the pointer now contains (a trampoline, or a real object
    /// address when the resolver supplied one directly).
    pub trampoline: u64,
    /// True when the pointer holds a real guest address rather than an HLE
    /// trampoline, e.g. `_OBJC_CLASS_$_NSObject`.
    pub direct: bool,
}

/// What the host wants dyld to write for an imported symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolResolution {
    /// Write this guest address directly (class objects, data symbols).
    Address(u64),
    /// Write an HLE trampoline that halts with `Svc(index)`.
    Trampoline,
    /// No implementation: still write a trampoline, and report the symbol.
    Missing,
}

#[derive(Debug, Default)]
pub struct BindReport {
    pub bound: Vec<BoundSymbol>,
    /// Symbols the host has no implementation for. They still get a
    /// trampoline so execution can continue to the next blocker, but a
    /// caller can use this list to report what is missing.
    pub unresolved: Vec<String>,
    pub rebased: usize,
    pub weak_bound: usize,
}

/// Owns the trampoline arena and the SVC index to symbol mapping.
pub struct Arm64Dyld {
    arena_base: u64,
    next_index: u32,
    by_name: HashMap<String, u64>,
    /// `names[index]` is the symbol for `svc #index`; index 0 is unused.
    names: Vec<Rc<str>>,
    fast_tls_mapped: bool,
}

impl Arm64Dyld {
    pub fn new(mem: &mut Mem64) -> Result<Self, String> {
        mem.map_zeroed_range(TRAMPOLINE_BASE, TRAMPOLINE_ARENA_SIZE)
            .map_err(|e| format!("Could not map HLE trampoline arena: {e}"))?;
        Ok(Self {
            arena_base: TRAMPOLINE_BASE,
            next_index: 1,
            by_name: HashMap::new(),
            names: vec![Rc::from("")],
            fast_tls_mapped: false,
        })
    }

    /// Symbol behind an `svc #index` halt, if any.
    pub fn symbol_for_svc(&self, index: u32) -> Option<&str> {
        match self.names.get(index as usize) {
            Some(name) => {
                let text: &str = name;
                if text.is_empty() {
                    None
                } else {
                    Some(text)
                }
            }
            None => None,
        }
    }

    /// Cheaply cloneable symbol name for the hot `dispatch_svc` path, which
    /// must not keep `self` borrowed while it mutates the session.
    pub fn symbol_for_svc_rc(&self, index: u32) -> Option<Rc<str>> {
        self.names
            .get(index as usize)
            .filter(|name| !name.is_empty())
            .cloned()
    }

    pub fn trampoline_for(&mut self, name: &str, mem: &mut Mem64) -> Result<u64, String> {
        if let Some(address) = self.by_name.get(name) {
            return Ok(*address);
        }
        // `_pthread_getspecific` is how IL2CPP reads every thread-static
        // field, so tile loops call it millions of times per second. A
        // 10-instruction guest stub avoids an SVC round trip per call.
        if (name == "_pthread_getspecific" || name == "_pthread_self")
            && std::env::var_os("POMEHLE_ARM64_FAST_TLS").is_some()
        {
            let page = self.arena_base + TRAMPOLINE_ARENA_SIZE;
            if !self.fast_tls_mapped {
                mem.map_zeroed_range(page, 0x1000)
                    .map_err(|e| format!("Could not map fast TLS stub: {e}"))?;
                let code: [u32; 10] = [
                    0xd53b_d041, // mrs x1, tpidr_el0
                    0xb400_00e1, // cbz x1, +32
                    0xd104_0002, // sub x2, x0, #0x100
                    0xf108_005f, // cmp x2, #0x200
                    0x5400_0082, // b.hs +16
                    0x9104_0042, // add x2, x2, #0x100
                    0xf862_7820, // ldr x0, [x1, x2, lsl #3]
                    0xd65f_03c0, // ret
                    0xd280_0000, // mov x0, #0
                    0xd65f_03c0, // ret
                ];
                let mut bytes = [0u8; 40];
                for (index, insn) in code.iter().enumerate() {
                    bytes[index * 4..index * 4 + 4].copy_from_slice(&insn.to_le_bytes());
                }
                mem.write_bytes(page, &bytes)
                    .ok_or("Could not write fast TLS stub")?;
                // mrs x0, tpidr_el0 ; ret
                let self_stub: [u32; 2] = [0xd53b_d040, 0xd65f_03c0];
                let mut bytes = [0u8; 8];
                for (index, insn) in self_stub.iter().enumerate() {
                    bytes[index * 4..index * 4 + 4].copy_from_slice(&insn.to_le_bytes());
                }
                mem.write_bytes(page + 0x100, &bytes)
                    .ok_or("Could not write fast pthread_self stub")?;
                self.fast_tls_mapped = true;
            }
            let fast = if name == "_pthread_getspecific" {
                page
            } else {
                page + 0x100
            };
            self.by_name.insert(name.to_string(), fast);
            return Ok(fast);
        }
        if self.next_index > MAX_SVC_INDEX {
            return Err("Too many HLE symbols for a 16-bit SVC index".into());
        }
        let slot = (self.next_index as u64 - 1) * TRAMPOLINE_SLOT_SIZE;
        if slot + TRAMPOLINE_SLOT_SIZE > TRAMPOLINE_ARENA_SIZE {
            return Err("HLE trampoline arena exhausted".into());
        }
        let address = self.arena_base + slot;
        // svc #index ; ret
        let svc = 0xd400_0001u32 | ((self.next_index & 0xffff) << 5);
        let ret = 0xd65f_03c0u32;
        mem.write_bytes(address, &svc.to_le_bytes())
            .ok_or("Could not write HLE trampoline")?;
        mem.write_bytes(address + 4, &ret.to_le_bytes())
            .ok_or("Could not write HLE trampoline")?;
        self.by_name.insert(name.to_string(), address);
        self.names.push(Rc::from(name));
        self.next_index += 1;
        Ok(address)
    }

    /// Interpret rebase/bind/lazy-bind streams for one image.
    ///
    /// `resolve` reports whether the host implements a symbol. Unknown symbols
    /// are still bound (to a trampoline that will report `Svc(index)`), so the
    /// first missing dependency is observable instead of a hard failure.
    pub fn bind_image(
        &mut self,
        bytes: &[u8],
        image: &LoadedImage64,
        mem: &mut Mem64,
        slide: u64,
        resolve: &mut dyn FnMut(&str) -> SymbolResolution,
    ) -> Result<BindReport, String> {
        let rebased = self.rebase_image(bytes, image, mem, slide)?;
        let mut report = self.bind_symbols(bytes, image, mem, slide, resolve)?;
        report.rebased = rebased;
        Ok(report)
    }

    /// Slide local pointers for one image without binding external symbols.
    /// The framework loader uses this before parsing ObjC metadata so that
    /// class list, selector and method pointers already carry the image slide
    /// while classes are registered ahead of symbol binding.
    pub fn rebase_image(
        &mut self,
        bytes: &[u8],
        image: &LoadedImage64,
        mem: &mut Mem64,
        slide: u64,
    ) -> Result<usize, String> {
        if image.has_chained_fixups {
            return Err(
                "Image uses LC_DYLD_CHAINED_FIXUPS, which the ARM64 dyld layer does not support yet"
                    .into(),
            );
        }
        let Some(info) = image.dyld_info else {
            return Ok(0);
        };
        if info.rebase_size == 0 {
            return Ok(0);
        }
        let stream = stream_at(bytes, info.rebase_off, info.rebase_size, "rebase")?;
        rebase_stream(stream, image, mem, slide)
    }

    /// Bind external symbols (including lazy and weak streams) for an image
    /// whose local pointers were already rebased. Rebase is deliberately not
    /// repeated here.
    pub fn bind_symbols(
        &mut self,
        bytes: &[u8],
        image: &LoadedImage64,
        mem: &mut Mem64,
        slide: u64,
        resolve: &mut dyn FnMut(&str) -> SymbolResolution,
    ) -> Result<BindReport, String> {
        if image.has_chained_fixups {
            return Err(
                "Image uses LC_DYLD_CHAINED_FIXUPS, which the ARM64 dyld layer does not support yet"
                    .into(),
            );
        }
        let Some(info) = image.dyld_info else {
            return Ok(BindReport::default());
        };

        let mut report = BindReport::default();
        let mut resolved_cache: HashMap<String, SymbolResolution> = HashMap::new();

        if info.bind_size > 0 {
            let stream = stream_at(bytes, info.bind_off, info.bind_size, "bind")?;
            bind_stream(
                stream,
                false,
                image,
                mem,
                slide,
                self,
                resolve,
                &mut resolved_cache,
                &mut report,
            )?;
        }
        if info.lazy_bind_size > 0 {
            let stream = stream_at(bytes, info.lazy_bind_off, info.lazy_bind_size, "lazy bind")?;
            bind_stream(
                stream,
                true,
                image,
                mem,
                slide,
                self,
                resolve,
                &mut resolved_cache,
                &mut report,
            )?;
        }
        if info.weak_bind_size > 0 {
            let stream = stream_at(bytes, info.weak_bind_off, info.weak_bind_size, "weak bind")?;
            // Weak binds are applied like normal binds; a missing weak symbol
            // should be zero, but reporting it as unresolved is more useful
            // while the runtime is incomplete.
            let before = report.bound.len();
            bind_stream(
                stream,
                false,
                image,
                mem,
                slide,
                self,
                resolve,
                &mut resolved_cache,
                &mut report,
            )?;
            report.weak_bound = report.bound.len() - before;
        }
        Ok(report)
    }
}

fn stream_at<'a>(bytes: &'a [u8], offset: u32, size: u32, what: &str) -> Result<&'a [u8], String> {
    let start = offset as usize;
    let end = start
        .checked_add(size as usize)
        .ok_or_else(|| format!("{what} stream range overflows"))?;
    bytes
        .get(start..end)
        .ok_or_else(|| format!("{what} stream lies outside the image"))
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn u8(&mut self) -> Result<u8, String> {
        let byte = *self
            .bytes
            .get(self.pos)
            .ok_or("Truncated dyld opcode stream")?;
        self.pos += 1;
        Ok(byte)
    }

    fn uleb(&mut self) -> Result<u64, String> {
        let mut result = 0u64;
        let mut shift = 0u32;
        loop {
            let byte = self.u8()?;
            if shift >= 64 {
                return Err("ULEB128 overflow".into());
            }
            result |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
    }

    fn sleb(&mut self) -> Result<i64, String> {
        let mut result = 0i64;
        let mut shift = 0u32;
        loop {
            let byte = self.u8()?;
            if shift >= 64 {
                return Err("SLEB128 overflow".into());
            }
            result |= ((byte & 0x7f) as i64) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                if shift < 64 && byte & 0x40 != 0 {
                    result |= -1i64 << shift;
                }
                return Ok(result);
            }
        }
    }

    fn cstr(&mut self) -> Result<String, String> {
        let start = self.pos;
        let end = self.bytes[start..]
            .iter()
            .position(|b| *b == 0)
            .map(|i| start + i)
            .ok_or("Unterminated symbol name in dyld stream")?;
        let name = String::from_utf8(self.bytes[start..end].to_vec())
            .map_err(|_| "Symbol name is not UTF-8")?;
        self.pos = end + 1;
        Ok(name)
    }
}

fn segment_address(
    segments: &[Segment64Info],
    segment: usize,
    offset: u64,
    slide: u64,
    write_size: u64,
) -> Result<u64, String> {
    let seg = segments
        .get(segment)
        .ok_or_else(|| format!("dyld segment index {segment} out of range"))?;
    let end = offset
        .checked_add(write_size)
        .ok_or("dyld segment offset overflow")?;
    if end > seg.vmsize {
        return Err(format!(
            "dyld write at {}+{:#x} exceeds segment {} size {:#x}",
            seg.name, offset, seg.name, seg.vmsize
        ));
    }
    seg.vmaddr
        .checked_add(slide)
        .and_then(|base| base.checked_add(offset))
        .ok_or_else(|| "dyld address overflow".to_string())
}

fn write_pointer(mem: &mut Mem64, address: u64, value: u64) -> Result<(), String> {
    mem.write_bytes(address, &value.to_le_bytes())
        .ok_or_else(|| format!("dyld write at {address:#x} is outside mapped memory"))
}

/// `ADD_ADDR_ULEB` is documented as unsigned, but ld64 emits negative
/// displacements as a 64-bit two's-complement value (e.g. `-0x320` becomes
/// 0xffff_ffff_ffff_fce0) when compacting class-reference binds. Apple's dyld
/// applies the delta with signed arithmetic, and so must we.
fn add_delta(offset: u64, delta: u64) -> Result<u64, String> {
    let new = offset as i128 + (delta as i64) as i128;
    if new < 0 || new > u64::MAX as i128 {
        return Err(format!(
            "dyld address delta {delta:#x} moves {offset:#x} out of range"
        ));
    }
    Ok(new as u64)
}

fn rebase_stream(
    stream: &[u8],
    image: &LoadedImage64,
    mem: &mut Mem64,
    slide: u64,
) -> Result<usize, String> {
    let mut reader = Reader::new(stream);
    let mut segment = 0usize;
    let mut offset = 0u64;
    let mut count = 0usize;

    let mut do_rebase = |segment: usize, offset: u64, mem: &mut Mem64| -> Result<(), String> {
        let address = segment_address(&image.all_segments, segment, offset, slide, 8)?;
        let mut raw = [0u8; 8];
        for (i, byte) in raw.iter_mut().enumerate() {
            *byte = mem
                .read_u8(address + i as u64)
                .ok_or_else(|| format!("rebase read at {address:#x} is unmapped"))?;
        }
        let value = u64::from_le_bytes(raw).wrapping_add(slide);
        write_pointer(mem, address, value)?;
        count += 1;
        Ok(())
    };

    while !reader.is_empty() {
        let byte = reader.u8()?;
        let opcode = byte & 0xf0;
        let imm = byte & 0x0f;
        match opcode {
            0x00 => break, // REBASE_OPCODE_DONE
            0x10 => {}     // SET_TYPE_IMM
            0x20 => {
                segment = imm as usize;
                offset = reader.uleb()?;
            }
            0x30 => {
                let delta = reader.uleb()?;
                offset = add_delta(offset, delta)?;
            }
            0x40 => {
                offset = offset
                    .checked_add((imm as u64) * 8)
                    .ok_or("rebase offset overflow")?
            }
            0x50 => {
                for _ in 0..imm {
                    do_rebase(segment, offset, mem)?;
                    offset = offset.checked_add(8).ok_or("rebase offset overflow")?;
                }
            }
            0x60 => {
                let times = reader.uleb()?;
                for _ in 0..times {
                    do_rebase(segment, offset, mem)?;
                    offset = offset.checked_add(8).ok_or("rebase offset overflow")?;
                }
            }
            0x70 => {
                do_rebase(segment, offset, mem)?;
                offset = add_delta(add_delta(offset, 8)?, reader.uleb()?)?;
            }
            0x80 => {
                let times = reader.uleb()?;
                let skip = reader.uleb()?;
                for _ in 0..times {
                    do_rebase(segment, offset, mem)?;
                    offset = offset
                        .checked_add(8)
                        .and_then(|v| v.checked_add(skip))
                        .ok_or("rebase offset overflow")?;
                }
            }
            _ => return Err(format!("Unknown rebase opcode {opcode:#x}")),
        }
    }
    Ok(count)
}

#[allow(clippy::too_many_arguments)]
fn bind_stream(
    stream: &[u8],
    lazy: bool,
    image: &LoadedImage64,
    mem: &mut Mem64,
    slide: u64,
    dyld: &mut Arm64Dyld,
    resolve: &mut dyn FnMut(&str) -> SymbolResolution,
    resolved_cache: &mut HashMap<String, SymbolResolution>,
    report: &mut BindReport,
) -> Result<(), String> {
    let mut reader = Reader::new(stream);
    let mut segment = 0usize;
    let mut offset = 0u64;
    let mut symbol: Option<String> = None;
    let mut done = false;

    let do_bind = |symbol: &str,
                   resolution: SymbolResolution,
                   segment: usize,
                   offset: u64,
                   mem: &mut Mem64,
                   dyld: &mut Arm64Dyld,
                   report: &mut BindReport|
     -> Result<(), String> {
        let address = segment_address(&image.all_segments, segment, offset, slide, 8)?;
        let (target, direct) = match resolution {
            SymbolResolution::Address(target) => (target, true),
            SymbolResolution::Trampoline | SymbolResolution::Missing => {
                (dyld.trampoline_for(symbol, mem)?, false)
            }
        };
        write_pointer(mem, address, target)?;
        report.bound.push(BoundSymbol {
            name: symbol.to_string(),
            address,
            trampoline: target,
            direct,
        });
        Ok(())
    };

    while !reader.is_empty() && !done {
        let byte = reader.u8()?;
        let opcode = byte & 0xf0;
        let imm = byte & 0x0f;
        match opcode {
            0x00 => {
                // DONE: ends a non-lazy stream; ends one lazy entry.
                if lazy {
                    symbol = None;
                    segment = 0;
                    offset = 0;
                } else {
                    done = true;
                }
            }
            0x10 | 0x20 | 0x30 => {
                // Dylib ordinal / special ordinal / weak flag: the host does
                // not model dylib identity yet.
                if opcode == 0x20 {
                    let _ = reader.uleb()?;
                }
            }
            0x40 => {
                // SET_SYMBOL_TRAILING_FLAGS_IMM
                symbol = Some(reader.cstr()?);
            }
            0x50 => {} // SET_TYPE_IMM
            0x60 => {
                let _ = reader.sleb()?; // addend
            }
            0x70 => {
                segment = imm as usize;
                offset = reader.uleb()?;
            }
            0x80 => {
                let delta = reader.uleb()?;
                offset = add_delta(offset, delta)
                    .map_err(|e| format!("{e} (stream pos {})", reader.pos))?;
            }
            0x90 | 0xa0 | 0xb0 | 0xc0 => {
                let name = symbol
                    .as_deref()
                    .ok_or("Bind opcode without a symbol name")?;
                let resolution = match resolved_cache.get(name) {
                    Some(cached) => *cached,
                    None => {
                        let resolution = resolve(name);
                        resolved_cache.insert(name.to_string(), resolution);
                        resolution
                    }
                };
                if resolution == SymbolResolution::Missing
                    && !report.unresolved.iter().any(|n| n == name)
                {
                    report.unresolved.push(name.to_string());
                }

                match opcode {
                    0x90 => {
                        do_bind(name, resolution, segment, offset, mem, dyld, report)?;
                        offset = offset.checked_add(8).ok_or_else(|| {
                            format!("bind offset overflow after DO_BIND: {offset:#x}")
                        })?;
                    }
                    0xa0 => {
                        do_bind(name, resolution, segment, offset, mem, dyld, report)?;
                        let delta = reader.uleb()?;
                        offset = add_delta(add_delta(offset, 8)?, delta)?;
                    }
                    0xb0 => {
                        do_bind(name, resolution, segment, offset, mem, dyld, report)?;
                        offset = offset
                            .checked_add((imm as u64) * 8)
                            .and_then(|v| v.checked_add(8))
                            .ok_or("bind offset overflow")?;
                    }
                    0xc0 => {
                        let times = reader.uleb()?;
                        let skip = reader.uleb()?;
                        for _ in 0..times {
                            do_bind(name, resolution, segment, offset, mem, dyld, report)?;
                            offset = offset
                                .checked_add(8)
                                .and_then(|v| v.checked_add(skip))
                                .ok_or("bind offset overflow")?;
                        }
                    }
                    _ => unreachable!(),
                }
            }
            _ => return Err(format!("Unknown bind opcode {opcode:#x}")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::arm64::Cpu64;
    use crate::cpu::CpuState;
    use crate::mach_o64::load_arm64_image;
    use crate::objc64::Objc64Runtime;

    const TEXT_VMADDR: u64 = 0x1_0000_0000;
    const CODE_OFFSET: u64 = 0x100;
    const POINTER_OFFSET: u64 = 0x300;
    const BIND_OFFSET: u64 = 0x380;

    /// Mach-O with one `__TEXT` segment, an `LC_MAIN`, and an
    /// `LC_DYLD_INFO_ONLY` whose lazy-bind stream binds `_hle_test` to the
    /// pointer at `__TEXT+0x300`.
    fn image_with_lazy_bind() -> Vec<u8> {
        // ldr x16, [pc, #0x200] ; blr x16 ; b .
        let mut bytes = vec![0u8; 0x400];
        let code = [0x5800_1010u32, 0xd63f_0200, 0x1400_0000];
        for (i, word) in code.iter().enumerate() {
            bytes[CODE_OFFSET as usize + i * 4..CODE_OFFSET as usize + i * 4 + 4]
                .copy_from_slice(&word.to_le_bytes());
        }
        let stream = {
            let mut s = Vec::new();
            s.push(0x70); // SET_SEGMENT_AND_OFFSET_ULEB, segment 0
            s.push(0x80); // ULEB 0x300
            s.push(0x06);
            s.push(0x40); // SET_SYMBOL_TRAILING_FLAGS_IMM
            s.extend_from_slice(b"_hle_test\0");
            s.push(0x90); // DO_BIND
            s.push(0x00); // DONE
            s
        };
        bytes[BIND_OFFSET as usize..BIND_OFFSET as usize + stream.len()].copy_from_slice(&stream);

        let mut header = Vec::new();
        // mach_header_64: ncmds=3, sizeofcmds=72+24+48=144
        for word in [0xfeedfacfu32, 0x0100_000c, 0, 2, 3, 144, 0, 0] {
            header.extend_from_slice(&word.to_le_bytes());
        }
        // LC_SEGMENT_64 __TEXT
        for word in [0x19u32, 72] {
            header.extend_from_slice(&word.to_le_bytes());
        }
        let mut name = [0u8; 16];
        name[..6].copy_from_slice(b"__TEXT");
        header.extend_from_slice(&name);
        header.extend_from_slice(&TEXT_VMADDR.to_le_bytes());
        header.extend_from_slice(&0x400u64.to_le_bytes());
        header.extend_from_slice(&0u64.to_le_bytes());
        header.extend_from_slice(&0x400u64.to_le_bytes());
        for word in [7u32, 5, 0, 0] {
            header.extend_from_slice(&word.to_le_bytes());
        }
        // LC_MAIN
        for word in [0x8000_0028u32, 24] {
            header.extend_from_slice(&word.to_le_bytes());
        }
        header.extend_from_slice(&CODE_OFFSET.to_le_bytes());
        header.extend_from_slice(&0u64.to_le_bytes());
        // LC_DYLD_INFO_ONLY
        for word in [0x8000_0022u32, 48] {
            header.extend_from_slice(&word.to_le_bytes());
        }
        for value in [
            0u32,
            0, // rebase off/size
            0,
            0, // bind off/size
            0,
            0, // weak bind off/size
            BIND_OFFSET as u32,
            (stream_len_of_bind()) as u32,
            0,
            0, // export off/size
        ] {
            header.extend_from_slice(&value.to_le_bytes());
        }
        bytes[..header.len()].copy_from_slice(&header);
        bytes
    }

    fn stream_len_of_bind() -> usize {
        // 1 (cmd) + 2 (segment + ULEB) + 1 (symbol cmd) + 10 (name + NUL)
        // + 1 (DO_BIND) + 1 (DONE)
        16
    }

    #[test]
    fn lazy_bind_points_stub_at_hle_trampoline() {
        let bytes = image_with_lazy_bind();
        let mut mem = Mem64::new();
        let image = load_arm64_image(&bytes, &mut mem, 0, "dyld").unwrap();
        let mut dyld = Arm64Dyld::new(&mut mem).unwrap();
        let report = dyld
            .bind_image(&bytes, &image, &mut mem, 0, &mut |name| {
                if name == "_hle_test" {
                    SymbolResolution::Trampoline
                } else {
                    SymbolResolution::Missing
                }
            })
            .unwrap();
        assert_eq!(report.bound.len(), 1);
        assert_eq!(report.bound[0].name, "_hle_test");
        assert!(report.unresolved.is_empty());

        // The pointer at __TEXT+0x300 now holds the trampoline address.
        let mut raw = [0u8; 8];
        for (i, byte) in raw.iter_mut().enumerate() {
            *byte = mem
                .read_u8(TEXT_VMADDR + POINTER_OFFSET + i as u64)
                .unwrap();
        }
        let target = u64::from_le_bytes(raw);
        assert_eq!(target, report.bound[0].trampoline);
        assert_eq!(target, TRAMPOLINE_BASE);

        // Execute: ldr; blr -> svc #1, and the dyld layer can name the symbol.
        let mut cpu = Cpu64::new();
        cpu.set_pc(image.entry_point);
        cpu.set_sp(0x2_0000_0000);
        match cpu.run(&mut mem, 1_000) {
            CpuState::Svc(index) => {
                assert_eq!(index, 1);
                assert_eq!(dyld.symbol_for_svc(index), Some("_hle_test"));
            }
            other => panic!("expected svc, got {other:?}"),
        }
    }

    #[test]
    fn unknown_symbol_is_bound_but_reported() {
        let bytes = image_with_lazy_bind();
        let mut mem = Mem64::new();
        let image = load_arm64_image(&bytes, &mut mem, 0, "dyld").unwrap();
        let mut dyld = Arm64Dyld::new(&mut mem).unwrap();
        let report = dyld
            .bind_image(&bytes, &image, &mut mem, 0, &mut |_| {
                SymbolResolution::Missing
            })
            .unwrap();
        assert_eq!(report.bound.len(), 1);
        assert_eq!(report.unresolved, vec!["_hle_test".to_string()]);
    }

    /// Manual check against a real iOS ARM64 executable:
    /// Set POMEHLE_ARM64_SAMPLE to a thin arm64 Mach-O, then run with
    /// `cargo test --lib -- --ignored real_arm64_sample_binds`.
    #[test]
    #[ignore = "requires POMEHLE_ARM64_SAMPLE pointing at a thin arm64 Mach-O"]
    fn real_arm64_sample_binds_and_reports_first_calls() {
        let path = std::env::var("POMEHLE_ARM64_SAMPLE")
            .expect("set POMEHLE_ARM64_SAMPLE to a thin arm64 Mach-O");
        let bytes = std::fs::read(&path).unwrap();
        let mut mem = Mem64::new();
        let image = load_arm64_image(&bytes, &mut mem, 0, "sample").unwrap();
        let mut dyld = Arm64Dyld::new(&mut mem).unwrap();
        let mut objc = Objc64Runtime::new(&mut mem).unwrap();
        objc.register_hle_class("NSObject", None).unwrap();
        objc.register_hle_class("NSAutoreleasePool", Some("NSObject"))
            .unwrap();
        let report = dyld
            .bind_image(&bytes, &image, &mut mem, 0, &mut |name| {
                if let Some(address) = objc.resolve_symbol(name) {
                    SymbolResolution::Address(address)
                } else {
                    SymbolResolution::Trampoline
                }
            })
            .unwrap();
        let class_count = match objc.load_image(&image, &mem) {
            Ok(count) => count,
            Err(e) => {
                println!("ObjC metadata unavailable: {e}");
                0
            }
        };
        println!(
            "segments={} sections={} dylibs={} bound={} direct={} rebased={} unresolved={} objc_classes={}",
            image.segments.len(),
            image.sections.len(),
            image.dylibs.len(),
            report.bound.len(),
            report.bound.iter().filter(|symbol| symbol.direct).count(),
            report.rebased,
            report.unresolved.len(),
            class_count
        );
        assert!(!report.bound.is_empty(), "no bound pointers in sample");

        // A stack above 4 GiB, 1 MiB, 16-byte aligned.
        mem.map_zeroed_range(0x7_0000_0000, 0x10_0000).unwrap();
        let mut cpu = Cpu64::new();
        cpu.set_pc(image.entry_point);
        cpu.set_sp(0x7_0010_0000 - 16);
        cpu.set_reg(0, 1); // argc
        cpu.set_reg(1, 0); // argv

        for step in 0..8 {
            let pc = cpu.pc();
            match cpu.run(&mut mem, 200_000) {
                CpuState::Svc(index) => {
                    let name = dyld.symbol_for_svc(index).unwrap_or("<unknown>");
                    println!(
                        "call {step} at pc={pc:#x}: {name} (svc #{index}) x0={:#x} x1={:#x}",
                        cpu.reg(0),
                        cpu.reg(1)
                    );
                    let result = match name {
                        "_objc_msgSend" => {
                            match objc.msg_send(&mut mem, cpu.reg(0), cpu.reg(1), &[]) {
                                Ok(value) => value,
                                Err(e) => {
                                    println!("objc_msgSend failed: {e}");
                                    println!("calls so far: {:?}", objc.calls);
                                    return;
                                }
                            }
                        }
                        _ => 0, // pretend the HLE implementation returned nil
                    };
                    cpu.set_reg(0, result);
                }
                CpuState::Normal => {
                    println!("tick budget exhausted at pc={:#x}", cpu.pc());
                    break;
                }
                other => {
                    println!("halted: {other:?} at pc={:#x}", cpu.pc());
                    break;
                }
            }
        }
        println!("objc calls ({}):", objc.calls.len());
        for call in &objc.calls {
            println!(
                "  {}{} on {:#x} ({})",
                if call.class_method { "+" } else { "-" },
                call.selector,
                call.receiver,
                call.class
            );
        }
    }

    #[test]
    fn chained_fixups_are_rejected_clearly() {
        let bytes = image_with_lazy_bind();
        let mut mem = Mem64::new();
        let mut image = load_arm64_image(&bytes, &mut mem, 0, "dyld").unwrap();
        image.has_chained_fixups = true;
        let mut dyld = Arm64Dyld::new(&mut mem).unwrap();
        let err = dyld
            .bind_image(&bytes, &image, &mut mem, 0, &mut |_| {
                SymbolResolution::Trampoline
            })
            .unwrap_err();
        assert!(err.contains("LC_DYLD_CHAINED_FIXUPS"), "{err}");
    }

    #[test]
    fn bind_offset_outside_segment_is_rejected() {
        let mut bytes = image_with_lazy_bind();
        // Change the ULEB offset from 0x300 to 0x400: an 8-byte pointer
        // would start exactly at the segment end.
        bytes[BIND_OFFSET as usize + 2] = 0x08;
        let mut mem = Mem64::new();
        let image = load_arm64_image(&bytes, &mut mem, 0, "dyld").unwrap();
        let mut dyld = Arm64Dyld::new(&mut mem).unwrap();
        let err = dyld
            .bind_image(&bytes, &image, &mut mem, 0, &mut |_| {
                SymbolResolution::Trampoline
            })
            .unwrap_err();
        assert!(err.contains("exceeds segment"), "{err}");
    }
}
