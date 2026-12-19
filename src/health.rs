// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What the volume's own state says about writing it: the decisions
//! [`FileSystem::health`](atlas_fs_core::fs::FileSystem::health) and the write mount share (the
//! write-protect flags, each partition's access type, the integrity descriptor), and the 128-bit
//! mix the volume identity is made with.
//!
//! Only a *state* is a verdict. What the writer does not build (a virtual partition, a newer
//! revision, a chain of integrity descriptors, a space table instead of a bitmap) is
//! `Unsupported` at the mount, and a volume the whole-tree check finds damaged is refused at
//! `UdfWrite::write_check` and at the first write: neither is known from what mounting reads.

use atlas_fs_core::fs::{HealthFlag, VolumeHealth, WriteVerdict};

use crate::write::{Lvid, LvidState};
use crate::{RawMap, le16, le32};

/// The newest UDF revision written.
pub(crate) const MAX_REVISION: u16 = 0x0260;

/// What the person is told for a damaged integrity descriptor.
pub(crate) const DAMAGED_DESCRIPTOR: &str =
    "the UDF integrity descriptor is damaged: run the disk check of the system that wrote it first";
/// What the person is told for a volume another system left open.
pub(crate) const FOREIGN_OPEN: &str =
    "the volume was not closed properly by the system that wrote it: run its disk check first";

/// One reason the write mount refuses the volume as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// What the volume's health calls it.
    pub flag: HealthFlag,
    /// The words the person is given.
    pub reason: &'static str,
}

/// Whether the integrity descriptor says the volume was left open by something that is not this
/// writer (which would not know what to repair).
pub(crate) fn left_open_by_another(open: bool, ours: bool) -> bool {
    open && !ours
}

/// What this writer does not build, from what mounting reads, in the order the mount checks it:
/// a revision above 2.60, ICB strategy 4096, a partition without a descriptor or with an
/// unallocated-space table, a freed-space structure, an integrity table or no space bitmap, a
/// metadata partition without a bitmap. Not a state of the volume: the mount says `Unsupported`.
/// (A sparable partition whose packets are not whole sectors of the target is known only with the
/// target, and a write-once partition is `virtual_volume` in [`health`].)
pub(crate) fn unsupported(
    lvd: &[u8],
    pds: &[Vec<u8>],
    maps: &[RawMap],
    root_strategy: u16,
) -> Option<String> {
    let revision = le16(lvd, 240).unwrap_or(0);
    if revision > MAX_REVISION {
        return Some(format!(
            "UDF revision {:x}.{:02x} is newer than the 2.60 this writes",
            revision >> 8,
            revision & 0xFF
        ));
    }
    if root_strategy != 4 {
        return Some("UDF with ICB strategy 4096".into());
    }
    for map in maps {
        let (RawMap::Physical(number) | RawMap::Sparable { part: number, .. }) = map else {
            continue;
        };
        let Some(pd) = pds.iter().find(|pd| le16(pd, 22) == Some(*number)) else {
            return Some("a partition without a descriptor".into());
        };
        let len = |at: usize| le32(pd, at).unwrap_or(0) & 0x3FFF_FFFF;
        if len(56) != 0 {
            return Some("a partition with an unallocated space table".into());
        }
        if len(72) != 0 || len(80) != 0 || len(88) != 0 {
            return Some("a partition with a freed-space structure or an integrity table".into());
        }
        if len(64) == 0 {
            return Some("a partition without a space bitmap".into());
        }
    }
    if crate::write::metadata_maps(lvd)
        .iter()
        .any(|(_, bitmap_block, _)| *bitmap_block == u32::MAX)
    {
        return Some("a metadata partition without a space bitmap".into());
    }
    None
}

