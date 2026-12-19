// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Walks the whole tree and counts what refers to what: the basis of
//! `check` and of the replay after a cut.

use std::collections::{HashMap, HashSet};

use atlas_fs_core::error::Result;
use atlas_fs_core::fs::NodeKind;

use crate::{
    AdForm, Entry, Inner, Loc, MAX_CONTINUATIONS, MAX_EXTENTS, PartMap, TAG_AED, TAG_FID, le16,
    le32, verify_tag,
};

/// Most entries one scan looks at.
const MAX_ENTRIES: usize = 1 << 24;
/// Largest folder scanned.
const MAX_FOLDER: u64 = 128 << 20;

/// One bit per block of a partition: referenced or not.
pub(super) struct Marks {
    sets: Vec<(u16, Vec<u8>, u32)>,
}

impl Marks {
    pub(super) fn new(parts: &[(u16, u32)]) -> Self {
        Self {
            sets: parts
                .iter()
                .map(|&(p, bits)| {
                    let len = usize::try_from(bits.div_ceil(8)).unwrap_or(0);
                    (p, vec![0u8; len], bits)
                })
                .collect(),
        }
    }

    /// Marks `count` blocks from `block`; false when any lies outside.
    pub(super) fn mark(&mut self, part: u16, block: u32, count: u64) -> bool {
        let Some((_, bytes, bits)) = self.sets.iter_mut().find(|s| s.0 == part) else {
            return false;
        };
        let end = u64::from(block).saturating_add(count);
        let mut ok = end <= u64::from(*bits);
        let last = end.min(u64::from(*bits));
        let mut b = u64::from(block);
        while b < last {
            if let Some(byte) = usize::try_from(b / 8).ok().and_then(|i| bytes.get_mut(i)) {
                *byte |= 1 << (b % 8);
            } else {
                ok = false;
            }
            b = b.saturating_add(1);
        }
        ok
    }

    /// Marks `count` blocks from `block` for one owner; the first block that
    /// already had one, if any. Stops there and at the partition's end, so a
    /// whole walk costs no more than the partition and its extents.
    pub(super) fn claim(&mut self, part: u16, block: u32, count: u64) -> Option<u32> {
        let (_, bytes, bits) = self.sets.iter_mut().find(|s| s.0 == part)?;
        let last = u64::from(block).saturating_add(count).min(u64::from(*bits));
        for b in u64::from(block)..last {
            let byte = bytes.get_mut(usize::try_from(b / 8).ok()?)?;
            let bit = 1u8 << (b % 8);
            if *byte & bit != 0 {
                return u32::try_from(b).ok();
            }
            *byte |= bit;
        }
        None
    }

    pub(super) fn is_marked(&self, part: u16, block: u32) -> bool {
        self.sets
            .iter()
            .find(|s| s.0 == part)
            .and_then(|(_, bytes, bits)| {
                if block >= *bits {
                    return None;
                }
                let byte = bytes.get(usize::try_from(block / 8).ok()?)?;
                Some(byte & (1 << (block % 8)) != 0)
            })
            .unwrap_or(false)
    }
}

/// The damage of a block with two owners; `loc` is the one met second.
fn shared(block: u32, loc: Loc) -> String {
    format!(
        "block {block} belongs to two files (one is the entry at block {})",
        loc.block
    )
}

/// What the walk found.
pub(super) struct Scan {
    pub files: u32,
    /// The entries that are not folders: the file count is of names, not of
    /// entries (a file with two names counts twice, as chkdsk counts).
    pub file_entries: Vec<Loc>,
    pub folders: u32,
    pub max_unique: u64,
    /// Every non-zero unique ID of a live entry.
    pub uniques: Vec<u64>,
    pub marks: Marks,
    /// Per file entry: (link count stored, names found).
    pub links: HashMap<Loc, (u16, u32)>,
    /// The folder that holds each named entry (the last name seen).
    pub parents: HashMap<Loc, Loc>,
    /// Every live name of a folder entry, as the folder that holds it, in the
    /// order walked (a folder has one name; a second one is what a cut
    /// move leaves).
    pub dir_names: HashMap<Loc, Vec<Loc>>,
    /// The folders that hold the names of an entry that is not a folder and
    /// has more than one, in the order walked (one that holds two is listed
    /// twice).
    pub file_names: HashMap<Loc, Vec<Loc>>,
    /// Where each folder's own `..` points.
    pub dotdot: HashMap<Loc, Loc>,
    /// Damage found while walking, one line each.
    pub damage: Vec<String>,
    /// Something was met that the writer does not account for (so the
    /// replay must not free anything).
    pub unsure: Option<String>,
    pub checked: u64,
}

