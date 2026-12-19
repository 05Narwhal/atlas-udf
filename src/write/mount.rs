// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Mounting a UDF volume writable: the refusals, the integrity descriptor,
//! the space bitmaps, `check` and the replay.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use atlas_fs_core::capability::Capabilities;
use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::fs::{
    CheckReport, DirStream, Extent, FileSystem, FileSystemWrite, Metadata, NewTimes, NodeId,
    ProblemKind, Stream, VolumeHealth, VolumeIdentity, VolumeInfo, VolumeUuid, WriteSupport,
};
use atlas_fs_core::io::block::{BlockSource, BlockTarget};

use super::bitmap::{Host, SpaceBitmap};
use super::scan::{Scan, extents};
use super::tag;
use crate::health;
use crate::{
    AdForm, Facts, Loc, PartMap, RawMap, TAG_FSD, TAG_LVID, Udf, Walker, le16, le32, le64,
    mount_with, parse_maps, verify_tag,
};

/// The identifier stamped into the integrity descriptor.
const IMPL_ID: &[u8] = b"*Disk Atlas";
/// The newest UDF revision written.
const MAX_REVISION: u16 = 0x0260;
/// Most streams a system stream directory may name.
const MAX_STREAMS: u32 = 64;

/// A volume whose state forbids writing is `ReadOnly` (the rule of
/// `atlas-fs-core`): the person can put it right with the disk check of the
/// system that wrote it. What this writer does not build is `Unsupported`.
fn forbidden(reason: impl Into<String>) -> Error {
    Error::ReadOnly {
        reason: reason.into().into(),
    }
}

fn damaged_descriptor() -> Error {
    forbidden(health::DAMAGED_DESCRIPTOR)
}

/// What the integrity descriptor says about the volume ([`Lvid::peek`]).
pub(crate) enum LvidState {
    /// The logical volume descriptor names none.
    Missing,
    /// It does not hold together: a wrong tag, or counts that do not fit.
    Damaged,
    /// Read.
    Found(Lvid),
}

/// The integrity descriptor, as read.
pub(crate) struct Lvid {
    /// Volume offset.
    at: u64,
    /// Sector number: the tag location.
    loc: u32,
    /// The descriptor's bytes (80 + 8 N + implementation use).
    raw: Vec<u8>,
    /// Offset of the implementation use area.
    iu: usize,
    /// Partition count.
    n: usize,
}

impl Lvid {
    fn read(source: &dyn BlockSource, lvd: &[u8], ss: u64) -> Result<Self> {
        let len = u64::from(le32(lvd, 432).unwrap_or(0));
        let loc = le32(lvd, 436).unwrap_or(0);
        if len == 0 {
            return Err(Error::unsupported(
                "a UDF volume without an integrity descriptor",
            ));
        }
        let at = u64::from(loc).saturating_mul(ss);
        let want = len.min(4096).min(source.len().saturating_sub(at));
        let mut raw = vec![0u8; usize::try_from(want).unwrap_or(0)];
        source.read_at(at, &mut raw)?;
        if verify_tag(&raw, Some(loc)) != Some(TAG_LVID) {
            return Err(damaged_descriptor());
        }
        if le32(&raw, 32).unwrap_or(0) != 0 {
            return Err(Error::unsupported(
                "a UDF volume with a chain of integrity descriptors",
            ));
        }
        // The prevailing descriptor is the last in its extent: a second one
        // after this one means this is not it.
        if len > ss {
            let next_loc = loc.saturating_add(1);
            let mut head = vec![0u8; usize::try_from(ss.min(4096)).unwrap_or(2048)];
            let next_at = at.saturating_add(ss);
            if next_at.saturating_add(head.len() as u64) <= source.len()
                && source.read_at(next_at, &mut head).is_ok()
                && verify_tag(&head, Some(next_loc)) == Some(TAG_LVID)
            {
                return Err(Error::unsupported(
                    "a UDF volume with a chain of integrity descriptors",
                ));
            }
        }
        let lvid = Self::frame(raw, at, loc).ok_or_else(damaged_descriptor)?;
        if le32(&lvid.raw, 76).unwrap_or(0) < 46 {
            return Err(Error::unsupported(
                "the UDF integrity descriptor has no room for an implementation identifier",
            ));
        }
        let (raw, iu) = (&lvid.raw, lvid.iu);
        // The minimum revision a writer must know (implementation use +42).
        let min_write = le16(raw, iu.saturating_add(42)).unwrap_or(0);
        if min_write > MAX_REVISION {
            return Err(Error::unsupported(format!(
                "a volume that needs a UDF writer of revision {:x}.{:02x}, newer than the 2.60 this writes",
                min_write >> 8,
                min_write & 0xFF
            )));
        }
        Ok(lvid)
    }

