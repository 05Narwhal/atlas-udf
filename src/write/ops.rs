// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The operations: allocation, entries, name records, folders growing, and
//! create, overwrite and remove.
//!
//! Every descriptor that is edited in place lies inside **one target sector**
//! (an entry whose CRC span would be longer is refused), so a cut leaves it
//! whole or untouched. A name record is written past the folder's information
//! length first and becomes visible only when the folder's entry is rewritten
//! with the new length; so the order of an operation is: blocks marked used
//! and flushed, content written, the new entry written, the folder's entry
//! rewritten (the commit), then anything freed.

use std::io::Read;
use std::ops::ControlFlow;

use atlas_fs_core::error::{Error, IoContext, Result};
use atlas_fs_core::fs::{FileSystem, NewTimes, NodeId, NodeKind};

use super::mount::{State, UdfWrite, timestamp_now};
use super::scan::extents;
use super::tag;
use crate::{AdForm, Entry, Loc, TAG_FE, TAG_FID, le16, le32, verify_tag};

/// The largest run one allocation descriptor holds, in bytes, less one block.
const MAX_EXTENT: u64 = (1 << 30) - 4096;
/// Bytes copied per step.
const CHUNK: usize = 1 << 20;
/// The longest name stored, in bytes of its CS0 form.
const MAX_NAME: usize = 255;

type NameCache = std::collections::HashMap<Loc, std::collections::HashSet<String>>;

/// A name folded the way a lookup compares names.
fn fold_name(s: &str) -> String {
    s.chars().flat_map(char::to_lowercase).collect()
}

pub(super) fn put(buf: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(dest) = buf.get_mut(at..at.saturating_add(bytes.len())) {
        dest.copy_from_slice(bytes);
    }
}

/// A live name record: (offset, length, flags, target).
type Record = (usize, usize, u8, Loc);

/// A run of blocks of a partition.
#[derive(Clone, Copy, Debug)]
pub(super) struct Run {
    pub part: u16,
    pub block: u32,
    pub blocks: u32,
}

/// A change to a file entry, applied in one write.
#[derive(Default)]
pub(super) struct Edit {
    /// New form and allocation descriptor area (or embedded data).
    pub content: Option<(AdForm, Vec<u8>)>,
    pub size: Option<u64>,
    pub lbr: Option<u64>,
    pub links: Option<u16>,
    /// The modification time to record (`None`: now).
    pub modified: Option<[u8; 12]>,
    /// The creation time to record (extended entries only; `None`: kept).
    pub created: Option<[u8; 12]>,
}

impl UdfWrite {
    fn tss(&self) -> usize {
        usize::try_from(self.target.sector_size())
            .unwrap_or(512)
            .max(512)
    }

    fn bs(&self) -> u64 {
        self.fs.inner.bs
    }

    /// (the partition file content goes to, the partition entries and folders
    /// go to): a metadata partition holds the second when the volume has one.
    fn homes(&self, state: &State) -> Result<(u16, u16)> {
        let mut data = None;
        let mut home = None;
        for m in &state.maps {
            if self.fs.inner.is_metadata(m.part) {
                home = Some(m.part);
            } else if data.is_none() {
                data = Some(m.part);
            }
        }
        let data = data.ok_or_else(|| Error::unsupported("a volume without a data partition"))?;
        Ok((data, home.unwrap_or(data)))
    }

    fn map_of(state: &mut State, part: u16) -> Result<&mut super::bitmap::SpaceBitmap> {
        state
            .maps
            .iter_mut()
            .find(|m| m.part == part)
            .ok_or_else(|| Error::unsupported("a partition without a space bitmap"))
    }

    /// Takes up to `want` free blocks as one run, at or after `goal`.
    fn alloc_run(&self, state: &mut State, part: u16, want: u32, goal: u32) -> Result<Run> {
        let map = Self::map_of(state, part)?;
        let found = map
            .find(goal, want, true)
            .or_else(|| map.find(0, want, true));
        let Some((start, len)) = found else {
            return Err(Error::NoSpace {
                needed: u64::from(want),
                free: 0,
                what: self.full_reason(state, part),
            });
        };
        let len = len.min(want);
        for b in start..start.saturating_add(len) {
            map.set(b, false);
        }
        Ok(Run {
            part,
            block: start,
            blocks: len,
        })
    }

