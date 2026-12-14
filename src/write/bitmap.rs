// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A partition's unallocated space bitmap, held in memory: a set bit is a free
//! block. The descriptor's CRC covers only its 8 header bytes, so changing
//! bits never reseals it.

use atlas_fs_core::error::Result;
use atlas_fs_core::io::block::{BlockSource, BlockTarget};

use crate::{TAG_SBD, bad_tag, corrupt, le32, out_of_range, verify_tag};
use atlas_fs_core::error::{CorruptKind, Location};

/// Bytes before the bits.
const HEADER: usize = 24;

/// Where a run of the descriptor lies on the medium: (offset in the
/// descriptor, volume offset, length).
type Piece = (usize, u64, usize);

/// A bitmap kept inside a file entry (the metadata bitmap file of a small
/// volume): changing it reseals the entry.
pub(super) struct Host {
    /// Volume offset of the file entry's block.
    pub disk: u64,
    /// The block as read.
    pub block: Vec<u8>,
    /// Where the bitmap starts in the block.
    pub area_at: usize,
    /// The descriptor's length (the CRC covers it).
    pub desc_len: usize,
    /// The tag location.
    pub loc: u32,
}

pub(super) struct SpaceBitmap {
    /// The partition reference number the bits are for.
    pub part: u16,
    /// The whole descriptor extent, header and padding included.
    raw: Vec<u8>,
    pieces: Vec<Piece>,
    bits: u32,
    /// The byte range of `raw` changed since the last flush.
    dirty: Option<(usize, usize)>,
    /// Sector size, for flushing whole sectors.
    ss: usize,
    host: Option<Host>,
}

impl SpaceBitmap {
    /// Reads the descriptor from `pieces` (volume offset, length) in order.
    /// `block` is its tag location (partition block) when it is known.
    pub(super) fn load(
        source: &dyn BlockSource,
        part: u16,
        block: Option<u32>,
        pieces: &[(u64, u64)],
        ss: usize,
    ) -> Result<Self> {
        let mut raw = Vec::new();
        let mut map = Vec::new();
        for &(disk, len) in pieces {
            let len = usize::try_from(len)
                .ok()
                .filter(|l| *l <= (1 << 28))
                .ok_or_else(|| out_of_range("space bitmap", len, "limit", 1 << 28))?;
            let from = raw.len();
            raw.resize(from.saturating_add(len), 0);
            let dest = raw
                .get_mut(from..)
                .ok_or_else(|| out_of_range("space bitmap", 0, "limit", 0))?;
            source.read_at(disk, dest)?;
            map.push((from, disk, len));
        }
        if verify_tag(&raw, block) != Some(TAG_SBD) {
            return Err(bad_tag(u64::from(block.unwrap_or(0)), TAG_SBD));
        }
        let bits = le32(&raw, 16).unwrap_or(0);
        let bytes = usize::try_from(le32(&raw, 20).unwrap_or(0)).unwrap_or(usize::MAX);
        let need = usize::try_from(bits.div_ceil(8)).unwrap_or(usize::MAX);
        if bytes < need || HEADER.saturating_add(bytes) > raw.len() {
            return Err(corrupt(
                Location::Block(u64::from(block.unwrap_or(0))),
                CorruptKind::OutOfRange {
                    field: "space bitmap bytes",
                    value: bytes as u64,
                    limit_name: "extent",
                    limit: raw.len() as u64,
                },
            ));
        }
        Ok(Self {
            part,
            raw,
            pieces: map,
            bits,
            dirty: None,
            ss: ss.max(512),
            host: None,
        })
    }

    /// A bitmap that lies in `host`'s block from `host.area_at`, `len` bytes.
    pub(super) fn load_embedded(part: u16, host: Host, len: usize, ss: usize) -> Result<Self> {
        let raw = host
            .block
            .get(host.area_at..host.area_at.saturating_add(len))
            .ok_or_else(|| {
                out_of_range(
                    "space bitmap",
                    len as u64,
                    "file entry",
                    host.block.len() as u64,
                )
            })?
            .to_vec();
        if verify_tag(&raw, None) != Some(TAG_SBD) {
            return Err(bad_tag(u64::from(host.loc), TAG_SBD));
        }
        if host.desc_len > ss.max(512) {
            return Err(atlas_fs_core::error::Error::unsupported(
                "a metadata bitmap kept in an entry larger than one sector",
            ));
        }
        let bits = le32(&raw, 16).unwrap_or(0);
        let bytes = usize::try_from(le32(&raw, 20).unwrap_or(0)).unwrap_or(usize::MAX);
        if bytes < usize::try_from(bits.div_ceil(8)).unwrap_or(usize::MAX)
            || HEADER.saturating_add(bytes) > raw.len()
        {
            return Err(out_of_range(
                "space bitmap bytes",
                bytes as u64,
                "file entry",
                raw.len() as u64,
            ));
        }
        Ok(Self {
            part,
            raw,
            pieces: Vec::new(),
            bits,
            dirty: None,
            ss: ss.max(512),
            host: Some(host),
        })
    }