    /// The descriptor cut to its size, or `None` when its counts do not fit in what was read: a
    /// damaged descriptor.
    fn frame(mut raw: Vec<u8>, at: u64, loc: u32) -> Option<Self> {
        let n = usize::try_from(le32(&raw, 72).unwrap_or(0)).unwrap_or(usize::MAX);
        let l_iu = usize::try_from(le32(&raw, 76).unwrap_or(0)).unwrap_or(usize::MAX);
        let iu = n
            .checked_mul(8)
            .and_then(|t| t.checked_add(80))
            .filter(|_| n <= 64)?;
        let total = iu.checked_add(l_iu).filter(|t| *t <= raw.len())?;
        raw.truncate(total);
        Some(Self {
            at,
            loc,
            raw,
            iu,
            n,
        })
    }

    /// What the integrity descriptor says, from one read and none of the refusals of
    /// [`Lvid::read`] that are about what this writer builds (a chain of descriptors, a newer
    /// revision): those are `Unsupported` at the mount, not a state of the volume.
    pub(crate) fn peek(source: &dyn BlockSource, lvd: &[u8], ss: u64) -> Result<LvidState> {
        let len = u64::from(le32(lvd, 432).unwrap_or(0));
        let loc = le32(lvd, 436).unwrap_or(0);
        if len == 0 {
            return Ok(LvidState::Missing);
        }
        let at = u64::from(loc).saturating_mul(ss);
        let want = len.min(4096).min(source.len().saturating_sub(at));
        let mut raw = vec![0u8; usize::try_from(want).unwrap_or(0)];
        source.read_at(at, &mut raw)?;
        if verify_tag(&raw, Some(loc)) != Some(TAG_LVID) {
            return Ok(LvidState::Damaged);
        }
        Ok(Self::frame(raw, at, loc).map_or(LvidState::Damaged, LvidState::Found))
    }

    /// What the volume's change marker is made of.
    pub(crate) fn mark(&self) -> crate::Mark {
        let mut time = [0u8; 12];
        for (slot, byte) in time.iter_mut().zip(self.raw.get(16..28).unwrap_or(&[])) {
            *slot = *byte;
        }
        crate::Mark {
            time,
            unique: self.unique(),
            files: self.files(),
            folders: self.folders(),
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        le32(&self.raw, 28) == Some(0)
    }

    pub(crate) fn ours(&self) -> bool {
        self.raw
            .get(self.iu.saturating_add(1)..self.iu.saturating_add(IMPL_ID.len().saturating_add(1)))
            == Some(IMPL_ID)
    }

    fn put(&mut self, at: usize, bytes: &[u8]) {
        if let Some(dest) = self.raw.get_mut(at..at.saturating_add(bytes.len())) {
            dest.copy_from_slice(bytes);
        }
    }

    #[cfg(test)]
    pub(super) fn offset_for_test(&self) -> u64 {
        self.at
    }

    #[cfg(test)]
    pub(super) fn set_min_write_for_test(&mut self, revision: u16) {
        self.put(self.iu.saturating_add(42), &revision.to_le_bytes());
    }

    pub(super) fn stamp(&mut self) {
        let mut regid = [0u8; 32];
        if let Some(id) = regid.get_mut(1..IMPL_ID.len().saturating_add(1)) {
            id.copy_from_slice(IMPL_ID);
        }
        self.put(self.iu, &regid);
    }

    fn files(&self) -> u32 {
        le32(&self.raw, self.iu.saturating_add(32)).unwrap_or(0)
    }

    fn folders(&self) -> u32 {
        le32(&self.raw, self.iu.saturating_add(36)).unwrap_or(0)
    }

    fn unique(&self) -> u64 {
        le64(&self.raw, 40).unwrap_or(0)
    }

    pub(super) fn set_type(&mut self, open: bool) {
        self.put(28, &u32::from(!open).to_le_bytes());
    }

    fn set_counts(&mut self, files: u32, folders: u32, unique: u64) {
        self.put(self.iu.saturating_add(32), &files.to_le_bytes());
        self.put(self.iu.saturating_add(36), &folders.to_le_bytes());
        self.put(40, &unique.to_le_bytes());
    }

    fn set_free(&mut self, index: usize, free: u32) {
        self.put(
            80usize.saturating_add(index.saturating_mul(4)),
            &free.to_le_bytes(),
        );
    }

    fn free(&self, index: usize) -> u32 {
        le32(&self.raw, 80usize.saturating_add(index.saturating_mul(4))).unwrap_or(0)
    }

    pub(super) fn write(&mut self, target: &dyn BlockTarget) -> Result<()> {
        let now = timestamp_now();
        self.put(16, &now);
        tag::seal(&mut self.raw, self.loc);
        target.write_at(self.at, &self.raw)?;
        target.flush()
    }
}

/// The current time as a UDF timestamp (UTC). The inputs are the clock's, not a
/// disk's.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(super) fn timestamp_now() -> [u8; 12] {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    encode_time(secs)
}