    /// Takes one block from the far end of the partition.
    /// What a full partition is called: a Windows volume's metadata partition
    /// is a fixed size (Julian, 2026-12-06: refuse, do not grow it).
    fn full_reason(&self, state: &State, part: u16) -> &'static str {
        let _ = state;
        if self.fs.inner.is_metadata(part) {
            "metadata partition full"
        } else {
            "volume full"
        }
    }

    fn alloc_entry(&self, state: &mut State, part: u16) -> Result<Run> {
        let map = Self::map_of(state, part)?;
        let Some(block) = map.last_free() else {
            return Err(Error::NoSpace {
                needed: 1,
                free: 0,
                what: self.full_reason(state, part),
            });
        };
        map.set(block, false);
        Ok(Run {
            part,
            block,
            blocks: 1,
        })
    }

    /// Takes `blocks` blocks as at most `max_runs` runs, merging what is next
    /// to each other. On failure everything taken is given back.
    fn alloc_runs(
        &self,
        state: &mut State,
        part: u16,
        blocks: u64,
        max_runs: usize,
        goal: u32,
    ) -> Result<Vec<Run>> {
        let cap = u32::try_from(MAX_EXTENT.checked_div(self.bs()).unwrap_or(1))
            .unwrap_or(1)
            .max(1);
        let mut left = blocks;
        let mut runs: Vec<Run> = Vec::new();
        let mut at = goal;
        while left > 0 {
            let want = u32::try_from(left.min(u64::from(cap))).unwrap_or(cap);
            match self.alloc_run(state, part, want, at) {
                Ok(run) => {
                    left = left.saturating_sub(u64::from(run.blocks));
                    at = run.block.saturating_add(run.blocks);
                    runs.push(run);
                    if runs.len() > max_runs {
                        self.give_back(state, &runs);
                        return Err(Error::NoSpace {
                            needed: blocks,
                            free: 0,
                            what: "too fragmented",
                        });
                    }
                }
                Err(e) => {
                    self.give_back(state, &runs);
                    return Err(e);
                }
            }
        }
        Ok(runs)
    }

    /// Marks runs free again (not flushed).
    fn give_back(&self, state: &mut State, runs: &[Run]) {
        for run in runs {
            if let Ok(map) = Self::map_of(state, run.part) {
                for b in run.block..run.block.saturating_add(run.blocks) {
                    map.set(b, true);
                }
            }
        }
    }

    /// Flushes every bitmap and the target: what a new reference needs first.
    fn flush_space(&self, state: &mut State) -> Result<()> {
        for m in &mut state.maps {
            m.flush(&*self.target)?;
        }
        self.target.flush()
    }

    /// Writes `data` at `block` of `part` (any length, in the pieces the
    /// partition lies in).
    fn write_at_loc(&self, part: u16, block: u32, data: &[u8]) -> Result<()> {
        let mut done = 0usize;
        for (disk, len) in self.fs.inner.resolve(part, block, data.len() as u64)? {
            let len = usize::try_from(len).unwrap_or(0);
            let end = done.saturating_add(len).min(data.len());
            if let Some(chunk) = data.get(done..end) {
                self.target.write_at(disk, chunk)?;
            }
            done = end;
        }
        Ok(())
    }

    /// Writes `data` starting `skip` bytes into the partition block `block`,
    /// through every piece the range lies in (a metadata partition's blocks
    /// need not be contiguous on the medium).
    fn write_range(&self, part: u16, block: u32, skip: usize, data: &[u8]) -> Result<()> {
        let total = skip.saturating_add(data.len());
        let mut at = 0usize;
        for (disk, len) in self.fs.inner.resolve(part, block, total as u64)? {
            let end = at.saturating_add(usize::try_from(len).unwrap_or(0));
            let from = at.max(skip);
            let to = end.min(total);
            if from < to
                && let Some(chunk) = data.get(from.saturating_sub(skip)..to.saturating_sub(skip))
            {
                self.target
                    .write_at(disk.saturating_add(from.saturating_sub(at) as u64), chunk)?;
            }
            at = end;
        }
        Ok(())
    }

    /// The file entry at `loc` as a new version of itself: the edits applied,
    /// resealed, written in one sector. Refuses an entry whose CRC span would
    /// not lie in one sector.
    pub(super) fn rewrite_entry(&self, loc: Loc, edit: &Edit) -> Result<()> {
        let inner = &self.fs.inner;
        let bs = usize::try_from(self.bs()).unwrap_or(2048);
        let mut buf = inner.read_at_loc(loc, self.bs())?;
        let (header, ea_at, unique_at) = match verify_tag(&buf, Some(loc.block)) {
            Some(TAG_FE) => (176usize, 168usize, 160usize),
            Some(crate::TAG_EFE) => (216, 208, 200),
            _ => return Err(Error::unsupported("a damaged file entry")),
        };
        let _ = unique_at;
        let ea_len = usize::try_from(le32(&buf, ea_at).unwrap_or(0)).unwrap_or(usize::MAX);
        let old_l_ad =
            usize::try_from(le32(&buf, ea_at.saturating_add(4)).unwrap_or(0)).unwrap_or(0);
        let area_at = header.saturating_add(ea_len);
        let tail: Vec<u8> = match &edit.content {
            Some((_, area)) => area.clone(),
            None => buf
                .get(area_at..area_at.saturating_add(old_l_ad))
                .unwrap_or(&[])
                .to_vec(),
        };
        let used = area_at.saturating_add(tail.len());
        if used > self.tss().min(bs) {
            return Err(Error::unsupported(
                "an entry whose descriptor spans more than one sector",
            ));
        }
        if let Some((form, _)) = &edit.content {
            let flags = le16(&buf, 34).unwrap_or(0) & !7;
            let code: u16 = match form {
                AdForm::Short => 0,
                AdForm::Long => 1,
                AdForm::Embedded => 3,
            };
            put(&mut buf, 34, &(flags | code).to_le_bytes());
        }
        if let Some(clear) = buf.get_mut(area_at..bs) {
            clear.fill(0);
        }
        put(&mut buf, area_at, &tail);
        put(
            &mut buf,
            ea_at.saturating_add(4),
            &u32::try_from(tail.len()).unwrap_or(0).to_le_bytes(),
        );
        // An FE has the information length at 56 and the blocks recorded at
        // 64; an EFE also has the object size at 64 and the blocks at 72.
        let (lbr_at, extended) = if header == 176 {
            (64, false)
        } else {
            (72, true)
        };
        if let Some(size) = edit.size {
            put(&mut buf, 56, &size.to_le_bytes());
            if extended {
                put(&mut buf, 64, &size.to_le_bytes());
            }
        }
        if let Some(lbr) = edit.lbr {
            put(&mut buf, lbr_at, &lbr.to_le_bytes());
        }
        if let Some(links) = edit.links {
            put(&mut buf, 48, &links.to_le_bytes());
        }
        // The modification time moves with the change, unless the caller
        // gives the one to keep (a copy keeps its source's date).
        let modified = edit.modified.unwrap_or_else(timestamp_now);
        put(&mut buf, if header == 176 { 84 } else { 92 }, &modified);
        if let (Some(created), false) = (edit.created, header == 176) {
            put(&mut buf, 104, &created);
        }
        if let Some(desc) = buf.get_mut(..used) {
            tag::seal(desc, loc.block);
        }
        let sector = self.tss().min(bs);
        let first = buf.get(..sector).unwrap_or(&buf);
        let pieces = inner.resolve(loc.part, loc.block, sector as u64)?;
        let Some(&(disk, _)) = pieces.first() else {
            return Ok(());
        };
        self.target.write_at(disk, first)
    }

    #[cfg(test)]
    pub(super) fn uses_efe_for_test(&self) -> bool {
        self.uses_efe()
    }

    /// The free blocks the bitmaps hold.
    #[cfg(test)]
    pub(super) fn free_blocks_for_test(&self) -> u64 {
        self.state()
            .maps
            .iter()
            .map(|m| u64::from(m.free_count()))
            .sum()
    }

    /// A folder's length in bytes and how many bytes of it are deleted records.
    #[cfg(test)]
    pub(super) fn folder_fill_for_test(&self, folder: NodeId) -> (u64, u64) {
        let inner = &self.fs.inner;
        let loc = Loc::from_node(folder).unwrap();
        let entry = inner.entry(loc).unwrap();
        let bytes = self.folder_bytes(&entry).unwrap();
        (entry.size, Self::deleted_bytes(&bytes))
    }

    /// How many extents a folder holds and how many its entry could.
    #[cfg(test)]
    pub(super) fn folder_extents_for_test(&self, folder: NodeId) -> (usize, usize) {
        let inner = &self.fs.inner;
        let loc = Loc::from_node(folder).unwrap();
        let entry = inner.entry(loc).unwrap();
        let (list, _) = extents(inner, &entry).unwrap();
        (
            list.len(),
            self.max_ads_at(loc, list.iter().any(|e| e.0 != loc.part))
                .unwrap(),
        )
    }

    /// Does the volume write extended entries (the root folder's kind)?
    fn uses_efe(&self) -> bool {
        self.fs
            .inner
            .entry(self.fs.root)
            .is_ok_and(|entry| entry.extended)
    }

    /// A new file entry at `loc`: an EFE when the volume's own are, else an FE.
    /// `created` and `modified` are the caller's dates, or now.
    #[allow(clippy::too_many_arguments)]
    fn build_entry(
        &self,
        template: &[u8],
        loc: Loc,
        file_type: u8,
        links: u16,
        size: u64,
        lbr: u64,
        unique: u64,
        form: AdForm,
        area: &[u8],
        times: &NewTimes,
    ) -> Result<Vec<u8>> {
        let bs = usize::try_from(self.bs()).unwrap_or(2048);
        let extended = self.uses_efe();
        // Offsets of the two layouts: (header, access time, modified, created
        // (EFE only), attribute time, checkpoint, implementation id, unique ID,
        // extended attribute length).
        let header = if extended { 216usize } else { 176 };
        let used = header.saturating_add(area.len());
        if used > self.tss().min(bs) {
            return Err(Error::unsupported(
                "an entry whose descriptor spans more than one sector",
            ));
        }
        let mut buf = vec![0u8; bs];
        tag::begin(
            &mut buf,
            if extended { crate::TAG_EFE } else { TAG_FE },
            le16(template, 2).unwrap_or(2),
        );
        put(&mut buf, 6, template.get(6..8).unwrap_or(&[0, 0]));
        put(&mut buf, 20, &4u16.to_le_bytes()); // strategy 4
        put(&mut buf, 24, &1u16.to_le_bytes()); // one entry
        put(&mut buf, 27, &[file_type]);
        let code: u16 = match form {
            AdForm::Short => 0,
            AdForm::Long => 1,
            AdForm::Embedded => 3,
        };
        put(&mut buf, 34, &code.to_le_bytes());
        put(&mut buf, 36, &u32::MAX.to_le_bytes()); // uid
        put(&mut buf, 40, &u32::MAX.to_le_bytes()); // gid
        // The permissions Linux's own driver gives: rw-r--r-- and rwxr-xr-x.
        let perm: u32 = if file_type == 4 { 0x7CA5 } else { 0x7884 };
        put(&mut buf, 44, &perm.to_le_bytes());
        put(&mut buf, 48, &links.to_le_bytes());
        put(&mut buf, 56, &size.to_le_bytes());
        let now = timestamp_now();
        let modified = super::mount::timestamp_of(times.modified);
        if extended {
            put(&mut buf, 64, &size.to_le_bytes()); // object size
            put(&mut buf, 72, &lbr.to_le_bytes());
            put(&mut buf, 80, &now);
            put(&mut buf, 92, &modified);
            put(&mut buf, 104, &super::mount::timestamp_of(times.created));
            put(&mut buf, 116, &now);
            put(&mut buf, 128, &1u32.to_le_bytes()); // checkpoint
            put(&mut buf, 168, &[0]);
            put(&mut buf, 169, b"*Disk Atlas");
            put(&mut buf, 200, &unique.to_le_bytes());
            put(
                &mut buf,
                212,
                &u32::try_from(area.len()).unwrap_or(0).to_le_bytes(),
            );
        } else {
            put(&mut buf, 64, &lbr.to_le_bytes());
            put(&mut buf, 72, &now);
            put(&mut buf, 84, &modified);
            put(&mut buf, 96, &now);
            put(&mut buf, 108, &1u32.to_le_bytes()); // checkpoint
            put(&mut buf, 128, &[0]);
            put(&mut buf, 129, b"*Disk Atlas");
            put(&mut buf, 160, &unique.to_le_bytes());
            put(
                &mut buf,
                172,
                &u32::try_from(area.len()).unwrap_or(0).to_le_bytes(),
            );
        }
        put(&mut buf, header, area);
        if let Some(desc) = buf.get_mut(..used) {
            tag::seal(desc, loc.block);
        }
        Ok(buf)
    }

    /// The root entry's bytes: the template for tag version and serial.
    fn template(&self) -> Result<Vec<u8>> {
        self.fs.inner.read_at_loc(self.fs.root, self.bs())
    }

    /// Encodes allocation descriptors for `runs` as seen from an entry in
    /// `entry_part`: short when the content lies in the same partition, long
    /// otherwise.
    fn encode_ads(&self, entry_part: u16, runs: &[Run], size: u64) -> (AdForm, Vec<u8>) {
        let bs = self.bs();
        let long = runs.iter().any(|r| r.part != entry_part);
        let form = if long { AdForm::Long } else { AdForm::Short };
        let mut left = size;
        let mut out = Vec::new();
        for run in runs {
            let bytes = u64::from(run.blocks).saturating_mul(bs);
            // The last extent records the bytes in use, not the whole block.
            let len = if left >= bytes { bytes } else { left.max(1) };
            left = left.saturating_sub(bytes);
            out.extend_from_slice(&u32::try_from(len).unwrap_or(0).to_le_bytes());
            out.extend_from_slice(&run.block.to_le_bytes());
            if long {
                out.extend_from_slice(&run.part.to_le_bytes());
                out.extend_from_slice(&[0u8; 6]);
            }
        }
        (form, out)
    }

    /// The most allocation descriptors an entry holds in one sector.
    fn max_ads(&self, long: bool) -> usize {
        let room = self.tss().min(usize::try_from(self.bs()).unwrap_or(512));
        let header = if self.uses_efe() { 216 } else { 176 };
        room.saturating_sub(header)
            .checked_div(if long { 16 } else { 8 })
            .unwrap_or(0)
    }

    /// The most descriptors the entry at `loc` holds as it is: its own header
    /// (a file entry or an extended one) and the extended attributes another
    /// system may have left in it.
    pub(super) fn max_ads_at(&self, loc: Loc, long: bool) -> Result<usize> {
        let bs = usize::try_from(self.bs()).unwrap_or(512);
        let buf = self.fs.inner.read_at_loc(loc, self.bs())?;
        let (header, ea_at) = match verify_tag(&buf, Some(loc.block)) {
            Some(TAG_FE) => (176usize, 168usize),
            Some(crate::TAG_EFE) => (216, 208),
            _ => return Err(Error::unsupported("a damaged file entry")),
        };
        let ea_len = usize::try_from(le32(&buf, ea_at).unwrap_or(0)).unwrap_or(usize::MAX);
        Ok(self
            .tss()
            .min(bs)
            .saturating_sub(header)
            .saturating_sub(ea_len)
            .checked_div(if long { 16 } else { 8 })
            .unwrap_or(0))
    }

    /// Copies `len` bytes from `data` into `runs`, in chunks.
    fn stream_into(
        &self,
        runs: &[Run],
        data: &mut dyn Read,
        len: u64,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<()> {
        let bs = self.bs();
        let mut done = 0u64;
        let mut buf = vec![0u8; CHUNK];
        for run in runs {
            let mut at = 0u64;
            let total = u64::from(run.blocks).saturating_mul(bs);
            while at < total && done < len {
                let step = total
                    .saturating_sub(at)
                    .min(len.saturating_sub(done))
                    .min(CHUNK as u64);
                let n = usize::try_from(step).unwrap_or(CHUNK);
                let chunk = buf
                    .get_mut(..n)
                    .ok_or_else(|| Error::unsupported("a copy chunk"))?;
                data.read_exact(chunk).map_err(|e| {
                    Error::io(
                        IoContext::Read {
                            offset: done,
                            len: step,
                        },
                        e,
                    )
                })?;
                // Whole blocks: the tail of the last one is zeros.
                let padded = usize::try_from(step.div_ceil(bs).saturating_mul(bs)).unwrap_or(n);
                if let Some(pad) = buf.get_mut(n..padded) {
                    pad.fill(0);
                }
                let block = run
                    .block
                    .saturating_add(u32::try_from(at.checked_div(bs).unwrap_or(0)).unwrap_or(0));
                if let Some(out) = buf.get(..padded) {
                    self.write_at_loc(run.part, block, out)?;
                }
                at = at.saturating_add(step.div_ceil(bs).saturating_mul(bs));
                done = done.saturating_add(step);
                if progress(done).is_break() {
                    return Err(Error::Cancelled);
                }
            }
        }
        Ok(())
    }

    /// The name as stored: compression 8 (one byte a character) when every
    /// character fits, else 16 (UTF-16 big endian).
    pub(super) fn cs0(name: &str) -> Vec<u8> {
        if name.chars().all(|c| u32::from(c) <= 0xFF) {
            let mut out = vec![8u8];
            out.extend(
                name.chars()
                    .map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?')),
            );
            out
        } else {
            let mut out = vec![16u8];
            for unit in name.encode_utf16() {
                out.extend_from_slice(&unit.to_be_bytes());
            }
            out
        }
    }

    pub(super) fn valid_name(name: &str) -> Result<()> {
        let bad = |reason: &'static str| Error::InvalidName {
            reason: reason.into(),
        };
        if name.is_empty() || name == "." || name == ".." {
            return Err(bad("an empty or reserved name"));
        }
        if name
            .chars()
            .any(|c| c == '/' || c == '\0' || c.is_control())
        {
            return Err(bad("a name with a slash or a control character"));
        }
        if Self::cs0(name).len() > MAX_NAME {
            return Err(bad("a name longer than 255 bytes"));
        }
        Ok(())
    }

    /// A name record, tag location not yet set (`seal_fid`).
    fn build_fid(
        &self,
        template: &[u8],
        name: &[u8],
        flags: u8,
        target: Loc,
        unique_low: u32,
        len_iu: usize,
    ) -> Vec<u8> {
        let l_fi = if name.is_empty() { 0 } else { name.len() };
        let total = 38usize
            .saturating_add(len_iu)
            .saturating_add(l_fi)
            .saturating_add(3)
            & !3;
        let mut buf = vec![0u8; total];
        tag::begin(&mut buf, TAG_FID, le16(template, 2).unwrap_or(2));
        put(&mut buf, 6, template.get(6..8).unwrap_or(&[0, 0]));
        put(&mut buf, 16, &1u16.to_le_bytes());
        put(&mut buf, 18, &[flags]);
        put(&mut buf, 19, &[u8::try_from(l_fi).unwrap_or(0)]);
        if flags & 0x04 == 0 {
            put(
                &mut buf,
                20,
                &u32::try_from(self.bs()).unwrap_or(2048).to_le_bytes(),
            );
            put(&mut buf, 24, &target.block.to_le_bytes());
            put(&mut buf, 28, &target.part.to_le_bytes());
            put(&mut buf, 32, &unique_low.to_le_bytes());
        }
        put(
            &mut buf,
            36,
            &u16::try_from(len_iu).unwrap_or(0).to_le_bytes(),
        );
        put(&mut buf, 38usize.saturating_add(len_iu), name);
        buf
    }

    /// Seals every name record of `data` for a folder whose bytes start at
    /// block `first` of its partition (`per_block` bytes a block).
    fn seal_fids(data: &mut [u8], first: u32, per_block: usize) {
        let mut pos = 0usize;
        while pos.saturating_add(38) <= data.len() {
            let l_fi = usize::from(data.get(pos.saturating_add(19)).copied().unwrap_or(0));
            let l_iu = usize::from(le16(data, pos.saturating_add(36)).unwrap_or(0));
            let total = 38usize
                .saturating_add(l_iu)
                .saturating_add(l_fi)
                .saturating_add(3)
                & !3;
            let block = first.saturating_add(
                u32::try_from(pos.checked_div(per_block).unwrap_or(0)).unwrap_or(0),
            );
            if let Some(rec) = data.get_mut(pos..pos.saturating_add(total)) {
                tag::seal(rec, block);
            } else {
                break;
            }
            pos = pos.saturating_add(total);
        }
    }

    /// The bytes of a folder and where its records start: every live record's
    /// offset, length and target.
    fn folder_records(&self, entry: &Entry) -> Result<(Vec<u8>, Vec<Record>)> {
        let src = self.fs.inner.content(entry)?;
        let mut data =
            vec![0u8; usize::try_from(src.len()).map_err(|_| Error::unsupported("a folder"))?];
        src.read_at(0, &mut data)?;
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos.saturating_add(38) <= data.len() {
            let l_fi = usize::from(data.get(pos.saturating_add(19)).copied().unwrap_or(0));
            let l_iu = usize::from(le16(&data, pos.saturating_add(36)).unwrap_or(0));
            let total = 38usize
                .saturating_add(l_iu)
                .saturating_add(l_fi)
                .saturating_add(3)
                & !3;
            let flags = data.get(pos.saturating_add(18)).copied().unwrap_or(0);
            if flags & 0x04 == 0
                && let Some(target) = Loc::long(&data, pos.saturating_add(20))
            {
                out.push((pos, total, flags, target));
            }
            pos = pos.saturating_add(total);
        }
        Ok((data, out))
    }

    /// A folder's bytes, all of them (deleted records too).
    fn folder_bytes(&self, entry: &Entry) -> Result<Vec<u8>> {
        let src = self.fs.inner.content(entry)?;
        let mut data =
            vec![0u8; usize::try_from(src.len()).map_err(|_| Error::unsupported("a folder"))?];
        src.read_at(0, &mut data)?;
        Ok(data)
    }

    /// The records of a folder without its deleted ones, in order (the
    /// parent record and every live name). With `sector`, a record whose
    /// 38-byte head would cross a sector boundary is preceded by the minimal
    /// deleted record that moves it to the next sector (as `append_fid`
    /// does). Tag locations are not set. A folder whose records do not fill
    /// its length exactly is refused.
    fn strip_deleted(&self, data: &[u8], sector: Option<usize>) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(data.len());
        let mut pos = 0usize;
        while pos < data.len() {
            if pos.saturating_add(38) > data.len() {
                return Err(Error::unsupported("a folder whose records do not fill it"));
            }
            let l_fi = usize::from(data.get(pos.saturating_add(19)).copied().unwrap_or(0));
            let l_iu = usize::from(le16(data, pos.saturating_add(36)).unwrap_or(0));
            let total = 38usize
                .saturating_add(l_iu)
                .saturating_add(l_fi)
                .saturating_add(3)
                & !3;
            let rec = data
                .get(pos..pos.saturating_add(total))
                .ok_or_else(|| Error::unsupported("a folder whose records do not fill it"))?;
            pos = pos.saturating_add(total);
            if rec.get(18).copied().unwrap_or(0) & 0x04 != 0 {
                continue;
            }
            if let Some(sec) = sector
                && out.len().checked_rem(sec).unwrap_or(0).saturating_add(38) > sec
            {
                out.extend_from_slice(&self.pad_record()?);
            }
            out.extend_from_slice(rec);
        }
        Ok(out)
    }

    /// The minimal deleted record (40 bytes) that moves the next record to the
    /// next sector.
    fn pad_record(&self) -> Result<Vec<u8>> {
        let mut pad = self.build_fid(
            &self.template()?,
            &[],
            0x04,
            Loc { part: 0, block: 0 },
            0,
            0,
        );
        pad.truncate(40);
        Ok(pad)
    }

    /// How many bytes of deleted records a folder's bytes hold.
    fn deleted_bytes(data: &[u8]) -> u64 {
        let mut pos = 0usize;
        let mut sum = 0u64;
        while pos.saturating_add(38) <= data.len() {
            let l_fi = usize::from(data.get(pos.saturating_add(19)).copied().unwrap_or(0));
            let l_iu = usize::from(le16(data, pos.saturating_add(36)).unwrap_or(0));
            let total = 38usize
                .saturating_add(l_iu)
                .saturating_add(l_fi)
                .saturating_add(3)
                & !3;
            if data.get(pos.saturating_add(18)).copied().unwrap_or(0) & 0x04 != 0 {
                sum = sum.saturating_add(total as u64);
            }
            pos = pos.saturating_add(total);
        }
        sum
    }

    /// Puts `bytes` (the folder's new records, unsealed, the new one last) in
    /// one new run in place of `old`, then returns the old blocks: the new run
    /// is written and flushed in the bitmap, the entry rewritten to point at it
    /// (the commit), the old blocks go back. A cut before the commit leaves
    /// the old folder (the new run a leak the replay gives back).
    fn relocate_folder(
        &self,
        state: &mut State,
        folder: Loc,
        old: &[Run],
        mut bytes: Vec<u8>,
        part: u16,
        links: u16,
    ) -> Result<()> {
        let bs = usize::try_from(self.bs()).unwrap_or(2048);
        let total = (bytes.len() as u64).div_ceil(self.bs()).max(1);
        let fresh = self.alloc_runs(state, part, total, 1, 0)?;
        let run = *fresh.first().ok_or_else(|| Error::unsupported("no run"))?;
        Self::seal_fids(&mut bytes, run.block, bs);
        let size = bytes.len() as u64;
        bytes.resize(
            usize::try_from(total.saturating_mul(self.bs()))
                .map_err(|_| Error::unsupported("a folder"))?,
            0,
        );
        self.write_at_loc(run.part, run.block, &bytes)?;
        self.flush_space(state)?;
        let (form, area) = self.encode_ads(folder.part, &fresh, size);
        self.rewrite_entry(
            folder,
            &Edit {
                content: Some((form, area)),
                size: Some(size),
                lbr: Some(total),
                links: Some(links),
                ..Edit::default()
            },
        )?;
        self.target.flush()?;
        self.give_back(state, old);
        state.deleted.insert(folder, 0);
        self.flush_space(state)
    }

    /// Notes that a record of `total` bytes in `folder` was marked deleted.
    fn note_deleted(state: &mut State, folder: Loc, total: usize) {
        if let Some(d) = state.deleted.get_mut(&folder) {
            *d = d.saturating_add(total as u64);
        }
    }

    /// Appends `fid` (unsealed) to the folder at `folder` and rewrites its
    /// entry with `links` (the commit of the name). New blocks the folder
    /// needs are taken here and flushed before the entry is rewritten.
    fn append_fid(
        &self,
        state: &mut State,
        folder: Loc,
        mut fid: Vec<u8>,
        links: u16,
    ) -> Result<()> {
        let inner = &self.fs.inner;
        let bs = usize::try_from(self.bs()).unwrap_or(2048);
        let sec = self.tss().min(bs);
        let entry = inner.entry(folder)?;
        let (_, home) = self.homes(state)?;
        if entry.form == AdForm::Embedded {
            // Embedded: the records lie in the entry, location = the entry.
            let mut data = entry.area.clone();
            data.truncate(usize::try_from(entry.size).unwrap_or(0));
            tag::seal(&mut fid, folder.block);
            let header = if entry.extended { 216usize } else { 176 };
            let room = header.saturating_add(usize::try_from(entry.ea_len).unwrap_or(0));
            // The deleted records go when the new one would not fit without
            // that (an embedded folder is one sector: a rewrite of the entry).
            if room.saturating_add(data.len()).saturating_add(fid.len()) > sec
                && let Ok(live) = self.strip_deleted(&data, None)
            {
                data = live;
            }
            data.extend_from_slice(&fid);
            let used = room.saturating_add(data.len());
            if used <= sec {
                let size = data.len() as u64;
                return self.rewrite_entry(
                    folder,
                    &Edit {
                        content: Some((AdForm::Embedded, data)),
                        size: Some(size),
                        links: Some(links),
                        ..Edit::default()
                    },
                );
            }
            // Grows past the entry: move the records into a block of their own.
            let blocks = (data.len() as u64).div_ceil(self.bs());
            let runs = self.alloc_runs(state, home, blocks, 1, 0)?;
            let run = *runs.first().ok_or_else(|| Error::unsupported("no run"))?;
            // The records are re-sealed for the block that now holds them.
            let mut moved = data.clone();
            moved.truncate(data.len().saturating_sub(fid.len()));
            moved.extend_from_slice(&fid);
            Self::seal_fids(&mut moved, run.block, bs);
            let size = moved.len() as u64;
            moved.resize(
                usize::try_from(blocks.saturating_mul(self.bs())).unwrap_or(0),
                0,
            );
            self.write_at_loc(run.part, run.block, &moved)?;
            self.flush_space(state)?;
            let (form, ads) = self.encode_ads(folder.part, &runs, size);
            return self.rewrite_entry(
                folder,
                &Edit {
                    content: Some((form, ads)),
                    size: Some(size),
                    lbr: Some(blocks),
                    links: Some(links),
                    ..Edit::default()
                },
            );
        }
        let (list, aeds) = extents(inner, &entry)?;
        if !aeds.is_empty() {
            return Err(Error::unsupported("a folder with continuation extents"));
        }
        let mut runs: Vec<Run> = list
            .iter()
            .map(|&(part, block, len)| Run {
                part,
                block,
                blocks: u32::try_from(len.div_ceil(self.bs())).unwrap_or(0),
            })
            .collect();
        let allocated: u64 = runs
            .iter()
            .map(|r| u64::from(r.blocks).saturating_mul(self.bs()))
            .sum();
        // Where the record goes: its 38-byte head (the part a later write
        // changes: the deleted flag, the parent's pointer, the checksum and
        // the CRC) must lie in one sector, so one sector write replaces it. A
        // minimal deleted record before it moves it to the next sector when the
        // head would cross (the record itself may run on: no folder entry may
        // be longer than a block, and this one is not).
        let mut pos = usize::try_from(entry.size).unwrap_or(usize::MAX);
        let mut staged: Vec<u8> = Vec::new();
        let in_sec = pos.checked_rem(sec).unwrap_or(0);
        if in_sec.saturating_add(38) > sec {
            let mut pad = self.build_fid(
                &self.template()?,
                &[],
                0x04,
                Loc { part: 0, block: 0 },
                0,
                0,
            );
            pad.truncate(40);
            staged.extend_from_slice(&pad);
        }
        staged.extend_from_slice(&fid);
        let end = pos.saturating_add(staged.len());
        let last_part = runs.last().map_or(home, |r| r.part);
        let mut new_runs: Vec<Run> = Vec::new();
        if (end as u64) > allocated {
            // Deleted name records are never reused in place: when they make
            // up a good part of the folder, the folder is rewritten without
            // them (into one new run) instead of growing (a quarter of its
            // length and at least a block, so the cost per operation stays
            // constant).
            let known = match state.deleted.get(&folder) {
                Some(&d) => d,
                None => {
                    let d = Self::deleted_bytes(&self.folder_bytes(&entry)?);
                    state.deleted.insert(folder, d);
                    d
                }
            };
            if known >= self.bs().max(entry.size / 4) {
                // A folder whose records do not fill it (another system's)
                // grows as it always did; so does one with no room for the
                // new run, and neither is tried again before a quarter of the
                // folder has been deleted anew.
                if let Ok(mut bytes) = self.strip_deleted(&self.folder_bytes(&entry)?, Some(sec)) {
                    let pad = bytes.len().checked_rem(sec).unwrap_or(0).saturating_add(38) > sec;
                    if pad {
                        bytes.extend_from_slice(&self.pad_record()?);
                    }
                    bytes.extend_from_slice(&fid);
                    match self.relocate_folder(state, folder, &runs, bytes, last_part, links) {
                        Err(Error::NoSpace { .. }) => {}
                        other => return other,
                    }
                }
                state.deleted.insert(folder, 0);
            }
            let need = (end as u64).saturating_sub(allocated).div_ceil(self.bs());
            let goal = runs.last().map_or(0, |r| r.block.saturating_add(r.blocks));
            let long = runs.iter().any(|r| r.part != folder.part) || last_part != folder.part;
            let room = self.max_ads_at(folder, long)?.saturating_sub(runs.len());
            // Exactly what is needed, next to the last extent when it is free:
            // every block is accounted for by the extents, which add up to the
            // folder's length (the extents stay few by merging).
            let mut grown = runs.clone();
            let got = self.alloc_runs(state, last_part, need, room.max(1), goal);
            let fits = match got {
                Ok(got) => {
                    for run in got {
                        match grown.last_mut() {
                            Some(last)
                                if last.part == run.part
                                    && last.block.saturating_add(last.blocks) == run.block
                                    && u64::from(last.blocks)
                                        .saturating_add(u64::from(run.blocks))
                                        <= MAX_EXTENT.checked_div(self.bs()).unwrap_or(1) =>
                            {
                                last.blocks = last.blocks.saturating_add(run.blocks);
                            }
                            _ => grown.push(run),
                        }
                        new_runs.push(run);
                    }
                    if grown.len()
                        > self.max_ads_at(folder, grown.iter().any(|r| r.part != folder.part))?
                    {
                        self.give_back(state, &new_runs);
                        false
                    } else {
                        true
                    }
                }
                Err(Error::NoSpace {
                    what: "too fragmented",
                    ..
                }) => false,
                Err(e) => return Err(e),
            };
            if !fits {
                // The extents ran out (data takes the block next to the
                // folder's end, so every growth is a new extent): the whole
                // folder moves to one new run, its records sealed for the new
                // place, and the old blocks go back once the entry points at
                // the new ones.
                let mut bytes = self.folder_bytes(&entry)?;
                bytes.extend_from_slice(&staged);
                return self.relocate_folder(state, folder, &runs, bytes, last_part, links);
            }
            runs = grown;
        }
        // Tag location: the block that holds the record's first byte.
        let place = |off: usize| -> Option<(Run, u32, usize)> {
            let mut base = 0usize;
            for run in &runs {
                let len =
                    usize::try_from(u64::from(run.blocks).saturating_mul(self.bs())).unwrap_or(0);
                if off < base.saturating_add(len) {
                    let within = off.saturating_sub(base);
                    let block = run.block.saturating_add(
                        u32::try_from(within.checked_div(bs).unwrap_or(0)).unwrap_or(0),
                    );
                    return Some((*run, block, within));
                }
                base = base.saturating_add(len);
            }
            None
        };
        let mut off = pos;
        let mut at = 0usize;
        let mut written = Vec::new();
        while at < staged.len() {
            let rec_len = {
                let l_fi = usize::from(staged.get(at.saturating_add(19)).copied().unwrap_or(0));
                let l_iu = usize::from(le16(&staged, at.saturating_add(36)).unwrap_or(0));
                38usize
                    .saturating_add(l_iu)
                    .saturating_add(l_fi)
                    .saturating_add(3)
                    & !3
            };
            let (_, block, _) =
                place(off).ok_or_else(|| Error::unsupported("a folder past its extents"))?;
            if let Some(rec) = staged.get_mut(at..at.saturating_add(rec_len)) {
                tag::seal(rec, block);
            }
            written.push((off, at, rec_len));
            off = off.saturating_add(rec_len);
            at = at.saturating_add(rec_len);
        }
        // Write the records into the extents, run by run.
        let mut rest = staged.as_slice();
        while !rest.is_empty() {
            let (run, block, within) =
                place(pos).ok_or_else(|| Error::unsupported("a folder past its extents"))?;
            let run_end =
                usize::try_from(u64::from(run.blocks).saturating_mul(self.bs())).unwrap_or(0);
            let in_block = within.checked_rem(bs).unwrap_or(0);
            let take = rest.len().min(run_end.saturating_sub(within));
            let (head, tail) = rest.split_at(take);
            self.write_range(run.part, block, in_block, head)?;
            pos = pos.saturating_add(take);
            rest = tail;
        }
        let _ = written;
        self.flush_space(state)?;
        let size = entry.size.saturating_add(staged.len() as u64);
        let blocks: u64 = runs.iter().map(|r| u64::from(r.blocks)).sum();
        // The extents add up to the folder's length (the last one is as long
        // as what is in use), as Windows writes them and chkdsk checks.
        let (form, area) = self.encode_ads(folder.part, &runs, size);
        self.rewrite_entry(
            folder,
            &Edit {
                content: Some((form, area)),
                size: Some(size),
                lbr: Some(blocks),
                links: Some(links),
                ..Edit::default()
            },
        )?;
        Ok(())
    }
}