/// Extents as (partition, block, bytes), and the continuation descriptors' blocks.
pub(super) type ExtentList = (Vec<(u16, u32, u64)>, Vec<Loc>);

/// The extents of `entry`: (partition, block, bytes) of each recorded or
/// allocated extent, and the blocks of its continuation descriptors.
pub(super) fn extents(inner: &Inner, entry: &Entry) -> Result<ExtentList> {
    let mut out = Vec::new();
    let mut aeds = Vec::new();
    if entry.form == AdForm::Embedded {
        return Ok((out, aeds));
    }
    let step = if entry.form == AdForm::Long { 16 } else { 8 };
    let mut area = entry.area.clone();
    loop {
        let mut next: Option<(Loc, u64)> = None;
        for ad in area.chunks_exact(step) {
            let raw = le32(ad, 0).unwrap_or(0);
            let kind = raw >> 30;
            let len = u64::from(raw & 0x3FFF_FFFF);
            let loc = if entry.form == AdForm::Long {
                Loc::long(ad, 0)
            } else {
                le32(ad, 4).map(|block| Loc {
                    part: inner.short_ad_part(entry),
                    block,
                })
            };
            let Some(loc) = loc else { continue };
            if kind == 3 {
                next = Some((loc, len));
                break;
            }
            if len > 0 && kind < 2 {
                out.push((loc.part, loc.block, len));
            }
            if out.len() > MAX_EXTENTS {
                return Ok((out, aeds));
            }
        }
        let Some((loc, len)) = next else {
            return Ok((out, aeds));
        };
        if aeds.len() > MAX_CONTINUATIONS {
            return Ok((out, aeds));
        }
        aeds.push(loc);
        let buf = inner.read_at_loc(loc, len.clamp(24, 1 << 20))?;
        if verify_tag(&buf, Some(loc.block)) != Some(TAG_AED) {
            return Ok((out, aeds));
        }
        let l_ad = usize::try_from(le32(&buf, 20).unwrap_or(0)).unwrap_or(usize::MAX);
        area = buf
            .get(24..24usize.saturating_add(l_ad))
            .unwrap_or(&[])
            .to_vec();
    }
}

impl Scan {
    /// Walks the tree from `root`. `parts` lists each partition with a
    /// bitmap (reference number, blocks); `fixed` the blocks the volume's
    /// own structures hold: (partition, block, blocks).
    pub(super) fn run(
        inner: &Inner,
        root: Loc,
        parts: &[(u16, u32)],
        fixed: &[(u16, u32, u64)],
    ) -> Self {
        let mut scan = Self {
            files: 0,
            file_entries: Vec::new(),
            folders: 0,
            max_unique: 0,
            uniques: Vec::new(),
            marks: Marks::new(parts),
            links: HashMap::new(),
            parents: HashMap::new(),
            dir_names: HashMap::new(),
            file_names: HashMap::new(),
            dotdot: HashMap::new(),
            damage: Vec::new(),
            unsure: None,
            checked: 0,
        };
        // Who owns each block: a second owner means writing one of the two
        // would ruin the other.
        let mut owned = Marks::new(parts);
        for &(p, b, n) in fixed {
            owned.claim(p, b, n);
            if !scan.marks.mark(p, b, n) {
                scan.damage.push(format!(
                    "a volume structure lies outside its partition (block {b})"
                ));
            }
        }
        let bs = inner.bs;
        let mut seen: HashSet<Loc> = HashSet::new();
        let mut todo = vec![root];
        seen.insert(root);
        while let Some(loc) = todo.pop() {
            scan.checked = scan.checked.saturating_add(1);
            if scan.checked > MAX_ENTRIES as u64 {
                scan.unsure = Some("more entries than a scan looks at".into());
                break;
            }
            let entry = match inner.entry(loc) {
                Ok(e) => e,
                Err(e) => {
                    scan.damage
                        .push(format!("file entry at block {}: {e}", loc.block));
                    continue;
                }
            };
            scan.max_unique = scan.max_unique.max(entry.unique);
            if entry.unique != 0 {
                scan.uniques.push(entry.unique);
            }
            if entry.side_icb {
                scan.unsure = Some(format!(
                    "the entry at block {} has extended attributes or streams of its own",
                    loc.block
                ));
            }
            if entry.strategy != 4 {
                scan.unsure = Some(format!(
                    "the entry at block {} uses ICB strategy {}",
                    loc.block, entry.strategy
                ));
            }
            // Extended attributes kept inside the entry (Windows 1.02 writes 56
            // bytes of them on every entry) take no blocks of their own, and an
            // edit of the entry keeps them: only a side ICB would hide blocks.
            scan.links.entry(loc).or_insert((entry.links, 0)).0 = entry.links;
            if entry.kind == NodeKind::Directory {
                scan.folders = scan.folders.saturating_add(1);
            } else {
                scan.file_entries.push(loc);
            }
            scan.marks.mark(loc.part, loc.block, 1);
            if let Some(at) = owned.claim(loc.part, loc.block, 1) {
                scan.damage.push(shared(at, loc));
            }
            match extents(inner, &entry) {
                Ok((list, aeds)) => {
                    for (p, b, len) in list {
                        let blocks = len.div_ceil(bs.max(1));
                        if let Some(at) = owned.claim(p, b, blocks) {
                            scan.damage.push(shared(at, loc));
                        }
                        if !scan.marks.mark(p, b, blocks) {
                            scan.damage.push(format!(
                                "the entry at block {} has an extent outside its partition",
                                loc.block
                            ));
                        }
                    }
                    for a in aeds {
                        if let Some(at) = owned.claim(a.part, a.block, 1) {
                            scan.damage.push(shared(at, loc));
                        }
                        scan.marks.mark(a.part, a.block, 1);
                    }
                }
                Err(e) => scan
                    .damage
                    .push(format!("extents of the entry at block {}: {e}", loc.block)),
            }
            if entry.kind != NodeKind::Directory {
                continue;
            }
            if entry.size > MAX_FOLDER {
                scan.unsure = Some("a folder larger than a scan reads".into());
                continue;
            }
            let data = match inner.content(&entry).and_then(|src| {
                let mut buf = vec![0u8; usize::try_from(src.len()).unwrap_or(0)];
                src.read_at(0, &mut buf)?;
                Ok(buf)
            }) {
                Ok(d) => d,
                Err(e) => {
                    scan.damage
                        .push(format!("folder at block {}: {e}", loc.block));
                    continue;
                }
            };
            scan.walk_folder(&data, loc, &mut seen, &mut todo);
        }
        let names: u32 = scan
            .file_entries
            .iter()
            .map(|loc| scan.links.get(loc).map_or(0, |l| l.1))
            .fold(0u32, u32::saturating_add);
        scan.files = names;
        scan
    }