/// A date the caller gave, or now.
pub(super) fn timestamp_of(time: Option<atlas_fs_core::fs::Timestamp>) -> [u8; 12] {
    match time {
        Some(t) => encode_time(t.unix_nanos().div_euclid(1_000_000_000)),
        None => timestamp_now(),
    }
}

/// An ECMA-167 timestamp (type 1, zone 0 = UTC) for `secs` since 1970.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn encode_time(secs: i64) -> [u8; 12] {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01.
    let z = days.saturating_add(719_468);
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let mut out = [0u8; 12];
    // Type 1 (local time), zone 0 = UTC.
    out[0..2].copy_from_slice(&0x1000u16.to_le_bytes());
    out[2..4].copy_from_slice(&u16::try_from(year).unwrap_or(1970).to_le_bytes());
    out[4] = u8::try_from(month).unwrap_or(1);
    out[5] = u8::try_from(day).unwrap_or(1);
    out[6] = u8::try_from(rem / 3600).unwrap_or(0);
    out[7] = u8::try_from(rem % 3600 / 60).unwrap_or(0);
    out[8] = u8::try_from(rem % 60).unwrap_or(0);
    out
}

pub(super) struct State {
    /// One bitmap per partition that has one.
    pub(super) maps: Vec<SpaceBitmap>,
    pub(super) lvid: Lvid,
    /// Set while the volume is marked open on the medium by this session.
    pub(super) opened: bool,
    /// The tree has been scanned and vetted this session: the counts are the
    /// scan's, kept up to date by every operation.
    pub(super) scanned: bool,
    pub(super) files: u32,
    pub(super) folders: u32,
    pub(super) unique: u64,
    /// A failed write: nothing more is written.
    pub(super) poisoned: bool,
    /// The folder that holds each named entry.
    pub(super) parents: std::collections::HashMap<Loc, Loc>,
    /// The folded names of the folders a run of creates went through (a tree
    /// copy visits a few at a time), for the name check of the creates in a
    /// row (rule 11: a lookup per create read the whole folder each time).
    /// Every operation but a create clears it in `begin`; a create keeps it
    /// and adds its name only when it succeeded.
    pub(super) names: std::collections::HashMap<Loc, std::collections::HashSet<String>>,
    /// How many bytes of deleted name records a folder is known to hold (a
    /// hint: absent means not looked at yet this session; a wrong number only
    /// makes the folder compact early or late). Removes and renames add to it,
    /// the first growth of a folder fills it, a compaction sets it to 0.
    pub(super) deleted: std::collections::HashMap<Loc, u64>,
}

/// A UDF volume mounted writable.
pub struct UdfWrite {
    pub(super) fs: Udf,
    pub(super) target: Arc<dyn BlockTarget>,
    /// Blocks the volume's own structures hold, as the scan wants them.
    fixed: Vec<(u16, u32, u64)>,
    state: Mutex<State>,
}

/// What the first write found out about the volume.
struct Vetted {
    scan: Scan,
    /// Disk Atlas left it open: it is repaired before use.
    repair: bool,
}

/// What the logical volume descriptor says about the metadata partition
/// maps: (map index, bitmap file block, flags).
fn metadata_maps(lvd: &[u8]) -> Vec<(usize, u32, u8)> {
    let count = usize::try_from(le32(lvd, 268).unwrap_or(0))
        .unwrap_or(0)
        .min(64);
    let mut at = 440usize;
    let mut out = Vec::new();
    for index in 0..count {
        let len = usize::from(lvd.get(at.saturating_add(1)).copied().unwrap_or(0));
        if len == 0 {
            break;
        }
        if lvd.get(at).copied() == Some(2)
            && lvd
                .get(at.saturating_add(5)..at.saturating_add(28))
                .is_some_and(|id| id.starts_with(b"*UDF Metadata Partition"))
        {
            out.push((
                index,
                le32(lvd, at.saturating_add(48)).unwrap_or(u32::MAX),
                lvd.get(at.saturating_add(58)).copied().unwrap_or(0),
            ));
        }
        at = at.saturating_add(len);
    }
    out
}

/// Mounts `target` writable. Refuses, with the reason: write-once and
/// virtual (write-once) partitions, read-only or write-once media, strategy
/// 4096, write-protect flags, a UDF newer than 2.60, a partition without a
/// space bitmap or with a free-space table, a metadata mirror with a copy of
/// its own, and a damaged integrity descriptor. A volume left open by another
/// implementation, or one that is damaged, mounts and is refused at
/// [`UdfWrite::write_check`] and at the first write, with [`Error::ReadOnly`].
/// A volume left open by Disk Atlas is replayed and closed by the first write.
pub fn mount_writable(target: Arc<dyn BlockTarget>) -> Result<UdfWrite> {
    mount_unreplayed(target)
}

/// Mounting writes nothing. The first write of any change vets the volume
/// (scans the whole tree, refuses what it cannot account for, replays a
/// volume Disk Atlas left open) and only then opens and stamps it.
fn mount_unreplayed(target: Arc<dyn BlockTarget>) -> Result<UdfWrite> {
    mount_inner(target, false)
}

