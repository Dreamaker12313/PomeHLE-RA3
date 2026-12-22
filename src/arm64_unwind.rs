//! Minimal C++ exception unwinding for the experimental ARM64 path.
//!
//! The guest runtime is a single CPU with host-side HLE functions, so C++
//! exceptions thrown by guest code (`__cxa_throw`) cannot rely on the host's
//! libunwind: the frames live on guest stacks and their unwind metadata is in
//! the guest image.  This module reads the image's `__unwind_info` compact
//! unwind tables and `__gcc_except_tab` LSDAs from guest memory and transfers
//! control to the matching landing pad.
//!
//! Scope: ARM64 compact-unwind FRAME entries (the common case produced by
//! clang for UIKit-era code), ULEB128 call-site tables, typed and catch-all
//! action chains, and cleanup landing pads (`action == 0`).  Frameless leaf
//! functions without a call site cannot throw through this path; DWARF-mode
//! entries (which iOS 11-era binaries used rarely) are reported as an error
//! rather than guessed.

use crate::arm64_session::GuestImageRecord;
use crate::mem64::Mem64;

const DW_EH_PE_OMIT: u8 = 0xff;
const DW_EH_PE_INDIRECT: u8 = 0x80;

#[derive(Debug, Clone, Copy)]
pub struct CppExceptionRecord {
    pub unwind_ptr: u64,
    pub object: u64,
    pub typeinfo: u64,
    #[allow(dead_code)]
    pub destructor: u64,
}

/// Guest CPU context for unwinding: x0..x30 plus sp. `regs[29]` is fp and
/// `regs[30]` is lr. `pc` is intentionally not part of this struct; callers
/// pass the return address (the `lr` left by the call into the throw helper).
#[derive(Debug, Clone)]
pub struct UnwindContext {
    pub regs: [u64; 31],
    pub sp: u64,
}

#[derive(Debug, Clone, Copy)]
struct UnwindHeader {
    common_off: usize,
    common_count: usize,
    index_off: usize,
    index_count: usize,
    lsda_off: usize,
    lsda_count: usize,
}

#[derive(Debug, Clone, Copy)]
struct IndexEntry {
    function_offset: u32,
    second_level_offset: usize,
    lsda_array_offset: usize,
    lsda_array_end: usize,
}

fn read_u8(mem: &Mem64, addr: u64) -> Option<u8> {
    mem.read_bytes(addr, 1).map(|b| b[0])
}

fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(off..off + 2)?.try_into().ok()?,
    ))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(off..off + 4)?.try_into().ok()?,
    ))
}

fn read_u32_mem(mem: &Mem64, addr: u64) -> Option<u32> {
    mem.read_bytes(addr, 4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
}

fn read_i32_mem(mem: &Mem64, addr: u64) -> Option<i32> {
    mem.read_bytes(addr, 4)
        .map(|b| i32::from_le_bytes(b.try_into().unwrap()))
}

fn read_u64_mem(mem: &Mem64, addr: u64) -> Option<u64> {
    mem.read_bytes(addr, 8)
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
}

fn read_uleb_mem(mem: &Mem64, addr: &mut u64) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = read_u8(mem, *addr)?;
        *addr = addr.checked_add(1)?;
        if shift >= 64 {
            return None;
        }
        result |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(result);
        }
        shift += 7;
    }
}

fn read_sleb_mem(mem: &Mem64, addr: &mut u64) -> Option<i64> {
    let mut result = 0i64;
    let mut shift = 0u32;
    loop {
        let byte = read_u8(mem, *addr)?;
        *addr = addr.checked_add(1)?;
        if shift >= 64 {
            return None;
        }
        result |= i64::from(byte & 0x7f) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            if shift < 64 && (byte & 0x40) != 0 {
                result |= -1i64 << shift;
            }
            return Some(result);
        }
    }
}

