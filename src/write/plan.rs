// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The append plan: the exact sectors to write, in order, from a disc's next
//! writable address.
//!
//! A write-once disc cannot be changed in place, so a change list becomes one
//! value that an image and a drive both consume. A drive layer streams it
//! (`AppendPlan::stream`), an image gets the same chunks at the same offsets
//! (`AppendPlan::write_to`). File data is a range of a source and is read
//! once, straight into the chunks: it is never staged.
//!
//! The plan is contiguous and ascending from `first_sector`. Its last sectors
//! (from `commit_sector`) are the commit, the new VAT and its entry: everything
//! before them is flushed first, so a cut before the commit leaves the disc
//! as it was, and the reader opens the last whole VAT.

use std::sync::Arc;

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::io::block::{BlockSource, BlockTarget};

/// Most sectors one chunk holds when the caller asks for more.
const MAX_CHUNK_SECTORS: u32 = 1 << 16;

/// One run of the plan.
#[derive(Clone)]
pub enum PlanItem {
    /// Bytes to write: descriptors, folder data, padding. A whole number of
    /// sectors.
    Bytes {
        /// The first sector of the run.
        sector: u64,
        /// The bytes to write.
        data: Vec<u8>,
    },
    /// A range of a source (file data), read once. The last sector is padded
    /// with zeros.
    Source {
        /// The first sector of the run.
        sector: u64,
        /// Where the bytes come from.
        source: Arc<dyn BlockSource>,
        /// The first byte to take from the source.
        offset: u64,
        /// How many bytes to take.
        len: u64,
    },
}

/// One piece of a plan, as streamed.
pub struct Chunk<'a> {
    /// The first sector of the piece.
    pub sector: u64,
    /// A whole number of sectors.
    pub data: &'a [u8],
    /// The piece belongs to the commit: everything before it is to be on the
    /// disc (a flush, SYNCHRONIZE CACHE) before it is written.
    pub commit: bool,
}

/// What to write to a disc to make a change list real.
#[derive(Clone)]
pub struct AppendPlan {
    /// Bytes in one sector of the disc.
    pub sector_size: u32,
    /// The disc's next writable address the plan was built for.
    pub first_sector: u64,
    /// One past the last sector written. The VAT's entry is the sector before
    /// it: `mount_recorded(source, end_sector - 1)` opens the disc afterwards.
    pub end_sector: u64,
    /// The first sector of the commit.
    pub commit_sector: u64,
    /// Ascending, contiguous, whole sectors.
    pub items: Vec<PlanItem>,
}

impl PlanItem {
    fn sector(&self) -> u64 {
        match self {
            PlanItem::Bytes { sector, .. } | PlanItem::Source { sector, .. } => *sector,
        }
    }

    fn bytes_len(&self) -> u64 {
        match self {
            PlanItem::Bytes { data, .. } => u64::try_from(data.len()).unwrap_or(u64::MAX),
            PlanItem::Source { len, .. } => *len,
        }
    }

    /// Sectors the item covers.
    fn sectors(&self, sector_size: u64) -> u64 {
        self.bytes_len().div_ceil(sector_size.max(1))
    }
}

impl AppendPlan {
    /// This plan, then `next`, which starts where this one ends (a new
    /// volume and the files put on it): one plan from this one's first sector
    /// to the end of `next`, committed where `next` commits. This plan's own
    /// VAT is then an ordinary part of the stream: a cut inside `next` opens
    /// the disc as the new volume, empty.
    pub fn then(mut self, next: AppendPlan) -> Result<AppendPlan> {
        if self.sector_size != next.sector_size || next.first_sector != self.end_sector {
            return Err(Error::unsupported(
                "an append plan that does not start where the one before it ends",
            ));
        }
        self.items.extend(next.items);
        self.end_sector = next.end_sector;
        self.commit_sector = next.commit_sector;
        self.validate()?;
        Ok(self)
    }

    /// Sectors the plan writes.
    pub fn sectors(&self) -> u64 {
        self.end_sector.saturating_sub(self.first_sector)
    }