/// `packets`: the target already writes whole packets (a sparable volume's).
fn mount_inner(target: Arc<dyn BlockTarget>, packets: bool) -> Result<UdfWrite> {
    let source: Arc<dyn BlockSource> = target.clone();
    let (fs, facts) = mount_with(source.clone(), None)?;
    // The reader opens write-once and sparable volumes; the in-place writer
    // does not write them (their writers are X7's).
    for map in fs.inner.maps.iter() {
        match map {
            PartMap::Virtual { .. } => {
                return Err(Error::unsupported(
                    "UDF virtual partition (write-once disc, VAT): not written in place",
                ));
            }
            PartMap::Sparable { packet, start, .. } if !packets => {
                // Written in place a whole packet at a time (X7): the same
                // writer on a target that cannot write less.
                let bytes = packet.saturating_mul(facts.ss);
                if bytes == 0
                    || !bytes.is_multiple_of(u64::from(target.sector_size().max(1)))
                    || !start.is_multiple_of(bytes)
                {
                    return Err(Error::unsupported(
                        "UDF sparable partition whose packets are not whole sectors or do not start at a packet boundary",
                    ));
                }
                return mount_inner(
                    Arc::new(super::packet::PacketTarget::new(target, bytes)),
                    true,
                );
            }
            _ => {}
        }
    }
    let Facts { ss, lvd, pds } = facts;
    // One target sector: the unit a write is all or nothing in.
    let tss = usize::try_from(target.sector_size())
        .unwrap_or(512)
        .max(512);
    let revision = lvd.get(240..242).and_then(|b| le16(b, 0)).unwrap_or(0);
    if revision > MAX_REVISION {
        return Err(Error::unsupported(format!(
            "UDF revision {:x}.{:02x} is newer than the 2.60 this writes",
            revision >> 8,
            revision & 0xFF
        )));
    }
    let raw_maps = parse_maps(&lvd)?;
    if let Some(refusal) = health::descriptor_refusal(&lvd, &pds, &raw_maps) {
        return Err(forbidden(refusal.reason));
    }
    let inner = &fs.inner;
    if inner.entry(fs.root)?.strategy != 4 {
        return Err(Error::unsupported("UDF with ICB strategy 4096"));
    }
    let bs = inner.bs;
    let mut maps = Vec::new();
    let mut fixed: Vec<(u16, u32, u64)> = Vec::new();
    for (index, map) in raw_maps.iter().enumerate() {
        let part = u16::try_from(index).map_err(|_| Error::unsupported("partition maps"))?;
        let (RawMap::Physical(number) | RawMap::Sparable { part: number, .. }) = map else {
            continue;
        };
        let pd = pds
            .iter()
            .find(|pd| le16(pd, 22) == Some(*number))
            .ok_or_else(|| Error::unsupported("a partition without a descriptor"))?;
        let len = |at: usize| le32(pd, at).unwrap_or(0) & 0x3FFF_FFFF;
        if len(56) != 0 {
            return Err(Error::unsupported(
                "a partition with an unallocated space table",
            ));
        }
        if len(72) != 0 || len(80) != 0 || len(88) != 0 {
            return Err(Error::unsupported(
                "a partition with a freed-space structure or an integrity table",
            ));
        }
        let (blen, bpos) = (u64::from(len(64)), le32(pd, 68).unwrap_or(0));
        if blen == 0 {
            return Err(Error::unsupported("a partition without a space bitmap"));
        }
        let pieces = inner.resolve(part, bpos, blen)?;
        maps.push(SpaceBitmap::load(&*source, part, Some(bpos), &pieces, tss)?);
        fixed.push((part, bpos, blen.div_ceil(bs)));
    }
    let under_of = |index: usize| -> Option<u16> {
        match raw_maps.get(index)? {
            RawMap::Metadata { part, .. } => raw_maps
                .iter()
                .position(|m| matches!(m, RawMap::Physical(n) | RawMap::Sparable { part: n, .. } if n == part))
                .and_then(|p| u16::try_from(p).ok()),
            _ => None,
        }
    };
    for (index, bitmap_block, flags) in metadata_maps(&lvd) {
        let (Some(under), Ok(part)) = (under_of(index), u16::try_from(index)) else {
            continue;
        };
        let Some(RawMap::Metadata { main, mirror, .. }) = raw_maps.get(index) else {
            continue;
        };
        let main_entry = inner.entry(Loc {
            part: under,
            block: *main,
        })?;
        let main_ext = extents(inner, &main_entry)?;
        // Whatever the duplicate flag says: a mirror whose extents differ from
        // the main file's would need writing twice, which is not done.
        let _ = flags;
        if *mirror != u32::MAX {
            let mirror_entry = inner.entry(Loc {
                part: under,
                block: *mirror,
            })?;
            if extents(inner, &mirror_entry)? != main_ext {
                return Err(Error::unsupported(
                    "a metadata partition whose mirror holds a copy of its own",
                ));
            }
        }
        for block in [*main, *mirror, bitmap_block] {
            if block == u32::MAX {
                continue;
            }
            let entry = inner.entry(Loc { part: under, block })?;
            fixed.push((under, block, 1));
            let (list, aeds) = extents(inner, &entry)?;
            fixed.extend(list.iter().map(|&(p, b, l)| (p, b, l.div_ceil(bs))));
            fixed.extend(aeds.iter().map(|a| (a.part, a.block, 1)));
        }
        if bitmap_block == u32::MAX {
            return Err(Error::unsupported(
                "a metadata partition without a space bitmap",
            ));
        }
        let bitmap_loc = Loc {
            part: under,
            block: bitmap_block,
        };
        let bitmap_entry = inner.entry(bitmap_loc)?;
        let ss_us = tss;
        if bitmap_entry.form == AdForm::Embedded {
            let disk = inner
                .resolve(bitmap_loc.part, bitmap_loc.block, bs)?
                .first()
                .map(|p| p.0)
                .ok_or_else(|| Error::unsupported("a metadata bitmap with no block"))?;
            let mut block = vec![0u8; usize::try_from(bs).unwrap_or(0)];
            source.read_at(disk, &mut block)?;
            let header = if bitmap_entry.extended { 216usize } else { 176 };
            let area_at = header.saturating_add(usize::try_from(bitmap_entry.ea_len).unwrap_or(0));
            let desc_len = area_at.saturating_add(bitmap_entry.area.len());
            maps.push(SpaceBitmap::load_embedded(
                part,
                Host {
                    disk,
                    block,
                    area_at,
                    desc_len,
                    loc: bitmap_loc.block,
                },
                bitmap_entry.area.len(),
                ss_us,
            )?);
        } else {
            let segs = inner.segments(&bitmap_entry)?;
            let pieces: Vec<(u64, u64)> =
                segs.iter().filter_map(|s| Some((s.disk?, s.len))).collect();
            maps.push(SpaceBitmap::load(&*source, part, None, &pieces, ss_us)?);
        }
    }
    if maps.is_empty() {
        return Err(Error::unsupported("a volume without a space bitmap"));
    }
    if let Some(fsd) = Loc::long(&lvd, 248) {
        let len = u64::from(le32(&lvd, 248).unwrap_or(0) & 0x3FFF_FFFF);
        fixed.push((fsd.part, fsd.block, len.div_ceil(bs).max(1)));
        // The system stream directory the file set descriptor names (UDF
        // 2.00 and later, `mkudffs` writes one): its entry and extents.
        let desc = inner.read_at_loc(fsd, bs)?;
        if verify_tag(&desc, Some(fsd.block)) == Some(TAG_FSD)
            && le32(&desc, 464).unwrap_or(0) & 0x3FFF_FFFF != 0
            && let Some(stream) = Loc::long(&desc, 464)
            && let Ok(entry) = inner.entry(stream)
        {
            fixed.push((stream.part, stream.block, 1));
            let (list, aeds) = extents(inner, &entry)?;
            fixed.extend(list.iter().map(|&(p, b, l)| (p, b, l.div_ceil(bs))));
            fixed.extend(aeds.iter().map(|a| (a.part, a.block, 1)));
            // The streams it names (`mkudffs` writes `*UDF Non-Allocatable
            // Space` on sparable media, a file that lists the blocks the
            // medium cannot use): each entry, its extents and its
            // continuations belong to the volume. The directory's data may
            // be embedded, so it is read, not just its extents counted.
            let mut walker = Walker::new(inner.content(&entry)?);
            let mut named = 0u32;
            while let Some(fid) = walker.next_fid()? {
                named = named.saturating_add(1);
                if named > MAX_STREAMS {
                    return Err(Error::unsupported(
                        "a system stream directory with more than 64 streams",
                    ));
                }
                let stream_entry = inner.entry(fid.loc)?;
                fixed.push((fid.loc.part, fid.loc.block, 1));
                let (list, aeds) = extents(inner, &stream_entry)?;
                fixed.extend(list.iter().map(|&(p, b, l)| (p, b, l.div_ceil(bs))));
                fixed.extend(aeds.iter().map(|a| (a.part, a.block, 1)));
            }
        }
    }
    let lvid = Lvid::read(&*source, &lvd, ss)?;
    let state = State {
        maps,
        files: lvid.files(),
        folders: lvid.folders(),
        unique: lvid.unique(),
        lvid,
        opened: false,
        scanned: false,
        poisoned: false,
        parents: std::collections::HashMap::new(),
        names: std::collections::HashMap::new(),
        deleted: std::collections::HashMap::new(),
    };
    Ok(UdfWrite {
        fs,
        target,
        fixed,
        state: Mutex::new(state),
    })
}