    /// How many blocks the bitmap covers.
    pub(super) fn bits(&self) -> u32 {
        self.bits
    }

    fn byte(&self, block: u32) -> Option<(usize, u8)> {
        if block >= self.bits {
            return None;
        }
        let at = HEADER.checked_add(usize::try_from(block / 8).ok()?)?;
        Some((at, 1u8 << (block % 8)))
    }

    /// True when `block` is free. Blocks past the end are not.
    pub(super) fn is_free(&self, block: u32) -> bool {
        self.byte(block)
            .and_then(|(at, mask)| self.raw.get(at).map(|b| b & mask != 0))
            .unwrap_or(false)
    }

    /// True when the eight blocks of byte `index` are all used.
    fn is_all_used(&self, index: u32) -> bool {
        usize::try_from(index)
            .ok()
            .and_then(|i| self.raw.get(HEADER.saturating_add(i)))
            .is_some_and(|b| *b == 0)
    }

    /// Marks `block` free (`free`) or used.
    pub(super) fn set(&mut self, block: u32, free: bool) {
        let Some((at, mask)) = self.byte(block) else {
            return;
        };
        if let Some(b) = self.raw.get_mut(at) {
            let was = *b;
            if free {
                *b |= mask;
            } else {
                *b &= !mask;
            }
            if *b != was {
                self.dirty = Some(match self.dirty {
                    Some((a, z)) => (a.min(at), z.max(at.saturating_add(1))),
                    None => (at, at.saturating_add(1)),
                });
            }
        }
    }

    /// The number of free blocks.
    pub(super) fn free_count(&self) -> u32 {
        let full = usize::try_from(self.bits / 8).unwrap_or(0);
        let mut count: u32 = 0;
        if let Some(bytes) = self.raw.get(HEADER..HEADER.saturating_add(full)) {
            for b in bytes {
                count = count.saturating_add(b.count_ones());
            }
        }
        for block in (self.bits.saturating_sub(self.bits % 8))..self.bits {
            if self.is_free(block) {
                count = count.saturating_add(1);
            }
        }
        count
    }

    /// The first run of `want` free blocks at or after `from`, or the
    /// longest shorter run's start when none is that long and `partial` is
    /// set. `(start, len)`.
    pub(super) fn find(&self, from: u32, want: u32, partial: bool) -> Option<(u32, u32)> {
        let mut best: Option<(u32, u32)> = None;
        let mut start = from;
        while start < self.bits {
            if !self.is_free(start) {
                start = start.saturating_add(1);
                continue;
            }
            let mut len = 0u32;
            while start.saturating_add(len) < self.bits
                && self.is_free(start.saturating_add(len))
                && len < want
            {
                len = len.saturating_add(1);
            }
            if len >= want {
                return Some((start, len));
            }
            if best.is_none_or(|(_, l)| len > l) {
                best = Some((start, len));
            }
            start = start.saturating_add(len.max(1));
        }
        if partial { best } else { None }
    }

    /// The last free block: entries are taken from the far end so a folder's
    /// extents keep growing next to each other.
    pub(super) fn last_free(&self) -> Option<u32> {
        // A byte at a time while it is all used, then bit by bit.
        let mut block = self.bits;
        while block > 0 {
            let top = block.saturating_sub(1);
            if top % 8 == 7 && self.is_all_used(top / 8) {
                block = block.saturating_sub(8);
                continue;
            }
            if self.is_free(top) {
                return Some(top);
            }
            block = top;
        }
        None
    }

    /// Writes what changed, one sector per write in ascending order.
    pub(super) fn flush(&mut self, target: &dyn BlockTarget) -> Result<()> {
        let Some((from, to)) = self.dirty else {
            return Ok(());
        };
        if let Some(host) = &mut self.host {
            let end = host.area_at.saturating_add(self.raw.len());
            if let Some(dest) = host.block.get_mut(host.area_at..end) {
                dest.copy_from_slice(&self.raw);
            }
            if let Some(desc) = host.block.get_mut(..host.desc_len) {
                super::tag::seal(desc, host.loc);
            }
            let end = host
                .desc_len
                .div_ceil(self.ss)
                .saturating_mul(self.ss)
                .min(host.block.len());
            if let Some(chunk) = host.block.get(..end) {
                target.write_at(host.disk, chunk)?;
            }
            self.dirty = None;
            return Ok(());
        }
        let from = from.saturating_sub(from.checked_rem(self.ss).unwrap_or(0));
        let to = to
            .div_ceil(self.ss)
            .saturating_mul(self.ss)
            .min(self.raw.len());
        let mut at = from;
        while at < to {
            let end = at.saturating_add(self.ss).min(to);
            for &(base, disk, len) in &self.pieces {
                let piece_end = base.saturating_add(len);
                if at >= base && end <= piece_end {
                    if let Some(chunk) = self.raw.get(at..end) {
                        target
                            .write_at(disk.saturating_add(at.saturating_sub(base) as u64), chunk)?;
                    }
                    break;
                }
            }
            at = end;
        }
        self.dirty = None;
        Ok(())
    }
}