impl UdfWrite {
    /// Whether a name exists in a folder.
    fn exists(&self, folder: Loc, name: &str) -> Result<bool> {
        Ok(self.fs.lookup(folder.node(), name)?.is_some())
    }

    /// After a create that succeeded: the folders' cached names (taken before
    /// `begin` cleared them) come back, the created name added to its folder's.
    fn keep_names(state: &mut State, mut kept: NameCache, folder: Loc, name: &str) {
        if let Some(set) = kept.get_mut(&folder) {
            set.insert(fold_name(name));
        }
        // A tree copy visits few folders at a time; a bound keeps the map small.
        if kept.len() <= 64 {
            state.names = kept;
        }
    }

    /// Whether `name` (folded, as `lookup` does) is in the folder, through the
    /// folder's cached names: the folder is read once for a run of creates.
    fn exists_cached(&self, folder: Loc, name: &str) -> Result<bool> {
        let want = fold_name(name);
        let mut guard = self.state();
        if let Some(set) = guard.names.get(&folder) {
            return Ok(set.contains(&want));
        }
        let mut set = std::collections::HashSet::new();
        let mut walker = self.fs.folder(folder.node())?;
        while let Some(fid) = walker.next_fid()? {
            set.insert(fold_name(&fid.name));
        }
        let found = set.contains(&want);
        if guard.names.len() >= 64 {
            guard.names.clear();
        }
        guard.names.insert(folder, set);
        Ok(found)
    }