impl UdfWrite {
    pub(super) fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn scan(&self, state: &State) -> Scan {
        let parts: Vec<(u16, u32)> = state.maps.iter().map(|m| (m.part, m.bits())).collect();
        Scan::run(&self.fs.inner, self.fs.root, &parts, &self.fixed)
    }

    /// The problems the volume has, and what the scan found.
    fn findings(&self, state: &State) -> (Vec<(ProblemKind, String)>, Scan) {
        let scan = self.scan(state);
        let mut out: Vec<(ProblemKind, String)> = scan
            .damage
            .iter()
            .map(|m| (ProblemKind::Damage, m.clone()))
            .collect();
        if state.lvid.is_open() {
            out.push((ProblemKind::Leftover, "the volume was not closed".into()));
        }
        out.extend(self.space_findings(state, &scan));
        // Other systems count a hard link or a deleted file their own way:
        // the counts are checked only on a volume Disk Atlas has written.
        let ours = state.lvid.ours();
        if ours && (state.lvid.files(), state.lvid.folders()) != (scan.files, scan.folders) {
            out.push((
                ProblemKind::Leftover,
                format!(
                    "the integrity descriptor counts {} files and {} folders, {} and {} found",
                    state.lvid.files(),
                    state.lvid.folders(),
                    scan.files,
                    scan.folders
                ),
            ));
        }
        if ours && state.lvid.unique() <= scan.max_unique {
            out.push((
                ProblemKind::Leftover,
                "the next unique ID is not past the highest in use".into(),
            ));
        }
        (out, scan)
    }