fn parse_header(bytes: &[u8]) -> Result<UnwindHeader, String> {
    if bytes.len() < 28 {
        return Err("__unwind_info section is too small".into());
    }
    let version = read_u32_le(bytes, 0).unwrap_or(0);
    if version != 1 {
        return Err(format!("unsupported __unwind_info version {version}"));
    }
    let common_off = read_u32_le(bytes, 4).unwrap_or(0) as usize;
    let common_count = read_u32_le(bytes, 8).unwrap_or(0) as usize;
    let index_off = read_u32_le(bytes, 20).unwrap_or(0) as usize;
    let index_count = read_u32_le(bytes, 24).unwrap_or(0) as usize;
    // The LSDA array offset table lives in the index entries themselves;
    // store the section-relative end of the last one below by parsing the
    // index array on demand.  These two fields are placeholders for a simple
    // bounds check.
    if common_off + common_count * 4 > bytes.len() || index_off + index_count * 12 > bytes.len() {
        return Err("__unwind_info header extends past section".into());
    }
    Ok(UnwindHeader {
        common_off,
        common_count,
        index_off,
        index_count,
        lsda_off: 0,
        lsda_count: 0,
    })
}

fn parse_index_entries(bytes: &[u8], header: &UnwindHeader) -> Vec<IndexEntry> {
    let mut entries = Vec::with_capacity(header.index_count);
    for i in 0..header.index_count {
        let base = header.index_off + i * 12;
        let Some(function_offset) = read_u32_le(bytes, base) else {
            break;
        };
        let second_level_offset = read_u32_le(bytes, base + 4).unwrap_or(0) as usize;
        let lsda_array_offset = read_u32_le(bytes, base + 8).unwrap_or(0) as usize;
        let lsda_array_end = if i + 1 < header.index_count {
            read_u32_le(bytes, base + 12 + 8).unwrap_or(bytes.len() as u32) as usize
        } else {
            bytes.len()
        };
        entries.push(IndexEntry {
            function_offset,
            second_level_offset,
            lsda_array_offset,
            lsda_array_end: lsda_array_end.min(bytes.len()),
        });
    }
    entries
}

/// Find the compact-unwind entry covering `rel` (address relative to the
/// image base, i.e. `__TEXT` vmaddr). Returns `(function_start_rel, encoding)`
/// and the LSDA offset (image-relative) if the function has one.
fn lookup_function(
    bytes: &[u8],
    header: &UnwindHeader,
    entries: &[IndexEntry],
    rel: u64,
) -> Option<(u64, u32, Option<u64>)> {
    let rel32 = u32::try_from(rel).ok()?;
    let index_pos = entries
        .iter()
        .position(|entry| entry.function_offset <= rel32)
        .map(|_| {
            entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.function_offset <= rel32)
                .map(|(i, _)| i)
                .last()
                .unwrap_or(0)
        })?;
    let index_entry = entries[index_pos];
    let page_off = index_entry.second_level_offset;
    if page_off == 0 || page_off >= bytes.len() {
        return None;
    }
    let kind = read_u32_le(bytes, page_off)?;
    let (entry_page_offset, entry_count) = (
        read_u16_le(bytes, page_off + 4)? as usize,
        read_u16_le(bytes, page_off + 6)? as usize,
    );
    let table_off = page_off.checked_add(entry_page_offset)?;
    let mut best: Option<(u64, u32)> = None;
    match kind {
        2 => {
            // Regular second-level page: {u32 function_offset; u32 encoding}
            for i in 0..entry_count {
                let off = table_off + i * 8;
                let function_offset = read_u32_le(bytes, off)?;
                let encoding = read_u32_le(bytes, off + 4)?;
                let function_rel =
                    u64::from(index_entry.function_offset).wrapping_add(u64::from(function_offset));
                if function_rel <= rel {
                    best = Some((function_rel, encoding));
                } else {
                    break;
                }
            }
        }
        3 => {
            // Compressed second-level page: u32 entries packing
            // {function_offset:24, encoding_index:8}.
            for i in 0..entry_count {
                let off = table_off + i * 4;
                let packed = read_u32_le(bytes, off)?;
                let function_offset = packed & 0x00ff_ffff;
                let encoding_index = ((packed >> 24) & 0xff) as usize;
                let encoding = if encoding_index < header.common_count {
                    read_u32_le(bytes, header.common_off + encoding_index * 4).unwrap_or(0)
                } else {
                    0
                };
                let function_rel =
                    u64::from(index_entry.function_offset).wrapping_add(u64::from(function_offset));
                if function_rel <= rel {
                    best = Some((function_rel, encoding));
                } else {
                    break;
                }
            }
        }
        _ => return None,
    }
    let (function_rel, encoding) = best?;
    let mut lsda = None;
    if index_entry.lsda_array_offset != 0
        && index_entry.lsda_array_offset < index_entry.lsda_array_end
        && index_entry.lsda_array_end <= bytes.len()
    {
        let mut pos = index_entry.lsda_array_offset;
        while pos + 8 <= index_entry.lsda_array_end {
            let Some(function_offset) = read_u32_le(bytes, pos) else {
                break;
            };
            let Some(lsda_offset) = read_u32_le(bytes, pos + 4) else {
                break;
            };
            if u64::from(function_offset) == function_rel {
                lsda = Some(u64::from(lsda_offset));
                break;
            }
            pos += 8;
        }
    }
    Some((function_rel, encoding, lsda))
}