    fn walk_folder(
        &mut self,
        data: &[u8],
        folder: Loc,
        seen: &mut HashSet<Loc>,
        todo: &mut Vec<Loc>,
    ) {
        let mut pos = 0usize;
        while pos.saturating_add(38) <= data.len() {
            let Some(head) = data.get(pos..pos.saturating_add(38)) else {
                break;
            };
            let l_fi = usize::from(head.get(19).copied().unwrap_or(0));
            let l_iu = usize::from(le16(head, 36).unwrap_or(0));
            let total = 38usize
                .saturating_add(l_iu)
                .saturating_add(l_fi)
                .saturating_add(3)
                & !3;
            let Some(rec) = data.get(pos..pos.saturating_add(total)) else {
                self.damage.push(format!(
                    "folder at block {}: a name record runs past the folder's end",
                    folder.block
                ));
                return;
            };
            if verify_tag(rec, None) != Some(TAG_FID) {
                self.damage.push(format!(
                    "folder at block {}: a bad name record at byte {pos}",
                    folder.block
                ));
                return;
            }
            pos = pos.saturating_add(total);
            let flags = rec.get(18).copied().unwrap_or(0);
            if flags & 0x04 != 0 {
                continue; // deleted
            }
            let Some(target) = Loc::long(rec, 20) else {
                continue;
            };
            let found = &mut self.links.entry(target).or_insert((0, 0)).1;
            *found = found.saturating_add(1);
            if flags & 0x08 == 0 {
                let before = self.parents.insert(target, folder);
                if flags & 0x02 != 0 {
                    self.dir_names.entry(target).or_default().push(folder);
                } else if let Some(first) = before {
                    self.file_names
                        .entry(target)
                        .or_insert_with(|| vec![first])
                        .push(folder);
                }
            } else {
                self.dotdot.insert(folder, target);
            }
            if flags & 0x08 == 0 && seen.insert(target) {
                todo.push(target);
            }
        }
    }
}

impl Inner {
    /// The partition bits to compare: the reference numbers that have
    /// space bitmaps are the physical partition and the metadata partition.
    pub(super) fn is_metadata(&self, part: u16) -> bool {
        matches!(
            self.maps.get(usize::from(part)),
            Some(PartMap::Metadata { .. })
        )
    }
}