    /// The problems of space and names the walk found (not the counts, which
    /// are taken from the walk).
    fn space_findings(&self, state: &State, scan: &Scan) -> Vec<(ProblemKind, String)> {
        let mut out = Vec::new();
        for m in &state.maps {
            let (mut leaked, mut taken, mut first_leak, mut first_taken) = (0u64, 0u64, 0u32, 0u32);
            for block in 0..m.bits() {
                let used = !m.is_free(block);
                let referenced = scan.marks.is_marked(m.part, block);
                if used && !referenced {
                    leaked = leaked.saturating_add(1);
                    if leaked == 1 {
                        first_leak = block;
                    }
                } else if !used && referenced {
                    taken = taken.saturating_add(1);
                    if taken == 1 {
                        first_taken = block;
                    }
                }
            }
            if leaked > 0 && scan.unsure.is_none() {
                out.push((
                    ProblemKind::Leftover,
                    format!("{leaked} blocks marked used that nothing refers to (first: block {first_leak} of partition {})", m.part),
                ));
            }
            if taken > 0 {
                out.push((
                    ProblemKind::Damage,
                    format!("{taken} blocks in use are marked free (first: block {first_taken} of partition {})", m.part),
                ));
            }
        }
        for (loc, (stored, found)) in &scan.links {
            if u32::from(*stored) != *found {
                out.push((
                    ProblemKind::Leftover,
                    format!(
                        "the entry at block {} says {stored} names, {found} found",
                        loc.block
                    ),
                ));
            }
        }
        out
    }

    /// What a first write has to know before it touches anything: whether
    /// this volume may be written, and whether it must be repaired first.
    /// Reads only.
    fn vet(&self, state: &State) -> Result<Vetted> {
        let open = state.lvid.is_open();
        if health::left_open_by_another(open, state.lvid.ours()) {
            return Err(forbidden(health::FOREIGN_OPEN));
        }
        let scan = self.scan(state);
        if let Some(why) = &scan.unsure {
            return Err(Error::unsupported(format!(
                "the volume holds structures this writer cannot account for ({why})"
            )));
        }
        if let Some(first) = scan.damage.first() {
            return Err(forbidden(format!(
                "the volume is damaged: {first}: run the disk check of the system that wrote it first"
            )));
        }
        if !open && let Some((_, message)) = self.space_findings(state, &scan).first() {
            return Err(forbidden(format!(
                "the volume is not consistent: {message}: run the disk check of the system that wrote it first"
            )));
        }
        Ok(Vetted { scan, repair: open })
    }

    /// Whether writing this volume will first repair it (it was left open by
    /// Disk Atlas), or why it cannot be written. Writes nothing: the app asks
    /// before the person confirms.
    pub fn write_check(&self) -> Result<bool> {
        let state = self.state();
        self.vet(&state).map(|v| v.repair)
    }

    /// Repairs a volume Disk Atlas left open: frees what nothing refers to and
    /// puts link counts right. The walk `scan` found nothing it cannot explain.
    fn repair(&self, state: &mut State, scan: &mut Scan) -> Result<()> {
        for m in &mut state.maps {
            for block in 0..m.bits() {
                let used = !m.is_free(block);
                let referenced = scan.marks.is_marked(m.part, block);
                if used != referenced {
                    m.set(block, !referenced);
                }
            }
            m.flush(&*self.target)?;
        }
        self.target.flush()?;
        self.drop_second_folder_names(scan)?;
        for (loc, (stored, found)) in &scan.links {
            if u32::from(*stored) != *found {
                self.set_link_count(*loc, u16::try_from(*found).unwrap_or(u16::MAX))?;
            }
        }
        self.target.flush()
    }

