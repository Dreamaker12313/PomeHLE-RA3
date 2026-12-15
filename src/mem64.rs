/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
#![allow(dead_code)]
//! Guest address space for the experimental ARM64 path.
//!
//! This is intentionally a separate type from [`crate::mem::Mem`]: the 32-bit
//! address space, its allocator and its fast-memory pointer table assume
//! `u32` guest addresses throughout. Reusing that type and widening one field
//! would let high addresses silently truncate, which is exactly what the
//! ARM64 work must rule out.
//!
//! The initial implementation is a sparse page map. It is enough to prove
//! that addresses above 4 GiB survive loading and execution; a later layer can
//! replace it with the region/allocator model once the ARM64 loader needs it.

use std::collections::BTreeMap;

pub const PAGE_BITS: u32 = 12;
pub const PAGE_SIZE: usize = 1 << PAGE_BITS;
pub const PAGE_MASK: u64 = PAGE_SIZE as u64 - 1;

/// The first 4 KiB is a null guard, mirroring the 32-bit guest's null segment.
pub const NULL_GUARD_SIZE: u64 = PAGE_SIZE as u64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mem64Error {
    /// Address is not backed by any mapped page.
    Unmapped(u64),
    /// Mapping overlaps an existing page.
    Overlap(u64),
    /// Mapping starts inside the null guard.
    NullGuard(u64),
}

impl std::fmt::Display for Mem64Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mem64Error::Unmapped(addr) => write!(f, "unmapped guest64 address {addr:#x}"),
            Mem64Error::Overlap(addr) => write!(f, "guest64 mapping overlaps at {addr:#x}"),
            Mem64Error::NullGuard(addr) => write!(f, "guest64 mapping inside null guard {addr:#x}"),
        }
    }
}

pub struct Mem64 {
    pages: BTreeMap<u64, Box<[u8; PAGE_SIZE]>>,
}

impl Mem64 {
    pub fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
        }
    }

    /// Map `data` at `base`, allocating zero-filled pages. The base need not be
    /// page-aligned; it is rounded down and the data is placed at the exact
    /// address so misaligned segments behave like real mappings.
    pub fn map(&mut self, base: u64, data: &[u8]) -> Result<(), Mem64Error> {
        self.map_zeroed_range(base, data.len() as u64)?;
        self.write_bytes(base, data)
            .expect("pages were just mapped");
        Ok(())
    }

    /// Map a zero-filled range.
    pub fn map_zeroed_range(&mut self, base: u64, size: u64) -> Result<(), Mem64Error> {
        if size == 0 {
            return Ok(());
        }
        let end = base.checked_add(size).ok_or(Mem64Error::Overlap(base))?;
        if base < NULL_GUARD_SIZE {
            return Err(Mem64Error::NullGuard(base));
        }
        let first_page = base & !PAGE_MASK;
        let last_page = (end - 1) & !PAGE_MASK;
        let mut page = first_page;
        loop {
            if self.pages.contains_key(&page) {
                return Err(Mem64Error::Overlap(page));
            }
            page = page
                .checked_add(PAGE_SIZE as u64)
                .ok_or(Mem64Error::Overlap(page))?;
            if page > last_page {
                break;
            }
        }
        let mut page = first_page;
        loop {
            self.pages.insert(page, Box::new([0u8; PAGE_SIZE]));
            page = page
                .checked_add(PAGE_SIZE as u64)
                .ok_or(Mem64Error::Overlap(page))?;
            if page > last_page {
                break;
            }
        }
        Ok(())
    }

    pub fn is_mapped(&self, addr: u64) -> bool {
        self.pages.contains_key(&(addr & !PAGE_MASK))
    }

    pub fn read_u8(&self, addr: u64) -> Option<u8> {
        let page = self.pages.get(&(addr & !PAGE_MASK))?;
        Some(page[(addr & PAGE_MASK) as usize])
    }

    pub fn write_u8(&mut self, addr: u64, value: u8) -> Option<()> {
        let page = self.pages.get_mut(&(addr & !PAGE_MASK))?;
        page[(addr & PAGE_MASK) as usize] = value;
        Some(())
    }

    pub fn read_bytes(&self, addr: u64, len: usize) -> Option<Vec<u8>> {
        (0..len as u64).map(|i| self.read_u8(addr + i)).collect()
    }

    pub fn write_bytes(&mut self, addr: u64, data: &[u8]) -> Option<()> {
        for (i, byte) in data.iter().enumerate() {
            self.write_u8(addr + i as u64, *byte)?;
        }
        Some(())
    }

    /// Highest mapped address, for diagnostics.
    pub fn highest_mapped_address(&self) -> Option<u64> {
        self.pages.keys().next_back().map(|page| page + PAGE_MASK)
    }
}

impl Default for Mem64 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_above_four_gib_are_not_truncated() {
        let mut mem = Mem64::new();
        let base = 0x1_2345_6789u64;
        mem.map_zeroed_range(base, PAGE_SIZE as u64).unwrap();
        mem.write_u8(base + 3, 0xab).unwrap();
        assert_eq!(mem.read_u8(base + 3), Some(0xab));
        assert_eq!(mem.read_u8(base & 0xffff_ffff), None);
        // The mapping starts unaligned, so it spans two pages.
        let last_byte = base + PAGE_SIZE as u64 - 1;
        assert_eq!(
            mem.highest_mapped_address(),
            Some((last_byte & !PAGE_MASK) + PAGE_MASK)
        );
    }

    #[test]
    fn unaligned_segment_mapping_keeps_exact_bytes() {
        let mut mem = Mem64::new();
        let base = 0x1_0000_0002u64;
        mem.map(base, &[1, 2, 3, 4]).unwrap();
        assert_eq!(mem.read_bytes(base, 4), Some(vec![1, 2, 3, 4]));
        assert_eq!(mem.read_u8(base - 1), Some(0));
    }

    #[test]
    fn null_guard_and_overlap_are_rejected() {
        let mut mem = Mem64::new();
        assert_eq!(mem.map_zeroed_range(0, 1), Err(Mem64Error::NullGuard(0)));
        mem.map_zeroed_range(0x8000_0000, 1).unwrap();
        assert_eq!(
            mem.map_zeroed_range(0x8000_0001, 1),
            Err(Mem64Error::Overlap(0x8000_0000))
        );
    }
}