    /// Whether the items are what the header says: contiguous from
    /// `first_sector` to `end_sector`, the commit inside them.
    pub fn validate(&self) -> Result<()> {
        let ss = u64::from(self.sector_size);
        let wrong = |why: &str| Error::unsupported(format!("an append plan that {why}"));
        if ss == 0 {
            return Err(wrong("has no sector size"));
        }
        let mut next = self.first_sector;
        for item in &self.items {
            if item.sector() != next {
                return Err(wrong("has a gap or an overlap"));
            }
            if let PlanItem::Bytes { data, .. } = item
                && u64::try_from(data.len()).unwrap_or(1).checked_rem(ss) != Some(0)
            {
                return Err(wrong("holds bytes that are not whole sectors"));
            }
            next = next.saturating_add(item.sectors(ss));
        }
        if next != self.end_sector || self.commit_sector < self.first_sector {
            return Err(wrong("ends elsewhere than it says"));
        }
        if self.commit_sector >= self.end_sector && self.end_sector > self.first_sector {
            return Err(wrong("has no commit"));
        }
        Ok(())
    }

    /// The plan as chunks of at most `max_sectors` sectors, in order. Each
    /// source range is read once. A chunk never crosses `commit_sector`.
    pub fn stream(
        &self,
        max_sectors: u32,
        sink: &mut dyn FnMut(Chunk<'_>) -> Result<()>,
    ) -> Result<()> {
        self.validate()?;
        let ss = u64::from(self.sector_size);
        let max = u64::from(max_sectors.clamp(1, MAX_CHUNK_SECTORS));
        let mut buf: Vec<u8> = Vec::new();
        for item in &self.items {
            let total = item.sectors(ss);
            let mut done = 0u64;
            while done < total {
                let sector = item.sector().saturating_add(done);
                let mut n = total.saturating_sub(done).min(max);
                if sector < self.commit_sector {
                    n = n.min(self.commit_sector.saturating_sub(sector));
                }
                let bytes = usize::try_from(n.saturating_mul(ss))
                    .map_err(|_| Error::unsupported("an append plan chunk too large"))?;
                let from = done.saturating_mul(ss);
                let commit = sector >= self.commit_sector;
                match item {
                    PlanItem::Bytes { data, .. } => {
                        let from = usize::try_from(from).unwrap_or(usize::MAX);
                        let piece =
                            data.get(from..from.saturating_add(bytes)).ok_or_else(|| {
                                Error::unsupported("an append plan item shorter than it says")
                            })?;
                        sink(Chunk {
                            sector,
                            data: piece,
                            commit,
                        })?;
                    }
                    PlanItem::Source {
                        source,
                        offset,
                        len,
                        ..
                    } => {
                        buf.clear();
                        buf.resize(bytes, 0);
                        let real = (*len).saturating_sub(from).min(bytes as u64);
                        let real = usize::try_from(real).unwrap_or(0);
                        if let Some(head) = buf.get_mut(..real) {
                            source.read_at(offset.saturating_add(from), head)?;
                        }
                        sink(Chunk {
                            sector,
                            data: &buf,
                            commit,
                        })?;
                    }
                }
                done = done.saturating_add(n);
            }
        }
        Ok(())
    }

    /// As [`AppendPlan::write_to`], then cuts or grows the image to end at
    /// the plan's last sector (grown first when the plan reaches past its
    /// end, as the second plan on an image that ends at its VAT does): a write-once image ends at its VAT (the
    /// kernel and `udfinfo` look for the VAT in the last sector). Fails on a
    /// target that cannot change its length.
    pub fn write_image(&self, target: &dyn BlockTarget) -> Result<()> {
        let end = self.end_sector.saturating_mul(u64::from(self.sector_size));
        if target.len() < end {
            target.set_len(end)?;
        }
        self.write_to(target)?;
        target.set_len(end)?;
        target.flush()
    }

    /// Writes the plan to an image at the offsets a drive would get, a flush
    /// before the commit.
    pub fn write_to(&self, target: &dyn BlockTarget) -> Result<()> {
        let ss = u64::from(self.sector_size);
        let mut flushed = false;
        self.stream(256, &mut |chunk| {
            if chunk.commit && !flushed {
                target.flush()?;
                flushed = true;
            }
            target.write_at(chunk.sector.saturating_mul(ss), chunk.data)
        })?;
        target.flush()
    }
}