    /// Before the first write of a change: vet and repair on the first call of
    /// a session, then mark the volume open, stamped with Disk Atlas's
    /// identifier, and flush. A failure poisons the session.
    pub(super) fn begin(&self, state: &mut State) -> Result<()> {
        if state.poisoned {
            return Err(Error::ReadOnly {
                reason: "an earlier write failed: open the volume again".into(),
            });
        }
        state.names.clear();
        if state.opened {
            return Ok(());
        }
        if !state.scanned {
            let mut vetted = self.vet(state)?;
            // The vet wrote nothing, so a refusal leaves the volume as it was.
            if vetted.repair {
                state.poisoned = true;
                self.repair(state, &mut vetted.scan)?;
                state.poisoned = false;
            }
            state.files = vetted.scan.files;
            state.folders = vetted.scan.folders;
            state.unique = state.unique.max(vetted.scan.max_unique.saturating_add(1));
            state.parents = vetted.scan.parents;
            state.scanned = true;
        }
        state.poisoned = true;
        state.lvid.set_type(true);
        state.lvid.stamp();
        state.lvid.write(&*self.target)?;
        state.poisoned = false;
        state.opened = true;
        Ok(())
    }

    /// After an operation: flush the bitmaps, write the counts, close.
    pub(super) fn finish(&self, state: &mut State) -> Result<()> {
        if !state.opened {
            return Ok(());
        }
        state.poisoned = true;
        self.write_closed(state)?;
        state.poisoned = false;
        Ok(())
    }

    /// Rewrites the link count of the entry at `loc`: one descriptor,
    /// resealed, in the sectors its CRC covers.
    pub(super) fn set_link_count(&self, loc: Loc, links: u16) -> Result<()> {
        let inner = &self.fs.inner;
        let pieces = inner.resolve(loc.part, loc.block, inner.bs)?;
        let Some(&(disk, len)) = pieces.first() else {
            return Ok(());
        };
        let mut buf = vec![0u8; usize::try_from(len).unwrap_or(0)];
        self.target.read_at(disk, &mut buf)?;
        let id = verify_tag(&buf, Some(loc.block));
        let (header, ea_at) = match id {
            Some(crate::TAG_FE) => (176usize, 168usize),
            Some(crate::TAG_EFE) => (216, 208),
            _ => return Ok(()),
        };
        let used = header
            .saturating_add(usize::try_from(le32(&buf, ea_at).unwrap_or(0)).unwrap_or(0))
            .saturating_add(
                usize::try_from(le32(&buf, ea_at.saturating_add(4)).unwrap_or(0)).unwrap_or(0),
            )
            .min(buf.len());
        if let Some(dest) = buf.get_mut(48..50) {
            dest.copy_from_slice(&links.to_le_bytes());
        }
        if let Some(desc) = buf.get_mut(..used) {
            tag::seal(desc, loc.block);
        }
        let sector = usize::try_from(self.fs.inner.source.sector_size())
            .unwrap_or(512)
            .max(512);
        let end = used.div_ceil(sector).saturating_mul(sector).min(buf.len());
        if let Some(chunk) = buf.get(..end) {
            self.target.write_at(disk, chunk)?;
        }
        Ok(())
    }

    /// Writes the bitmaps and the counts and marks the volume closed.
    fn write_closed(&self, state: &mut State) -> Result<()> {
        for m in &mut state.maps {
            m.flush(&*self.target)?;
        }
        self.target.flush()?;
        let (files, folders, unique) = (state.files, state.folders, state.unique);
        // The table has one entry per partition map: by reference number.
        let parts = state.lvid.n;
        let frees: Vec<(usize, u32)> = state
            .maps
            .iter()
            .map(|m| (usize::from(m.part), m.free_count()))
            .collect();
        for (index, free) in frees {
            if index < parts {
                state.lvid.set_free(index, free);
            }
        }
        state.lvid.set_counts(files, folders, unique);
        state.lvid.stamp();
        state.lvid.set_type(false);
        state.lvid.write(&*self.target)?;
        state.opened = false;
        Ok(())
    }
}