    fn folder_loc(&self, node: NodeId) -> Result<Loc> {
        let loc =
            Loc::from_node(node).ok_or_else(|| Error::unsupported("a node of another volume"))?;
        let entry = self.fs.inner.entry(loc)?;
        if entry.kind != NodeKind::Directory {
            return Err(Error::unsupported("not a folder"));
        }
        Ok(loc)
    }

    pub(super) fn do_check_name(&self, parent: NodeId, name: &str) -> Result<()> {
        Self::valid_name(name)?;
        let folder = self.folder_loc(parent)?;
        if self.exists_cached(folder, name)? {
            return Err(Error::AlreadyExists {
                name: name.to_owned(),
            });
        }
        Ok(())
    }

    fn create_dir_body(&self, parent: NodeId, name: &str, times: &NewTimes) -> Result<NodeId> {
        self.do_check_name(parent, name)?;
        let folder = self.folder_loc(parent)?;
        let mut guard = self.state();
        let state = &mut *guard;
        let mut kept = if state.scanned {
            std::mem::take(&mut state.names)
        } else {
            Default::default()
        };
        self.begin(state)?;
        self.require_live(state, folder)?;
        let (_, home) = self.homes(state)?;
        let template = self.template()?;
        let run = self.alloc_entry(state, home)?;
        let loc = Loc {
            part: run.part,
            block: run.block,
        };
        let unique = state.unique;
        // The new folder holds one record: its parent.
        let mut up = self.build_fid(&template, &[], 0x0A, folder, 0, 0);
        tag::seal(&mut up, loc.block);
        let entry = self.build_entry(
            &template,
            loc,
            4,
            1,
            up.len() as u64,
            0,
            unique,
            AdForm::Embedded,
            &up,
            times,
        )?;
        self.flush_space(state)?;
        self.write_at_loc(loc.part, loc.block, &entry)?;
        self.target.flush()?;
        let parent_entry = self.fs.inner.entry(folder)?;
        let fid = self.build_fid(
            &template,
            &Self::cs0(name),
            0x02,
            loc,
            u32::try_from(unique & 0xFFFF_FFFF).unwrap_or(0),
            0,
        );
        let links = parent_entry.links.saturating_add(1);
        let result = self.append_fid(state, folder, fid, links);
        self.commit_counts(state, result, loc, folder, &[run], |s| {
            s.folders = s.folders.saturating_add(1);
        })?;
        Self::keep_names(state, std::mem::take(&mut kept), folder, name);
        Ok(loc.node())
    }