#[derive(Debug, Clone, Copy)]
enum HandlerKind {
    Cleanup,
    Catch(u64),
}

#[derive(Debug, Clone, Copy)]
struct LandingPad {
    pc: u64,
    selector: u64,
    cleanup: bool,
}

fn read_encoded_type_info(
    mem: &Mem64,
    ttype_encoding: u8,
    ttbase: u64,
    type_index: i64,
) -> Option<u64> {
    if type_index <= 0 || ttype_encoding == DW_EH_PE_OMIT {
        return None;
    }
    let entry_addr = ttbase.checked_sub(4u64.checked_mul(type_index as u64)?)?;
    let stored = read_i32_mem(mem, entry_addr)?;
    let target = entry_addr.wrapping_add(stored as i64 as u64);
    let format = ttype_encoding & 0x0f;
    if format != 0x0b {
        // Only pcrel sdata4 type entries occur in the tested clang output.
        return None;
    }
    let indirect = ttype_encoding & DW_EH_PE_INDIRECT != 0;
    if indirect {
        read_u64_mem(mem, target)
    } else {
        Some(target)
    }
}

/// Walk the LSDA call-site and action tables for one frame. Returns the
/// landing pad to enter, or None when this frame has no applicable handler.
fn find_landing_pad(
    mem: &Mem64,
    image_base: u64,
    function_rel: u64,
    lsda_offset: u64,
    call_pc: u64,
    exception: &CppExceptionRecord,
) -> Result<Option<LandingPad>, String> {
    let function_start = image_base + function_rel;
    let lsda_addr = image_base + lsda_offset;
    let mut pos = lsda_addr;

    let lp_encoding = read_u8(mem, pos).ok_or("cannot read LSDA LPStart encoding")?;
    pos += 1;
    let mut lp_start = function_start;
    if lp_encoding != DW_EH_PE_OMIT {
        // LPStart is omitted in clang's iOS output.  If present, decode the
        // common ULEB/absolute forms; anything else is an error rather than
        // silently guessing a landing-pad base.
        match lp_encoding & 0x0f {
            0x01 => {
                let v = read_uleb_mem(mem, &mut pos).ok_or("bad LSDA LPStart")?;
                lp_start = function_start.wrapping_add(v);
            }
            0x02 => {
                let raw = read_u32_mem(mem, pos).ok_or("bad LSDA LPStart")?;
                pos += 4;
                lp_start = u64::from(raw);
            }
            _ => {
                return Err(format!(
                    "unsupported LPStart encoding {lp_encoding:#x} in LSDA {lsda_addr:#x}"
                ));
            }
        }
    }

    let ttype_encoding = read_u8(mem, pos).ok_or("cannot read LSDA TType encoding")?;
    pos += 1;
    let ttype_offset = if ttype_encoding != DW_EH_PE_OMIT {
        read_uleb_mem(mem, &mut pos).ok_or("cannot read LSDA TType offset")?
    } else {
        0
    };
    let callsite_encoding_addr = pos;
    let callsite_encoding = read_u8(mem, pos).ok_or("cannot read LSDA call-site encoding")?;
    pos += 1;
    let callsite_len = read_uleb_mem(mem, &mut pos).ok_or("cannot read LSDA call-site length")?;
    let callsite_start = pos;
    let callsite_end = callsite_start
        .checked_add(callsite_len)
        .ok_or("LSDA call-site table overflows")?;
    // LLVM's EH streamer defines the TType base as the byte holding the
    // call-site encoding plus the TType base offset; type index N lives at
    // TTBase - 4*N (the table grows backwards from TTBase).
    let ttbase = callsite_encoding_addr
        .checked_add(ttype_offset)
        .ok_or("LSDA TType base overflows")?;

    let call_offset = call_pc.wrapping_sub(lp_start);
    let mut cursor = callsite_start;
    while cursor < callsite_end {
        let (site_start, site_len, landing_pad, action) = if callsite_encoding == 0x01 {
            // ULEB128 offsets relative to LPStart / function start.
            let start = read_uleb_mem(mem, &mut cursor).ok_or("bad call-site record")?;
            let length = read_uleb_mem(mem, &mut cursor).ok_or("bad call-site record")?;
            let land = read_uleb_mem(mem, &mut cursor).ok_or("bad call-site record")?;
            let action = read_uleb_mem(mem, &mut cursor).ok_or("bad call-site record")?;
            (start, length, land, action)
        } else if callsite_encoding == 0x9b {
            // pcrel sdata4 start/landing pad, plain sdata4 length/action.
            let field = cursor;
            let start_field = read_i32_mem(mem, field).ok_or("bad call-site record")?;
            cursor += 4;
            let length = read_i32_mem(mem, cursor).ok_or("bad call-site record")?;
            cursor += 4;
            let land_field = read_i32_mem(mem, cursor).ok_or("bad call-site record")?;
            cursor += 4;
            let action = read_i32_mem(mem, cursor).ok_or("bad call-site record")?;
            cursor += 4;
            let start_addr = field.wrapping_add(start_field as i64 as u64);
            let land_addr = (field + 8).wrapping_add(land_field as i64 as u64);
            (
                start_addr.wrapping_sub(lp_start),
                length.max(0) as u64,
                land_addr.wrapping_sub(lp_start),
                action.max(0) as u64,
            )
        } else {
            return Err(format!(
                "unsupported LSDA call-site encoding {callsite_encoding:#x}"
            ));
        };
        let in_range = call_offset >= site_start && call_offset < site_start.wrapping_add(site_len);
        if in_range {
            if landing_pad == 0 {
                return Ok(None);
            }
            let pc = lp_start.wrapping_add(landing_pad);
            if action == 0 {
                return Ok(Some(LandingPad {
                    pc,
                    selector: 0,
                    cleanup: true,
                }));
            }
            // Action chain: action is a 1-based byte offset into the action
            // table, which starts right after the call-site table.
            let action_table = callsite_end;
            let mut action_pos = action_table
                .checked_add(action - 1)
                .ok_or("LSDA action offset overflows")?;
            for _ in 0..64 {
                let mut type_pos = action_pos;
                let type_index =
                    read_sleb_mem(mem, &mut type_pos).ok_or("bad LSDA action record")?;
                let mut next_field = type_pos;
                let next_offset =
                    read_sleb_mem(mem, &mut next_field).ok_or("bad LSDA action record")?;
                if type_index == 0 {
                    return Ok(Some(LandingPad {
                        pc,
                        selector: 0,
                        cleanup: false,
                    }));
                }
                if type_index > 0 {
                    if let Some(tinfo) =
                        read_encoded_type_info(mem, ttype_encoding, ttbase, type_index)
                    {
                        if tinfo == exception.typeinfo {
                            return Ok(Some(LandingPad {
                                pc,
                                selector: type_index as u64,
                                cleanup: false,
                            }));
                        }
                    }
                }
                if next_offset == 0 {
                    break;
                }
                action_pos = (next_field as i64)
                    .checked_add(next_offset)
                    .ok_or("LSDA action offset overflows")? as u64;
            }
            return Ok(None);
        }
        if cursor <= callsite_start {
            break;
        }
    }
    Ok(None)
}

