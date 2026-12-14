// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Whole-packet writes for sparable partitions (CD-RW, DVD-RW).
//!
//! Rewritable discs with a sparing table are written a packet at a time (a
//! fixed run of blocks: 32 on a CD-RW, 16 on a DVD-RW). [`PacketTarget`] wraps
//! the medium so that the in-place writer of X4 stays as it is: every write it
//! makes becomes a read of each packet it touches, a patch, and **one write
//! of the whole packet**. A write that touches two packets is two packet
//! writes, in address order, so the order the writer relies on (the bitmap
//! before the structure that refers to it) is the order of the packet writes.
//!
//! Packets start at multiples of their length from the first sector of the
//! medium (measured on `mkudffs` images: the partition starts on a packet
//! boundary and so do the spare packets). Reads go straight through: the
//! reader above already follows the sparing table, so the offsets the writer
//! passes down are the sectors the data really lies in, a remapped packet's
//! spare included. The writer never remaps (an image has no defects), so the
//! tables are read and kept, never changed.

use std::sync::Arc;

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::io::block::{BlockSource, BlockTarget};

/// A target that writes whole packets only.
pub(super) struct PacketTarget {
    inner: Arc<dyn BlockTarget>,
    /// Packet length in bytes.
    packet: u64,
}

impl PacketTarget {
    /// `packet` is the packet length in bytes: at least one sector and a
    /// multiple of the target's sector size, or the target is returned
    /// unwrapped by the caller.
    pub(super) fn new(inner: Arc<dyn BlockTarget>, packet: u64) -> Self {
        Self { inner, packet }
    }
}

impl BlockSource for PacketTarget {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_at(offset, buf)
    }
}

impl PacketTarget {
    /// One packet (or the part of it inside the medium) with `chunk` written
    /// at `skip` bytes into it: the rest of the packet read first.
    fn write_packet(&self, start: u64, stop: u64, skip: u64, chunk: &[u8]) -> Result<()> {
        let bad = || Error::OutOfBounds {
            offset: start,
            len: stop.saturating_sub(start),
            size: self.inner.len(),
        };
        let whole_len = usize::try_from(stop.saturating_sub(start)).map_err(|_| bad())?;
        if skip == 0 && chunk.len() == whole_len {
            return self.inner.write_at(start, chunk);
        }
        let mut whole = vec![0u8; whole_len];
        self.inner.read_at(start, &mut whole)?;
        let from = usize::try_from(skip).map_err(|_| bad())?;
        let to = from.checked_add(chunk.len()).ok_or_else(bad)?;
        whole
            .get_mut(from..to)
            .ok_or_else(bad)?
            .copy_from_slice(chunk);
        self.inner.write_at(start, &whole)
    }
}

impl BlockTarget for PacketTarget {
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        let len = self.inner.len();
        let want = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        let bad = |offset, len| Error::OutOfBounds {
            offset,
            len,
            size: self.inner.len(),
        };
        let end = offset
            .checked_add(want)
            .filter(|&e| e <= len)
            .ok_or_else(|| bad(offset, want))?;
        let packet = self.packet.max(1);
        let mut at = offset;
        let mut rest = buf;
        while at < end {
            let start = at.saturating_sub(at.checked_rem(packet).unwrap_or(0));
            // The last packet of a medium that is not a whole number of
            // packets long is as long as the medium allows.
            let stop = start.saturating_add(packet).min(len);
            let take = stop.min(end).saturating_sub(at);
            let n = usize::try_from(take).map_err(|_| bad(at, take))?;
            let (chunk, tail) = rest.split_at_checked(n).ok_or_else(|| bad(at, take))?;
            self.write_packet(start, stop, at.saturating_sub(start), chunk)?;
            rest = tail;
            at = at.saturating_add(take);
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        self.inner.flush()
    }
}