/// The first of the descriptors' own refusals, in the order the mount checks them: the logical
/// volume descriptor's write-protect flags, then the access type of each partition a map uses
/// (only rewritable and overwritable media are written).
pub(crate) fn descriptor_refusal(lvd: &[u8], pds: &[Vec<u8>], maps: &[RawMap]) -> Option<Refusal> {
    if lvd.get(242).copied().unwrap_or(0) & 3 != 0 {
        return Some(Refusal {
            flag: HealthFlag::ReadOnlyFeature,
            reason: "the volume is marked write-protected",
        });
    }
    for map in maps {
        let (RawMap::Physical(number) | RawMap::Sparable { part: number, .. }) = map else {
            continue;
        };
        let Some(pd) = pds.iter().find(|pd| le16(pd, 22) == Some(*number)) else {
            continue;
        };
        let reason = match le32(pd, 184).unwrap_or(0) {
            3 | 4 => continue,
            1 => "the partition is read-only media",
            2 => "the partition is write-once media",
            _ => "the partition's access type is not rewritable",
        };
        return Some(Refusal {
            flag: HealthFlag::ReadOnlyFeature,
            reason,
        });
    }
    None
}

/// The health of a volume: `descriptor` from [`descriptor_refusal`], `lvid` from what the
/// integrity descriptor said, `unbuilt` when something this writer does not build is in the
/// volume (a virtual partition, or what [`unsupported`] names).
pub(crate) fn health(descriptor: Option<Refusal>, lvid: &LvidState, unbuilt: bool) -> VolumeHealth {
    // What this writer does not build (a write-once partition, a newer revision, ...) is not a
    // state: the verdict is that nothing is known, and the mount says `Unsupported`.
    if unbuilt {
        return VolumeHealth::unknown();
    }
    if let Some(refusal) = descriptor {
        return VolumeHealth::refused(refusal.flag);
    }
    match lvid {
        // The writer refuses these as unsupported: not a state.
        LvidState::Missing | LvidState::Unsupported(_) => VolumeHealth::unknown(),
        LvidState::Damaged => VolumeHealth::refused(HealthFlag::ErrorsRecorded),
        LvidState::Found(found) => of_lvid(found),
    }
}

/// What the integrity descriptor says about writing: a volume left open by another system is
/// refused as unfinished; one left open by this writer is repaired by its first write.
pub(crate) fn of_lvid(found: &Lvid) -> VolumeHealth {
    let (open, ours) = (found.is_open(), found.ours());
    if left_open_by_another(open, ours) {
        VolumeHealth::refused(HealthFlag::Unfinished)
    } else if open {
        VolumeHealth::new(
            vec![HealthFlag::Unfinished],
            WriteVerdict::AllowedAfterReplay,
        )
    } else {
        VolumeHealth::clean()
    }
}

/// A 128-bit mix of the bytes it is given: stable across versions of Rust and of this crate, so a
/// saved search index can be compared with it later. Not a cryptographic hash.
pub(crate) struct Mix {
    a: u64,
    b: u64,
}

impl Mix {
    pub(crate) fn new() -> Self {
        Self {
            a: 0xCBF2_9CE4_8422_2325,
            b: 0x9E37_79B9_7F4A_7C15,
        }
    }

    fn word(&mut self, w: u64) {
        self.a = (self.a ^ w)
            .wrapping_mul(0x0000_0100_0000_01B3)
            .rotate_left(29);
        self.b = (self.b.rotate_left(31) ^ w).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ self.a;
    }

    /// Adds `bytes`; how they are cut into calls matters.
    pub(crate) fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for w in words {
            self.word(u64::from_le_bytes(*w));
        }
        let mut last = [0u8; 8];
        for (slot, byte) in last.iter_mut().zip(rest) {
            *slot = *byte;
        }
        self.word(u64::from_le_bytes(last));
        self.word(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    }

    pub(crate) fn finish(self) -> [u8; 16] {
        fn fin(mut x: u64) -> u64 {
            x ^= x >> 30;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x ^= x >> 27;
            x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^ (x >> 31)
        }
        let mut out = [0u8; 16];
        let (low, high) = out.split_at_mut(8);
        low.copy_from_slice(&fin(self.a ^ self.b.rotate_left(17)).to_le_bytes());
        high.copy_from_slice(&fin(self.b ^ self.a.rotate_left(43)).to_le_bytes());
        out
    }
}