/// Unwind one frame using its compact-unwind encoding. Updates `cx` to the
/// caller's callee-saved state and returns the caller's return address (PC).
fn unwind_one_frame(
    mem: &Mem64,
    function_rel: u64,
    encoding: u32,
    cx: &mut UnwindContext,
) -> Result<u64, String> {
    let mode = encoding & 0x0f00_0000;
    match mode {
        0x0400_0000 | 0x0500_0000 => {
            // Standard ARM64 frame: [fp] saved fp, [fp+8] saved lr, saved
            // non-volatile register pairs immediately below fp in ascending
            // register-pair order.
            let fp = cx.regs[29];
            if fp < 0x1000 {
                return Err(format!(
                    "invalid frame pointer {fp:#x} unwinding function offset {function_rel:#x}"
                ));
            }
            let saved_fp = read_u64_mem(mem, fp)
                .ok_or_else(|| format!("cannot read saved fp at {fp:#x}"))?;
            let saved_lr = read_u64_mem(mem, fp + 8)
                .ok_or_else(|| format!("cannot read saved lr at {:#x}", fp + 8))?;
            let mut cursor = fp - 8;
            for pair in 0..5u32 {
                if encoding & (1 << pair) != 0 {
                    let low = read_u64_mem(mem, cursor)
                        .ok_or_else(|| format!("cannot read saved x{} at {cursor:#x}", 19 + pair * 2))?;
                    let high = read_u64_mem(mem, cursor - 8)
                        .ok_or_else(|| format!("cannot read saved x{} at {:#x}", 20 + pair * 2, cursor - 8))?;
                    cx.regs[(19 + pair * 2) as usize] = low;
                    cx.regs[(20 + pair * 2) as usize] = high;
                    cursor -= 16;
                }
            }
            cx.regs[29] = saved_fp;
            cx.regs[30] = saved_lr;
            cx.sp = fp + 16;
            Ok(saved_lr)
        }
        0x0200_0000 => Err(format!(
            "cannot unwind frameless ARM64 frame at image offset {function_rel:#x} (encoding {encoding:#x})"
        )),
        0x0300_0000 => Err(format!(
            "function at image offset {function_rel:#x} uses DWARF unwind mode (encoding {encoding:#x}), which is not implemented"
        )),
        other => Err(format!(
            "unsupported ARM64 compact unwind mode {other:#x} at image offset {function_rel:#x}"
        )),
    }
}