    /// A refused or cancelled operation leaves the volume as it was: if it was
    /// opened for the operation it is closed again. A failed write poisons the
    /// session instead (the next mount repairs).
    fn settle<T>(&self, result: Result<T>) -> Result<T> {
        if let Err(e) = &result {
            let mut state = self.state();
            let wrote = matches!(e, Error::Io { .. } | Error::AccessDenied { .. });
            if wrote {
                state.poisoned = true;
            } else if state.opened && !state.poisoned {
                let _ = self.finish(&mut state);
            }
        }
        result
    }

    pub(super) fn do_create_dir(
        &self,
        parent: NodeId,
        name: &str,
        times: &NewTimes,
    ) -> Result<NodeId> {
        let result = self.create_dir_body(parent, name, times);
        self.settle(result)
    }

    pub(super) fn do_create_file(
        &self,
        parent: NodeId,
        name: &str,
        data: &mut dyn Read,
        len: u64,
        times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<NodeId> {
        let result = self.create_file_body(parent, name, data, len, times, progress);
        self.settle(result)
    }

    pub(super) fn do_remove(&self, node: NodeId) -> Result<()> {
        let result = self.remove_body(node);
        self.settle(result)
    }

    /// Removes the one name `name` in `parent`. The item and its blocks go
    /// with its last name; a file that has other names keeps them.
    pub(super) fn do_remove_name(&self, parent: NodeId, name: &str) -> Result<()> {
        let result = self.remove_name_body(parent, name);
        self.settle(result)
    }

    pub(super) fn do_overwrite(
        &self,
        node: NodeId,
        data: &mut dyn Read,
        len: u64,
        times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<()> {
        let result = self.overwrite_body(node, data, len, times, progress);
        self.settle(result)
    }

    /// After the commit write of an operation: the counts, the unique ID, the
    /// parent map; then the volume is closed. An error poisons the session.
    fn commit_counts(
        &self,
        state: &mut State,
        result: Result<()>,
        loc: Loc,
        parent: Loc,
        undo: &[Run],
        bump: impl FnOnce(&mut State),
    ) -> Result<()> {
        if let Err(e) = result {
            // A refusal (no room for the name) leaves nothing referring to the
            // new blocks: they are given back. Anything else may have written.
            if matches!(e, Error::NoSpace { .. } | Error::Unsupported(_)) {
                self.give_back(state, undo);
                self.flush_space(state)?;
            } else {
                state.poisoned = true;
            }
            return Err(e);
        }
        bump(state);
        state.unique = state.unique.saturating_add(1);
        state.parents.insert(loc, parent);
        self.finish(state)
    }

    fn create_file_body(
        &self,
        parent: NodeId,
        name: &str,
        data: &mut dyn Read,
        len: u64,
        times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<NodeId> {
        self.do_check_name(parent, name)?;
        let folder = self.folder_loc(parent)?;
        let mut guard = self.state();
        let state = &mut *guard;
        let mut kept = if state.scanned {
            std::mem::take(&mut state.names)
        } else {
            Default::default()
        };
        self.begin(state)?;
        self.require_live(state, folder)?;
        let (data_part, home) = self.homes(state)?;
        let template = self.template()?;
        let bs = self.bs();
        let header = if self.uses_efe() { 216u64 } else { 176 };
        let embed =
            header.saturating_add(len) <= self.tss().min(usize::try_from(bs).unwrap_or(512)) as u64;
        let entry_run = self.alloc_entry(state, home)?;
        let loc = Loc {
            part: entry_run.part,
            block: entry_run.block,
        };
        let unique = state.unique;
        let (runs, form, area) = if embed {
            let mut inline = vec![0u8; usize::try_from(len).unwrap_or(0)];
            data.read_exact(&mut inline)
                .map_err(|e| Error::io(IoContext::Read { offset: 0, len }, e))?;
            (Vec::new(), AdForm::Embedded, inline)
        } else {
            let blocks = len.div_ceil(bs);
            let long = data_part != home;
            let runs = match self.alloc_runs(state, data_part, blocks, self.max_ads(long), 0) {
                Ok(r) => r,
                Err(e) => {
                    self.give_back(state, &[entry_run]);
                    return Err(e);
                }
            };
            let (form, area) = self.encode_ads(home, &runs, len);
            (runs, form, area)
        };
        self.flush_space(state)?;
        if !runs.is_empty()
            && let Err(e) = self.stream_into(&runs, data, len, progress)
        {
            // Nothing refers to the blocks yet: give them back.
            self.give_back(state, &runs);
            self.give_back(state, &[entry_run]);
            if !matches!(e, Error::Cancelled) {
                state.poisoned = true;
            }
            self.flush_space(state)?;
            return Err(e);
        }
        let lbr = runs.iter().map(|r| u64::from(r.blocks)).sum();
        let entry = self.build_entry(&template, loc, 5, 1, len, lbr, unique, form, &area, times)?;
        self.write_at_loc(loc.part, loc.block, &entry)?;
        self.target.flush()?;
        let fid = self.build_fid(
            &template,
            &Self::cs0(name),
            0,
            loc,
            u32::try_from(unique & 0xFFFF_FFFF).unwrap_or(0),
            0,
        );
        let links = self.fs.inner.entry(folder)?.links;
        let mut undo = runs.clone();
        undo.push(entry_run);
        let result = self.append_fid(state, folder, fid, links);
        self.commit_counts(state, result, loc, folder, &undo, |s| {
            s.files = s.files.saturating_add(1);
        })?;
        Self::keep_names(state, std::mem::take(&mut kept), folder, name);
        Ok(loc.node())
    }

    /// The blocks an entry holds: its own, its extents and continuations.
    fn blocks_of(&self, entry: &Entry) -> Result<Vec<Run>> {
        let bs = self.bs();
        let (list, aeds) = extents(&self.fs.inner, entry)?;
        let mut out = vec![Run {
            part: entry.loc.part,
            block: entry.loc.block,
            blocks: 1,
        }];
        out.extend(list.iter().map(|&(part, block, len)| Run {
            part,
            block,
            blocks: u32::try_from(len.div_ceil(bs)).unwrap_or(0),
        }));
        out.extend(aeds.iter().map(|a| Run {
            part: a.part,
            block: a.block,
            blocks: 1,
        }));
        Ok(out)
    }

    /// Replaces the name record at `pos` of a folder with `rec` (the same
    /// length, sealed), in one sector write, or in the entry for an embedded
    /// folder; `links` is the folder's new link count if it changes.
    fn replace_record(
        &self,
        folder: Loc,
        folder_entry: &Entry,
        pos: usize,
        rec: &[u8],
        links: Option<u16>,
    ) -> Result<()> {
        if folder_entry.form == AdForm::Embedded {
            let mut area = folder_entry.area.clone();
            if let Some(dest) = area.get_mut(pos..pos.saturating_add(rec.len())) {
                dest.copy_from_slice(rec);
            }
            self.rewrite_entry(
                folder,
                &Edit {
                    content: Some((AdForm::Embedded, area)),
                    links,
                    ..Edit::default()
                },
            )?;
        } else {
            let disk = self.record_disk(folder_entry, pos)?;
            // Only the head changes (flags, pointer, checksum, CRC).
            self.target.write_at(disk, rec.get(..38).unwrap_or(rec))?;
            self.target.flush()?;
            if links.is_some() {
                self.rewrite_entry(
                    folder,
                    &Edit {
                        links,
                        ..Edit::default()
                    },
                )?;
            }
        }
        Ok(())
    }

    /// Where the name record at `pos` of a folder lies on the medium, if its
    /// 38-byte head lies in one sector (one write replaces it); a record made
    /// by another system may start where its head runs over a sector boundary,
    /// which this refuses: it is asked before anything is written.
    fn record_disk(&self, folder_entry: &Entry, pos: usize) -> Result<u64> {
        if folder_entry.form == AdForm::Embedded {
            return Ok(0);
        }
        let (list, _) = extents(&self.fs.inner, folder_entry)?;
        let mut base = 0u64;
        let mut disk = None;
        for (part, block, len) in list {
            if (pos as u64) < base.saturating_add(len) {
                let within = (pos as u64).saturating_sub(base);
                let blk = block.saturating_add(
                    u32::try_from(within.checked_div(self.bs()).unwrap_or(0)).unwrap_or(0),
                );
                let first = self.fs.inner.resolve(part, blk, 1)?;
                disk = first.first().map(|p| {
                    p.0.saturating_add(within.checked_rem(self.bs()).unwrap_or(0))
                });
                break;
            }
            base = base.saturating_add(len);
        }
        let disk = disk.ok_or_else(|| Error::unsupported("a name record outside its folder"))?;
        let sec = self.tss() as u64;
        if disk.checked_rem(sec).unwrap_or(0).saturating_add(38) > sec {
            return Err(Error::unsupported("a name record across a sector"));
        }
        Ok(disk)
    }

    fn remove_body(&self, node: NodeId) -> Result<()> {
        let loc =
            Loc::from_node(node).ok_or_else(|| Error::unsupported("a node of another volume"))?;
        let mut guard = self.state();
        let state = &mut *guard;
        self.begin(state)?;
        state.dropped.remove(&loc);
        let entry = self.fs.inner.entry(loc)?;
        if loc == self.fs.root {
            return Err(Error::unsupported("the root folder cannot be removed"));
        }
        if entry.links > 1 {
            return Err(Error::unsupported(
                "a file with several names: remove is by name, which this does not do yet",
            ));
        }
        let is_dir = entry.kind == NodeKind::Directory;
        if is_dir {
            let (_, records) = self.folder_records(&entry)?;
            if records.iter().any(|r| r.2 & 0x08 == 0) {
                return Err(Error::NotEmpty);
            }
        }
        let parent = *state
            .parents
            .get(&loc)
            .ok_or_else(|| Error::unsupported("an entry no folder names"))?;
        let parent_entry = self.fs.inner.entry(parent)?;
        let (data, records) = self.folder_records(&parent_entry)?;
        let (pos, total, _, _) = *records
            .iter()
            .find(|r| r.3 == loc && r.2 & 0x08 == 0)
            .ok_or_else(|| Error::unsupported("a name that is not in its folder"))?;
        let mut rec = data
            .get(pos..pos.saturating_add(total))
            .ok_or_else(|| Error::unsupported("a name record"))?
            .to_vec();
        // Mark deleted; the tag keeps its location.
        let at_loc = le32(&rec, 12).unwrap_or(0);
        if let Some(f) = rec.get_mut(18) {
            *f |= 0x04;
        }
        tag::seal(&mut rec, at_loc);
        let links = if is_dir {
            parent_entry.links.saturating_sub(1)
        } else {
            parent_entry.links
        };
        self.replace_record(parent, &parent_entry, pos, &rec, is_dir.then_some(links))?;
        Self::note_deleted(state, parent, total);
        self.target.flush()?;
        // The last name is gone: the blocks go back.
        let held = self.blocks_of(&entry)?;
        self.give_back(state, &held);
        state.parents.remove(&loc);
        if is_dir {
            state.folders = state.folders.saturating_sub(1);
        } else {
            state.files = state.files.saturating_sub(1);
        }
        self.finish(state)
    }

    /// A cut folder move leaves the folder under two names (the new one is
    /// written first, the old one deleted last). A folder may have only one:
    /// the name in the folder its own `..` points at stays (that is the
    /// state the cut reached), the others are marked deleted. Two names in
    /// one folder (a cut rename in place): the first stays. Counts and the
    /// parent map in `scan` follow.
    pub(super) fn drop_second_folder_names(&self, scan: &mut super::scan::Scan) -> Result<()> {
        let doubles: Vec<(Loc, Vec<Loc>)> = scan
            .dir_names
            .iter()
            .filter(|(_, folders)| folders.len() > 1)
            .map(|(dir, folders)| (*dir, folders.clone()))
            .collect();
        for (dir, folders) in doubles {
            let at = scan.dotdot.get(&dir).copied();
            let kept = at
                .filter(|a| folders.contains(a))
                .or_else(|| folders.first().copied())
                .ok_or_else(|| Error::unsupported("a folder with no name"))?;
            let mut distinct: Vec<Loc> = Vec::new();
            for f in &folders {
                if !distinct.contains(f) {
                    distinct.push(*f);
                }
            }
            for folder in distinct {
                let entry = self.fs.inner.entry(folder)?;
                let (data, records) = self.folder_records(&entry)?;
                let skip = usize::from(folder == kept);
                let names: Vec<Record> = records
                    .iter()
                    .filter(|r| r.3 == dir && r.2 & 0x08 == 0)
                    .copied()
                    .collect();
                for (pos, total, _, _) in names.into_iter().skip(skip) {
                    let mut rec = data
                        .get(pos..pos.saturating_add(total))
                        .ok_or_else(|| Error::unsupported("a name record"))?
                        .to_vec();
                    let at_loc = le32(&rec, 12).unwrap_or(0);
                    if let Some(f) = rec.get_mut(18) {
                        *f |= 0x04;
                    }
                    tag::seal(&mut rec, at_loc);
                    self.replace_record(folder, &entry, pos, &rec, None)?;
                    if let Some((_, found)) = scan.links.get_mut(&dir) {
                        *found = found.saturating_sub(1);
                    }
                }
            }
            scan.parents.insert(dir, kept);
        }
        self.target.flush()
    }

    /// A cut rename or move of a file leaves it under both names with its
    /// stored link count still 1 (this writer never gives a file a second
    /// name, and refuses to write a closed volume whose counts do not add
    /// up). One name stays: the first walked (the old one, when both are in
    /// one folder), unless that is the name about to be removed.
    pub(super) fn drop_second_file_names(
        &self,
        state: &mut State,
        scan: &mut super::scan::Scan,
    ) -> Result<()> {
        let doubles: Vec<(Loc, Vec<Loc>)> = scan
            .file_names
            .iter()
            .filter(|(file, _)| scan.links.get(file).is_some_and(|&(stored, _)| stored == 1))
            .map(|(file, folders)| (*file, folders.clone()))
            .collect();
        for (file, mut folders) in doubles {
            let mut seen = Vec::new();
            folders.retain(|f| {
                let new = !seen.contains(f);
                seen.push(*f);
                new
            });
            // (folder, position, length, name) of every live name.
            let mut names = Vec::new();
            for folder in folders {
                let entry = self.fs.inner.entry(folder)?;
                let (data, records) = self.folder_records(&entry)?;
                for &(pos, total, flags, target) in &records {
                    if target == file && flags & 0x08 == 0 {
                        names.push((folder, pos, total, Self::record_name(&data, pos)));
                    }
                }
            }
            let doomed = |folder: Loc, name: &str| {
                state
                    .doomed
                    .as_ref()
                    .is_some_and(|(f, n)| *f == folder && n == name)
            };
            let Some(keep) = names
                .iter()
                .position(|(folder, _, _, name)| !doomed(*folder, name))
                .or_else(|| (!names.is_empty()).then_some(0))
            else {
                continue;
            };
            for (i, (folder, pos, total, name)) in names.iter().enumerate() {
                if i == keep {
                    scan.parents.insert(file, *folder);
                    continue;
                }
                // Read again: a rewrite of an embedded folder changes it.
                let entry = self.fs.inner.entry(*folder)?;
                let (data, _) = self.folder_records(&entry)?;
                let mut rec = data
                    .get(*pos..pos.saturating_add(*total))
                    .ok_or_else(|| Error::unsupported("a name record"))?
                    .to_vec();
                let at_loc = le32(&rec, 12).unwrap_or(0);
                if let Some(f) = rec.get_mut(18) {
                    *f |= 0x04;
                }
                tag::seal(&mut rec, at_loc);
                self.replace_record(*folder, &entry, *pos, &rec, None)?;
                if doomed(*folder, name) || !state.dropped.contains_key(&file) {
                    state.dropped.insert(file, (*folder, name.clone()));
                }
                if let Some((_, found)) = scan.links.get_mut(&file) {
                    *found = found.saturating_sub(1);
                }
                scan.files = scan.files.saturating_sub(1);
            }
        }
        self.target.flush()
    }

    /// The name in the record at `pos` of a folder's data.
    fn record_name(data: &[u8], pos: usize) -> String {
        let l_iu = usize::from(le16(data, pos.saturating_add(36)).unwrap_or(0));
        let at = pos.saturating_add(38).saturating_add(l_iu);
        let l_fi = usize::from(data.get(pos.saturating_add(19)).copied().unwrap_or(0));
        crate::osta(data.get(at..at.saturating_add(l_fi)).unwrap_or(&[]))
    }

    fn remove_name_body(&self, parent: NodeId, name: &str) -> Result<()> {
        let from = self.folder_loc(parent)?;
        let node = self
            .fs
            .lookup(parent, name)?
            .ok_or(Error::NotFound { node: parent.0 })?;
        let loc =
            Loc::from_node(node).ok_or_else(|| Error::unsupported("a node of another volume"))?;
        let mut guard = self.state();
        let state = &mut *guard;
        // The link count is read after `begin`: a cut rename leaves a file
        // under two names with its stored count still 1, of which the replay
        // in `begin` takes one away, never `name` if it can help it.
        state.doomed = Some((from, name.to_owned()));
        let begun = self.begin(state);
        state.doomed = None;
        begun?;
        // Without this, removing the name the replay already dropped (or the
        // one it kept, chosen from a listing that showed both) would remove
        // the file: the lookup above and the check below match other names.
        if let Some((folder, gone)) = state.dropped.remove(&loc) {
            self.finish(state)?;
            return if folder == from && gone == name {
                Ok(())
            } else {
                Err(Error::unsupported(
                    "a rename cut short left this file with two names and one has been taken away: open the folder again before removing it",
                ))
            };
        }
        let entry = self.fs.inner.entry(loc)?;
        if entry.kind == NodeKind::Directory || entry.links <= 1 {
            drop(guard);
            return self.remove_body(node);
        }
        // A file with several names: only this record goes.
        self.require_live(state, from)?;
        let folder = self.fs.inner.entry(from)?;
        let (data, records) = self.folder_records(&folder)?;
        let wanted = Self::cs0(name);
        let named = |r: &&Record| {
            let l_iu = usize::from(le16(&data, r.0.saturating_add(36)).unwrap_or(0));
            let at = r.0.saturating_add(38).saturating_add(l_iu);
            let l_fi = usize::from(data.get(r.0.saturating_add(19)).copied().unwrap_or(0));
            data.get(at..at.saturating_add(l_fi)) == Some(wanted.as_slice())
        };
        let here: Vec<&Record> = records
            .iter()
            .filter(|r| r.3 == loc && r.2 & 0x08 == 0)
            .collect();
        // By its stored name; a single record of the item in the folder is
        // the name even when the stored spelling differs (a case-insensitive
        // lookup); with several, a miss is a refusal, not a guess.
        let found = here.iter().copied().find(named).or_else(|| match here[..] {
            [only] => Some(only),
            _ => None,
        });
        let &(pos, total, _, _) =
            found.ok_or_else(|| Error::unsupported("a name that is not in its folder"))?;
        let mut rec = data
            .get(pos..pos.saturating_add(total))
            .ok_or_else(|| Error::unsupported("a name record"))?
            .to_vec();
        let at_loc = le32(&rec, 12).unwrap_or(0);
        if let Some(f) = rec.get_mut(18) {
            *f |= 0x04;
        }
        tag::seal(&mut rec, at_loc);
        // The name goes first (the commit), then the count: a cut between them
        // leaves a count one too high, which the replay at the next write puts right.
        self.replace_record(from, &folder, pos, &rec, None)?;
        Self::note_deleted(state, from, total);
        self.target.flush()?;
        self.set_link_count(loc, entry.links.saturating_sub(1))?;
        state.files = state.files.saturating_sub(1);
        let result = self.finish(state);
        // Which folder names the item now is not tracked per name: the next
        // write looks the whole volume over again.
        state.scanned = false;
        result
    }

    /// An item nothing names any more (removed, or never in this volume) is
    /// not worked on: its blocks are free, and a write into it would leak.
    fn require_live(&self, state: &State, loc: Loc) -> Result<()> {
        if loc == self.fs.root || state.parents.contains_key(&loc) {
            Ok(())
        } else {
            Err(Error::unsupported(
                "an item that is not in the volume any more",
            ))
        }
    }

    pub(super) fn do_rename(&self, node: NodeId, new_parent: NodeId, name: &str) -> Result<()> {
        let result = self.rename_body(node, new_parent, name);
        self.settle(result)
    }

    /// Rename and move. The new name is written first (the commit), a moved
    /// folder's `..` is pointed at its new parent, then the old name is marked
    /// deleted. A cut between the first and the last leaves the item under
    /// both names, of which the replay at the next write keeps one.
    fn rename_body(&self, node: NodeId, new_parent: NodeId, name: &str) -> Result<()> {
        let loc =
            Loc::from_node(node).ok_or_else(|| Error::unsupported("a node of another volume"))?;
        Self::valid_name(name)?;
        let to = self.folder_loc(new_parent)?;
        // A name another item holds is refused; the item's own under another
        // case is not (the lookup ignores case, so it finds the item itself).
        let want = fold_name(name);
        let mut walker = self.fs.folder(to.node())?;
        while let Some(fid) = walker.next_fid()? {
            if fid.loc != loc && fold_name(&fid.name) == want {
                return Err(Error::AlreadyExists {
                    name: name.to_owned(),
                });
            }
        }
        let mut guard = self.state();
        let state = &mut *guard;
        self.begin(state)?;
        if loc == self.fs.root {
            return Err(Error::unsupported("the root folder cannot be renamed"));
        }
        state.dropped.remove(&loc);
        self.require_live(state, to)?;
        let inner = &self.fs.inner;
        let entry = inner.entry(loc)?;
        let is_dir = entry.kind == NodeKind::Directory;
        // A folder's count is its name plus its subfolders'; only a file's
        // says how many names it has.
        if !is_dir && entry.links > 1 {
            return Err(Error::unsupported(
                "a file with several names: rename is by name, which this does not do yet",
            ));
        }
        let from = *state
            .parents
            .get(&loc)
            .ok_or_else(|| Error::unsupported("an entry no folder names"))?;
        if is_dir {
            // Not into itself or below itself.
            let mut at = to;
            for _ in 0..4096 {
                if at == loc {
                    return Err(Error::unsupported("a folder cannot move into itself"));
                }
                match state.parents.get(&at) {
                    Some(&up) => at = up,
                    None => break,
                }
            }
        }
        let moved_dir = is_dir && from != to;
        // The old name must be deletable before the new one is written.
        {
            let old_folder = inner.entry(from)?;
            let (_, records) = self.folder_records(&old_folder)?;
            let &(pos, _, _, _) = records
                .iter()
                .find(|r| r.3 == loc && r.2 & 0x08 == 0)
                .ok_or_else(|| Error::unsupported("a name that is not in its folder"))?;
            self.record_disk(&old_folder, pos)?;
        }
        let template = self.template()?;
        let fid = self.build_fid(
            &template,
            &Self::cs0(name),
            if is_dir { 0x02 } else { 0 },
            loc,
            u32::try_from(entry.unique & 0xFFFF_FFFF).unwrap_or(0),
            0,
        );
        let to_links = inner.entry(to)?.links;
        let to_links = if moved_dir {
            to_links.saturating_add(1)
        } else {
            to_links
        };
        self.append_fid(state, to, fid, to_links)?;
        if moved_dir {
            // The folder's `..` names its new parent.
            let (data, records) = self.folder_records(&entry)?;
            if let Some(&(pos, total, _, _)) = records.iter().find(|r| r.2 & 0x08 != 0) {
                let mut rec = data
                    .get(pos..pos.saturating_add(total))
                    .ok_or_else(|| Error::unsupported("a name record"))?
                    .to_vec();
                put(&mut rec, 24, &to.block.to_le_bytes());
                put(&mut rec, 28, &to.part.to_le_bytes());
                let at_loc = le32(&rec, 12).unwrap_or(0);
                tag::seal(&mut rec, at_loc);
                self.replace_record(loc, &entry, pos, &rec, None)?;
                self.target.flush()?;
            }
        }
        // The old name goes: the first record of the old folder that names it
        // (the new one, if the folder is the same, was appended after it).
        let old_folder = inner.entry(from)?;
        let (data, records) = self.folder_records(&old_folder)?;
        let &(pos, total, _, _) = records
            .iter()
            .find(|r| r.3 == loc && r.2 & 0x08 == 0)
            .ok_or_else(|| Error::unsupported("a name that is not in its folder"))?;
        let mut rec = data
            .get(pos..pos.saturating_add(total))
            .ok_or_else(|| Error::unsupported("a name record"))?
            .to_vec();
        let at_loc = le32(&rec, 12).unwrap_or(0);
        if let Some(f) = rec.get_mut(18) {
            *f |= 0x04;
        }
        tag::seal(&mut rec, at_loc);
        let from_links = moved_dir.then(|| old_folder.links.saturating_sub(1));
        self.replace_record(from, &old_folder, pos, &rec, from_links)?;
        Self::note_deleted(state, from, total);
        self.target.flush()?;
        state.parents.insert(loc, to);
        self.finish(state)
    }

    fn overwrite_body(
        &self,
        node: NodeId,
        data: &mut dyn Read,
        len: u64,
        times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<()> {
        let loc =
            Loc::from_node(node).ok_or_else(|| Error::unsupported("a node of another volume"))?;
        let mut guard = self.state();
        let state = &mut *guard;
        self.begin(state)?;
        self.require_live(state, loc)?;
        let entry = self.fs.inner.entry(loc)?;
        if entry.kind != NodeKind::File {
            return Err(Error::unsupported("only a file's data is replaced"));
        }
        let (data_part, _) = self.homes(state)?;
        let bs = self.bs();
        let header = if entry.extended { 216u64 } else { 176 };
        let embed = header
            .saturating_add(u64::from(entry.ea_len))
            .saturating_add(len)
            <= self.tss().min(usize::try_from(bs).unwrap_or(512)) as u64;
        let (runs, form, area) = if embed {
            let mut inline = vec![0u8; usize::try_from(len).unwrap_or(0)];
            data.read_exact(&mut inline)
                .map_err(|e| Error::io(IoContext::Read { offset: 0, len }, e))?;
            (Vec::new(), AdForm::Embedded, inline)
        } else {
            let long = data_part != loc.part;
            // The entry stays where it is: its own header and extended
            // attributes decide how many descriptors it holds.
            let room = self.max_ads_at(loc, long)?;
            let runs = self.alloc_runs(state, data_part, len.div_ceil(bs), room, 0)?;
            let (form, area) = self.encode_ads(loc.part, &runs, len);
            (runs, form, area)
        };
        self.flush_space(state)?;
        if !runs.is_empty()
            && let Err(e) = self.stream_into(&runs, data, len, progress)
        {
            self.give_back(state, &runs);
            if !matches!(e, Error::Cancelled) {
                state.poisoned = true;
            }
            self.flush_space(state)?;
            return Err(e);
        }
        let old = self.blocks_of(&entry)?;
        let lbr = runs.iter().map(|r| u64::from(r.blocks)).sum();
        let swap = self.rewrite_entry(
            loc,
            &Edit {
                content: Some((form, area)),
                size: Some(len),
                lbr: Some(lbr),
                modified: Some(super::mount::timestamp_of(times.modified)),
                created: times.created.map(|t| super::mount::timestamp_of(Some(t))),
                ..Edit::default()
            },
        );
        if let Err(e) = swap {
            if matches!(e, Error::Unsupported(_)) {
                // Refused before the entry was written: the new blocks go back
                // and the file is as it was.
                self.give_back(state, &runs);
                self.flush_space(state)?;
            } else {
                state.poisoned = true;
            }
            return Err(e);
        }
        self.target.flush()?;
        // Only the old data blocks are given up: the entry stays.
        self.give_back(state, old.get(1..).unwrap_or(&[]));
        self.finish(state)
    }
}