impl FileSystem for UdfWrite {
    fn identity(&self) -> Option<VolumeIdentity> {
        // The counts are the session's live ones, as the descriptor will say them at `close`.
        let st = self.state();
        let mut mark = st.lvid.mark();
        mark.unique = st.unique;
        mark.files = st.files;
        mark.folders = st.folders;
        self.fs.identity_with(Some(mark))
    }
    fn volume_uuid(&self) -> Option<VolumeUuid> {
        self.fs.volume_uuid()
    }
    fn link_count(&self, node: NodeId) -> Result<Option<u32>> {
        self.fs.link_count(node)
    }
    fn health(&self) -> VolumeHealth {
        let st = self.state();
        if st.opened {
            // Opened by this session: the volume is the writer's now.
            VolumeHealth::clean()
        } else {
            health::of_lvid(&st.lvid)
        }
    }
    fn capabilities(&self) -> Option<&'static Capabilities> {
        self.fs.capabilities()
    }
    fn info(&self) -> VolumeInfo {
        self.fs.info()
    }
    fn root(&self) -> NodeId {
        self.fs.root()
    }
    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        self.fs.metadata(node)
    }
    fn lookup(&self, dir: NodeId, name: &str) -> Result<Option<NodeId>> {
        self.fs.lookup(dir, name)
    }
    fn read_dir(&self, dir: NodeId) -> Result<Box<dyn DirStream>> {
        self.fs.read_dir(dir)
    }
    fn extents(&self, node: NodeId, stream: Stream) -> Result<Vec<Extent>> {
        self.fs.extents(node, stream)
    }
    fn open(&self, node: NodeId, stream: Stream) -> Result<Arc<dyn BlockSource>> {
        self.fs.open(node, stream)
    }
    fn writer(&self) -> Option<&dyn FileSystemWrite> {
        Some(self)
    }
}

impl FileSystemWrite for UdfWrite {
    fn write_support(&self, _node: NodeId) -> WriteSupport {
        // `links` is what makes the app delete a file by the name the person
        // picked (`remove_name`), so a file with several names can be deleted.
        // New hard links are not offered (`link` stays unsupported).
        let mut support = WriteSupport::all();
        support.links = atlas_fs_core::fs::Allowed::Yes;
        support
    }
    fn create_dir(&self, parent: NodeId, name: &str, times: &NewTimes) -> Result<NodeId> {
        self.do_create_dir(parent, name, times)
    }
    fn create_file(
        &self,
        parent: NodeId,
        name: &str,
        data: &mut dyn std::io::Read,
        len: u64,
        times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> std::ops::ControlFlow<()>,
    ) -> Result<NodeId> {
        self.do_create_file(parent, name, data, len, times, progress)
    }
    fn overwrite(
        &self,
        node: NodeId,
        data: &mut dyn std::io::Read,
        len: u64,
        times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> std::ops::ControlFlow<()>,
    ) -> Result<()> {
        self.do_overwrite(node, data, len, times, progress)
    }
    fn rename(&self, node: NodeId, new_parent: NodeId, name: &str) -> Result<()> {
        self.do_rename(node, new_parent, name)
    }
    fn remove(&self, node: NodeId) -> Result<()> {
        self.do_remove(node)
    }
    fn remove_name(&self, parent: NodeId, name: &str) -> Result<()> {
        self.do_remove_name(parent, name)
    }
    fn check_name(&self, parent: NodeId, name: &str) -> Result<()> {
        self.do_check_name(parent, name)
    }

    fn check(&self) -> Result<CheckReport> {
        let state = self.state();
        let (problems, scan) = self.findings(&state);
        let mut report = CheckReport {
            checked: scan.checked,
            ..CheckReport::default()
        };
        for (kind, message) in problems {
            report.add(kind, message);
        }
        Ok(report)
    }

    fn close(&self) -> Result<()> {
        let mut state = self.state();
        if state.poisoned || !state.opened {
            return Ok(());
        }
        self.write_closed(&mut state)
    }
}

impl UdfWrite {
    /// The partition kinds, for tests and the report.
    #[doc(hidden)]
    pub fn partition_kinds(&self) -> Vec<&'static str> {
        self.fs
            .inner
            .maps
            .iter()
            .map(|m| match m {
                PartMap::Physical { .. } => "physical",
                PartMap::Metadata { .. } => "metadata",
                PartMap::Sparable { .. } => "sparable",
                PartMap::Virtual { .. } => "virtual",
                PartMap::Unsupported(_) => "unsupported",
            })
            .collect()
    }
}

impl UdfWrite {
    /// Closes the volume as an operation's end does (tests).
    #[cfg(test)]
    pub(super) fn finish_for_test(&self) {
        let mut state = self.state();
        self.finish(&mut state).unwrap();
    }
}

/// The problems `check` reports on `bytes` as they are, replay not run
/// (tests).
#[cfg(test)]
pub(super) fn findings_of(bytes: Vec<u8>) -> String {
    let target = Arc::new(atlas_fs_core::io::block::MemTarget::new(bytes));
    match mount_unreplayed(target) {
        Ok(volume) => {
            let state = volume.state();
            let (problems, _) = volume.findings(&state);
            problems
                .iter()
                .map(|(k, m)| format!("{k:?}: {m}"))
                .collect::<Vec<_>>()
                .join("; ")
        }
        Err(e) => format!("error: {e}"),
    }
}