/// Search guest frames starting at `start_lr` (the return address left in lr
/// by the call into the throwing helper) for a landing pad matching
/// `exception`. On success the context is updated to the landing pad's
/// callee state and the landing pad's guest PC is returned.
///
/// `skip_first_frame` is used by `_Unwind_Resume`: the current frame is the
/// cleanup landing pad that resumed unwinding, so its handler must not run
/// again; we unwind past it before searching.
pub fn unwind_to_handler(
    mem: &Mem64,
    images: &[GuestImageRecord],
    cx: &mut UnwindContext,
    start_lr: u64,
    skip_first_frame: bool,
    exception: &CppExceptionRecord,
) -> Result<Option<u64>, String> {
    let mut ret_addr = start_lr;
    let mut skip_current = skip_first_frame;
    let mut unwind_bytes: Option<(u64, Vec<u8>)> = None;
    let mut unwind_header: Option<UnwindHeader> = None;
    let mut unwind_entries: Vec<IndexEntry> = Vec::new();
    let mut unwind_record_base = 0u64;

    for depth in 0..1024 {
        if ret_addr == 0 || ret_addr < 0x1000 {
            return Ok(None);
        }
        let call_pc = ret_addr.wrapping_sub(4);
        let Some(record) = images
            .iter()
            .filter(|r| {
                r.mapped
                    && r.load_address != 0
                    && r.load_end > r.load_address
                    && call_pc >= r.load_address
                    && call_pc < r.load_end
                    && r.unwind_info_size > 0
            })
            .max_by_key(|r| r.load_address)
        else {
            return Ok(None);
        };
        if unwind_bytes.as_ref().map(|(addr, _)| *addr) != Some(record.unwind_info_addr) {
            let Some(bytes) =
                mem.read_bytes(record.unwind_info_addr, record.unwind_info_size as usize)
            else {
                return Err(format!(
                    "cannot read __unwind_info for image at {:#x}",
                    record.load_address
                ));
            };
            let header = parse_header(&bytes)?;
            let entries = parse_index_entries(&bytes, &header);
            unwind_bytes = Some((record.unwind_info_addr, bytes));
            unwind_header = Some(header);
            unwind_entries = entries;
            unwind_record_base = record.load_address;
        }
        let bytes = &unwind_bytes.as_ref().unwrap().1;
        let header = unwind_header.as_ref().unwrap();
        let rel = call_pc - unwind_record_base;
        let Some((function_rel, encoding, lsda_offset)) =
            lookup_function(bytes, header, &unwind_entries, rel)
        else {
            return Ok(None);
        };

        if !skip_current && lsda_offset.is_some() {
            if let Some(landing) = find_landing_pad(
                mem,
                unwind_record_base,
                function_rel,
                lsda_offset.unwrap_or(0),
                call_pc,
                exception,
            )? {
                if std::env::var_os("POMEHLE_ARM64_EXCEPTION_TRACE").is_some() {
                    eprintln!(
                        "[cpp-ex] depth={depth} frame={:#x} (image+{function_rel:#x}) landing={:#x} selector={} cleanup={}",
                        unwind_record_base + function_rel,
                        landing.pc,
                        landing.selector,
                        landing.cleanup
                    );
                }
                cx.regs[0] = exception.unwind_ptr;
                cx.regs[1] = landing.selector;
                cx.regs[30] = ret_addr;
                return Ok(Some(landing.pc));
            }
        }
        skip_current = false;

        if std::env::var_os("POMEHLE_ARM64_EXCEPTION_TRACE").is_some() {
            eprintln!(
                "[cpp-ex] unwind depth={depth} frame={:#x} (image+{function_rel:#x}) fp={:#x} sp={:#x} lr={:#x} enc={encoding:#x}",
                unwind_record_base + function_rel,
                cx.regs[29],
                cx.sp,
                ret_addr
            );
            if depth == 2 {
                for off in [0u64, 8, 16, 24, 32, 40, 48] {
                    let v = mem
                        .read_bytes(cx.sp + off, 8)
                        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
                        .unwrap_or(0);
                    eprintln!("[cpp-ex] frame2 sp+{off:#x} = {v:#x}");
                }
                let arr = mem
                    .read_bytes(cx.sp + 8, 8)
                    .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
                    .unwrap_or(0);
                for i in 0..8u64 {
                    let v = mem
                        .read_bytes(arr.wrapping_add(i * 8), 8)
                        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
                        .unwrap_or(0);
                    eprintln!("[cpp-ex] frame2 arr+{:#x} = {v:#x}", i * 8);
                }
            }
        }
        let next_ret = unwind_one_frame(mem, function_rel, encoding, cx)?;
        if next_ret == crate::arm64_session::RETURN_SENTINEL {
            return Ok(None);
        }
        ret_addr = next_ret;
    }
    Err("C++ exception unwinding exceeded 1024 frames".into())
}
