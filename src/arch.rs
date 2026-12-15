/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
#![allow(dead_code)]
//! Guest CPU architecture selection.
//!
//! PomeHLE historically emulates only 32-bit ARM (armv6/armv7). The ARM64 path
//! is experimental and opt-in; nothing here changes the default choice for
//! existing 32-bit apps.

/// Which guest instruction set a loaded Mach-O image is for.
///
/// The two architectures have different pointer widths, structure layouts,
/// calling conventions and runtime loaders, so the value is threaded through
/// the loader instead of being inferred from `usize` at use sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GuestArch {
    /// 32-bit ARM (armv6 or armv7), the default and only supported path.
    Arm32,
    /// 64-bit AArch64 (arm64), experimental.
    Arm64,
}

impl GuestArch {
    pub const fn pointer_bits(self) -> u32 {
        match self {
            GuestArch::Arm32 => 32,
            GuestArch::Arm64 => 64,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            GuestArch::Arm32 => "arm",
            GuestArch::Arm64 => "arm64",
        }
    }

    /// `cputype` value used in Mach-O headers and FAT entries.
    pub const fn macho_cputype(self) -> i32 {
        match self {
            GuestArch::Arm32 => 12,          // CPU_TYPE_ARM
            GuestArch::Arm64 => 0x0100_000c, // CPU_TYPE_ARM64
        }
    }

    /// Whether this architecture is the experimental ARM64 path.
    pub const fn is_arm64(self) -> bool {
        matches!(self, GuestArch::Arm64)
    }
}

impl std::fmt::Display for GuestArch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_widths_are_not_host_widths() {
        assert_eq!(GuestArch::Arm32.pointer_bits(), 32);
        assert_eq!(GuestArch::Arm64.pointer_bits(), 64);
        // Host is 64-bit here, so the 32-bit guest width must be explicit.
        assert_ne!(
            GuestArch::Arm32.pointer_bits() as usize,
            std::mem::size_of::<usize>()
        );
    }
}
