// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Appending to a write-once volume (UDF 2.00 and later, a VAT).
//!
//! Nothing on a write-once disc changes in place. A change list is recorded
//! on a [`UdfAppend`], and [`UdfAppend::plan`] turns it into one
//! [`AppendPlan`]: new data, new and changed entries and folders appended
//! from the disc's next writable address, then a **new VAT and its entry as
//! the last sector**. The VAT is the commit point: a cut before it leaves the
//! disc opening at the old VAT (the reader searches back from the last
//! recorded sector for the last whole one).
//!
//! Descriptors in the virtual partition name each other by **virtual** block
//! (measured with the kernel, design notes of X7 session 1). A file entry
//! that changes is written again at a new physical place and only its VAT
//! entry moves: the folder that names it is untouched. A folder whose list of
//! names changes is written again, whole, the same way. Space the old copies
//! held stays used, as on any write-once disc.
//!
//! Not yet: the 1.50 VAT form, overwrite, rename, remove, and a new volume
//! for a blank disc (X7, later sessions).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::fs::{CheckReport, NewTimes, NodeId, ProblemKind};
use atlas_fs_core::io::block::BlockSource;

use super::mount::{timestamp_now, timestamp_of};
use super::ops::put;
use super::plan::{AppendPlan, PlanItem};
use super::scan::Scan;
use super::tag;
use crate::{
    AdForm, Entry, Loc, PartMap, TAG_EFE, TAG_FE, TAG_FID, Udf, VAT_HEADER, le16, mount_with,
};

/// The longest extent of one allocation descriptor, in bytes (30 bits).
const MAX_EXTENT: u64 = 0x3FFF_FFFF;
/// The longest folder this appends to.
const MAX_FOLDER: u64 = 64 << 20;
/// Most entries one plan adds.
const MAX_STAGED: usize = 1 << 22;

/// A file added to the plan. Its data goes in the physical partition (long
/// allocation descriptors); only its entry is in the virtual one.
struct NewFile {
    /// Virtual block of its entry.
    virt: u32,
    /// Blocks of data (0 for an empty or embedded file).
    count: u32,
    source: Arc<dyn BlockSource>,
    len: u64,
    unique: u64,
    times: NewTimes,
}

/// A folder whose names change (or that is new).
struct Dir {
    virt: u32,
    /// The entry as it is on the disc, `None` for a new folder.
    old: Option<(Entry, Vec<u8>)>,
    /// The name records, unsealed: kept as they are, new ones at the end.
    data: Vec<u8>,
    /// Names in the folder (read once, when the folder is loaded).
    names: HashSet<String>,
    /// Virtual blocks the old content held, reused by the new content.
    old_blocks: Vec<u32>,
    links: u16,
    unique: u64,
    times: NewTimes,
}

/// A write-once volume mounted for appending.
pub struct UdfAppend {
    fs: Udf,
    vpart: u16,
    /// The physical partition's reference number, and its blocks.
    under: u16,
    part_blocks: u64,
    bs: u64,
    /// Sector of the physical partition's first block.
    part_start: u64,
    table: Vec<u32>,
    header: Vec<u8>,
    previous_vat: u32,
    first_sector: u64,
    end_sector: u64,
    unique: u64,
    files: u32,
    folders: u32,
    extended: bool,
    template: Vec<u8>,
    new_files: Vec<NewFile>,
    dirs: BTreeMap<u32, Dir>,
}

/// Opens the volume on `source` for appending: `last_recorded` is the last
/// sector the disc has written (the VAT's entry is at or below it),
/// `next_writable` where the plan starts and `end` one past the last usable
/// sector.
pub fn mount_append(
    source: Arc<dyn BlockSource>,
    last_recorded: u64,
    next_writable: u64,
    end: u64,
) -> Result<UdfAppend> {
    let (fs, _facts) = mount_with(source, Some(last_recorded))?;
    let inner = &fs.inner;
    let found = inner.maps.iter().enumerate().find_map(|(i, m)| match m {
        PartMap::Virtual { under, vat } => Some((i, *under, vat.clone())),
        _ => None,
    });
    let Some((index, under, vat)) = found else {
        return Err(Error::unsupported("not a write-once (VAT) volume"));
    };
    let vpart = u16::try_from(index).map_err(|_| Error::unsupported("partition maps"))?;
    if vat.old {
        return Err(Error::unsupported(
            "appending to a UDF 1.50 virtual allocation table",
        ));
    }
    let Some(&PartMap::Physical {
        start,
        len: part_len,
    }) = inner.maps.get(usize::from(under))
    else {
        return Err(Error::unsupported(
            "a virtual partition over something but a physical one",
        ));
    };
    let bs = inner.bs;
    if bs == 0 || !start.is_multiple_of(bs) || next_writable <= last_recorded {
        return Err(Error::unsupported("an append position before the VAT"));
    }
    let part_start = start.checked_div(bs).unwrap_or(0);
    if next_writable < part_start {
        return Err(Error::unsupported(
            "an append position before the partition",
        ));
    }
    let part_blocks = part_len.checked_div(bs).unwrap_or(0);
    let root = inner.entry(fs.root)?;
    let template = inner.read_at_loc(fs.root, bs)?;
    let parts = [
        (vpart, u32::try_from(vat.table.len()).unwrap_or(u32::MAX)),
        (under, u32::try_from(part_blocks).unwrap_or(u32::MAX)),
    ];
    let scan = Scan::run(inner, fs.root, &parts, &[]);
    if let Some(first) = scan.damage.first() {
        return Err(Error::unsupported(format!(
            "the volume is damaged: {first}"
        )));
    }
    let previous_vat = vat.icb;
    Ok(UdfAppend {
        vpart,
        under,
        part_blocks,
        bs,
        part_start,
        table: vat.table,
        header: vat.header,
        previous_vat,
        first_sector: next_writable,
        end_sector: end,
        unique: scan.max_unique.saturating_add(1).max(16),
        files: scan.files,
        folders: scan.folders,
        extended: root.extended,
        template,
        new_files: Vec::new(),
        dirs: BTreeMap::new(),
        fs,
    })
}

/// Checks a write-once (VAT) volume as the disc holds it: `last_recorded`
/// is the last sector with data (the VAT's entry is at or below it).
///
/// What a write-once volume allows differs from a rewritable one: old copies
/// of entries and folders stay on the disc, unreferenced and unmarked, and
/// there is no bitmap. What is checked: the tree (`Scan`'s damage), the VAT
/// (every entry unmapped or inside the partition, every live virtual block
/// mapped, no physical block used twice by live entries or data, nothing
/// live past the VAT's own entry), the counts in its header against the
/// walk and the unique IDs.
pub fn check_append(source: Arc<dyn BlockSource>, last_recorded: u64) -> Result<CheckReport> {
    let (fs, _facts) = mount_with(source, Some(last_recorded))?;
    let inner = &fs.inner;
    let found = inner.maps.iter().enumerate().find_map(|(i, m)| match m {
        PartMap::Virtual { under, vat } => Some((i, *under, vat.clone())),
        _ => None,
    });
    let Some((index, under, vat)) = found else {
        return Err(Error::unsupported("not a write-once (VAT) volume"));
    };
    let vpart = u16::try_from(index).map_err(|_| Error::unsupported("partition maps"))?;
    let Some(&PartMap::Physical { len, .. }) = inner.maps.get(usize::from(under)) else {
        return Err(Error::unsupported(
            "a virtual partition over something but a physical one",
        ));
    };
    let bs = inner.bs.max(1);
    let part_blocks = len.checked_div(bs).unwrap_or(0);
    let table_len = u32::try_from(vat.table.len()).unwrap_or(u32::MAX);
    let parts = [
        (vpart, table_len),
        (under, u32::try_from(part_blocks).unwrap_or(u32::MAX)),
    ];
    let scan = Scan::run(inner, fs.root, &parts, &[]);
    let mut report = CheckReport {
        checked: scan.checked,
        ..CheckReport::default()
    };
    for m in &scan.damage {
        report.add(ProblemKind::Damage, m.clone());
    }
    let vat_block = u64::from(vat.icb);
    // The table.
    for (v, &p) in vat.table.iter().enumerate() {
        if p != u32::MAX && u64::from(p) >= part_blocks {
            report.add(
                ProblemKind::Damage,
                format!("virtual block {v} is mapped to block {p}, outside the partition"),
            );
        }
    }
    // Live virtual blocks: mapped, at or below the VAT's entry, used once.
    let mut used: HashSet<u32> = HashSet::new();
    for v in 0..table_len {
        if !scan.marks.is_marked(vpart, v) {
            continue;
        }
        let p = vat.table.get(v as usize).copied().unwrap_or(u32::MAX);
        if p == u32::MAX {
            report.add(
                ProblemKind::Damage,
                format!("virtual block {v} is in use but not mapped"),
            );
            continue;
        }
        if u64::from(p) > vat_block {
            report.add(
                ProblemKind::Damage,
                format!("virtual block {v} is mapped past the VAT's entry (block {p})"),
            );
        }
        if !used.insert(p) || scan.marks.is_marked(under, p) {
            report.add(
                ProblemKind::Damage,
                format!("block {p} is used twice (virtual block {v} and another)"),
            );
        }
    }
    // Data in the physical partition: at or below the VAT's entry.
    let mut at = u32::try_from(part_blocks.min(u64::from(u32::MAX))).unwrap_or(0);
    while at > 0 {
        at = at.saturating_sub(1);
        if scan.marks.is_marked(under, at) {
            if u64::from(at) > vat_block {
                report.add(
                    ProblemKind::Damage,
                    format!("data in block {at} lies past the VAT's entry"),
                );
            }
            break;
        }
    }
    // No two files share a data block.
    let mut owned = super::scan::Marks::new(&[(under, parts[1].1)]);
    for loc in &scan.file_entries {
        let Ok(entry) = inner.entry(*loc) else {
            continue;
        };
        let Ok((list, _)) = super::scan::extents(inner, &entry) else {
            continue;
        };
        for (part, block, extent_len) in list {
            if part != under {
                continue;
            }
            for i in 0..extent_len.div_ceil(bs) {
                let at = u32::try_from(u64::from(block).saturating_add(i)).unwrap_or(u32::MAX);
                if owned.is_marked(under, at) {
                    report.add(
                        ProblemKind::Damage,
                        format!(
                            "data block {at} belongs to two files (one is the entry at block {})",
                            loc.block
                        ),
                    );
                    break;
                }
                owned.mark(under, at, 1);
            }
        }
    }
    // The header's counts, and the unique IDs.
    if vat.header.len() >= VAT_HEADER {
        let files = crate::le32(&vat.header, 136).unwrap_or(0);
        let folders = crate::le32(&vat.header, 140).unwrap_or(0);
        if (files, folders) != (scan.files, scan.folders) {
            report.add(
                ProblemKind::Leftover,
                format!(
                    "the VAT counts {files} files and {folders} folders, {} and {} found",
                    scan.files, scan.folders
                ),
            );
        }
    }
    let mut ids = scan.uniques.clone();
    ids.sort_unstable();
    if ids.windows(2).any(|w| w.first() == w.get(1)) {
        report.add(ProblemKind::Damage, "two entries share a unique ID");
    }
    for (loc, (stored, found)) in &scan.links {
        if u32::from(*stored) != *found {
            report.add(
                ProblemKind::Leftover,
                format!(
                    "the entry at block {} says {stored} names, {found} found",
                    loc.block
                ),
            );
        }
    }
    Ok(report)
}

impl UdfAppend {
    /// The volume as it is on the disc (the change list is not in it).
    pub fn volume(&self) -> &Udf {
        &self.fs
    }

    fn virtual_loc(&self, node: NodeId) -> Result<Loc> {
        match Loc::from_node(node) {
            Some(loc) if loc.part == self.vpart => Ok(loc),
            _ => Err(Error::NotFound { node: node.0 }),
        }
    }

    /// A new virtual block, to be given its place by `plan`.
    fn new_virtual(&mut self, count: u32) -> Result<u32> {
        let first = u32::try_from(self.table.len()).map_err(|_| too_big())?;
        let total = self
            .table
            .len()
            .checked_add(usize::try_from(count).map_err(|_| too_big())?)
            .filter(|&n| n < MAX_STAGED.saturating_mul(64))
            .ok_or_else(too_big)?;
        self.table.resize(total, u32::MAX);
        Ok(first)
    }

    fn next_unique(&mut self) -> u64 {
        let id = self.unique;
        self.unique = self.unique.saturating_add(1);
        id
    }

    /// The folder `loc`, loaded for changes.
    fn dir(&mut self, loc: Loc) -> Result<&mut Dir> {
        if !self.dirs.contains_key(&loc.block) {
            let inner = &self.fs.inner;
            let entry = inner.entry(loc)?;
            if entry.kind != atlas_fs_core::fs::NodeKind::Directory {
                return Err(Error::NotADirectory { node: loc.node().0 });
            }
            if entry.size > MAX_FOLDER {
                return Err(Error::unsupported("a folder too large to append to"));
            }
            let mut data = vec![0u8; usize::try_from(entry.size).map_err(|_| too_big())?];
            inner.content(&entry)?.read_at(0, &mut data)?;
            let raw = inner.read_at_loc(loc, self.bs)?;
            let names = folder_names(&data);
            let mut old_blocks = Vec::new();
            if let Ok((list, _)) = super::scan::extents(inner, &entry) {
                for (part, block, len) in list {
                    if part == self.vpart {
                        for i in 0..len.div_ceil(self.bs.max(1)) {
                            let at = u64::from(block).saturating_add(i);
                            old_blocks.push(u32::try_from(at).map_err(|_| too_big())?);
                        }
                    }
                }
            }
            self.dirs.insert(
                loc.block,
                Dir {
                    virt: loc.block,
                    links: entry.links,
                    unique: entry.unique,
                    times: NewTimes::default(),
                    data,
                    names,
                    old_blocks,
                    old: Some((entry, raw)),
                },
            );
        }
        self.dirs
            .get_mut(&loc.block)
            .ok_or_else(|| Error::NotFound { node: loc.node().0 })
    }

    /// Loads `parent` and fails when it already holds `name`.
    fn check_new_name(&mut self, parent: Loc, name: &str) -> Result<()> {
        super::UdfWrite::valid_name(name)?;
        if self.dir(parent)?.names.contains(&fold(name)) {
            return Err(Error::AlreadyExists {
                name: name.to_owned(),
            });
        }
        Ok(())
    }

    fn fid(&self, name: &str, dir: bool, target: Loc, unique: u64) -> Vec<u8> {
        let cs0 = super::UdfWrite::cs0(name);
        record(
            &self.template,
            self.bs,
            &cs0,
            if dir { 0x02 } else { 0 },
            target,
            unique,
        )
    }

    /// A new folder in `parent`.
    pub fn create_dir(&mut self, parent: NodeId, name: &str, times: &NewTimes) -> Result<NodeId> {
        let parent = self.virtual_loc(parent)?;
        self.check_new_name(parent, name)?;
        let virt = self.new_virtual(1)?;
        let unique = self.next_unique();
        let loc = Loc {
            part: self.vpart,
            block: virt,
        };
        let up = record(&self.template, self.bs, &[], 0x0A, parent, 0);
        let fid = self.fid(name, true, loc, unique);
        self.dirs.insert(
            virt,
            Dir {
                virt,
                old: None,
                data: up,
                names: HashSet::new(),
                old_blocks: Vec::new(),
                links: 1,
                unique,
                times: *times,
            },
        );
        let p = self.dir(parent)?;
        p.data.extend_from_slice(&fid);
        p.links = p.links.saturating_add(1);
        p.names.insert(fold(name));
        self.folders = self.folders.saturating_add(1);
        Ok(loc.node())
    }

    /// A new file in `parent` with `len` bytes read from `source` when the
    /// plan is written (never before, never twice).
    pub fn create_file(
        &mut self,
        parent: NodeId,
        name: &str,
        source: Arc<dyn BlockSource>,
        len: u64,
        times: &NewTimes,
    ) -> Result<NodeId> {
        let parent = self.virtual_loc(parent)?;
        self.check_new_name(parent, name)?;
        if self.new_files.len() >= MAX_STAGED {
            return Err(too_big());
        }
        let virt = self.new_virtual(1)?;
        let area = usize::try_from(self.bs)
            .unwrap_or(2048)
            .saturating_sub(if self.extended { 216 } else { 176 });
        let embedded = len > 0 && len <= u64::try_from(area).unwrap_or(0);
        let count = if embedded || len == 0 {
            0
        } else {
            u32::try_from(len.div_ceil(self.bs)).map_err(|_| too_big())?
        };
        let unique = self.next_unique();
        let loc = Loc {
            part: self.vpart,
            block: virt,
        };
        let fid = self.fid(name, false, loc, unique);
        let p = self.dir(parent)?;
        p.data.extend_from_slice(&fid);
        p.names.insert(fold(name));
        self.new_files.push(NewFile {
            virt,
            count,
            source,
            len,
            unique,
            times: *times,
        });
        self.files = self.files.saturating_add(1);
        Ok(loc.node())
    }

    /// The plan for everything recorded. Fails, writing nothing, when it does
    /// not fit before the end of the disc.
    pub fn plan(mut self) -> Result<AppendPlan> {
        let bs = self.bs;
        let bsu = usize::try_from(bs).map_err(|_| too_big())?;
        let mut cursor = self.first_sector;
        let mut items: Vec<PlanItem> = Vec::new();
        let (part_start, part_blocks) = (self.part_start, self.part_blocks);
        let phys = move |sector: u64| -> Result<u32> {
            sector
                .checked_sub(part_start)
                .filter(|&b| b < part_blocks)
                .and_then(|b| u32::try_from(b).ok())
                .ok_or(Error::NoSpace {
                    needed: 0,
                    free: 0,
                    what: "write-once disc is full",
                })
        };
        let files = std::mem::take(&mut self.new_files);
        for f in &files {
            let mut at = 0u32;
            if f.count > 0 {
                at = phys(cursor)?;
                phys(cursor.saturating_add(u64::from(f.count).saturating_sub(1)))?;
                items.push(PlanItem::Source {
                    sector: cursor,
                    source: Arc::clone(&f.source),
                    offset: 0,
                    len: f.len,
                });
                cursor = cursor.saturating_add(u64::from(f.count));
            }
            let (form, area) = if f.count == 0 && f.len > 0 {
                let mut data = vec![0u8; usize::try_from(f.len).map_err(|_| too_big())?];
                f.source.read_at(0, &mut data)?;
                (AdForm::Embedded, data)
            } else {
                (
                    AdForm::Long,
                    long_extents(self.under, at, f.count, f.len, bs)?,
                )
            };
            let entry = entry_bytes(
                &self.template,
                bsu,
                self.extended,
                &Fields {
                    block: f.virt,
                    file_type: 5,
                    links: 1,
                    size: f.len,
                    lbr: u64::from(f.count),
                    unique: f.unique,
                    form,
                    area: &area,
                    times: &f.times,
                },
            )?;
            self.set_entry_slot(f.virt, cursor)?;
            items.push(PlanItem::Bytes {
                sector: cursor,
                data: entry,
            });
            cursor = cursor.saturating_add(1);
        }
        let dir_keys: Vec<u32> = self.dirs.keys().copied().collect();
        for key in dir_keys {
            let Some(mut d) = self.dirs.remove(&key) else {
                continue;
            };
            let header = if self.extended { 216usize } else { 176 };
            let ea = d
                .old
                .as_ref()
                .map_or(0, |(e, _)| usize::try_from(e.ea_len).unwrap_or(0));
            let embedded = header.saturating_add(ea).saturating_add(d.data.len()) <= bsu;
            let size = d.data.len() as u64;
            let reused = if embedded {
                0
            } else {
                usize::try_from(size.div_ceil(bs)).map_err(|_| too_big())?
            };
            // The virtual blocks the old content held are the new content's,
            // the rest are unmapped; more are added at the end of the table.
            let mut vblocks: Vec<u32> = d.old_blocks.iter().copied().take(reused).collect();
            for &b in d.old_blocks.iter().skip(reused) {
                if let Some(slot) = self.table.get_mut(usize::try_from(b).unwrap_or(usize::MAX)) {
                    *slot = u32::MAX;
                }
            }
            if vblocks.len() < reused {
                let more =
                    u32::try_from(reused.saturating_sub(vblocks.len())).map_err(|_| too_big())?;
                let first = self.new_virtual(more)?;
                vblocks.extend((0..more).map(|i| first.saturating_add(i)));
            }
            let (form, area, count) = if embedded {
                seal_records(&mut d.data, |_| d.virt);
                (AdForm::Embedded, d.data.clone(), 0u32)
            } else {
                let count = u32::try_from(reused).map_err(|_| too_big())?;
                seal_records(&mut d.data, |pos| {
                    vblocks
                        .get(pos.checked_div(bsu).unwrap_or(0))
                        .copied()
                        .unwrap_or(0)
                });
                let mut padded = d.data.clone();
                padded.resize(
                    usize::try_from(u64::from(count).saturating_mul(bs)).map_err(|_| too_big())?,
                    0,
                );
                for (i, &v) in vblocks.iter().enumerate() {
                    let slot = self
                        .table
                        .get_mut(usize::try_from(v).unwrap_or(usize::MAX))
                        .ok_or_else(too_big)?;
                    *slot = phys(cursor.saturating_add(i as u64))?;
                }
                items.push(PlanItem::Bytes {
                    sector: cursor,
                    data: padded,
                });
                cursor = cursor.saturating_add(u64::from(count));
                (AdForm::Short, extents(&vblocks, size, bs)?, count)
            };
            let entry = match &d.old {
                None => entry_bytes(
                    &self.template,
                    bsu,
                    self.extended,
                    &Fields {
                        block: d.virt,
                        file_type: 4,
                        links: d.links,
                        size,
                        lbr: u64::from(count),
                        unique: d.unique,
                        form,
                        area: &area,
                        times: &d.times,
                    },
                )?,
                Some((old, raw)) => {
                    patch_entry(raw, old, bsu, d.virt, d.links, size, count, form, &area)?
                }
            };
            self.set_entry_slot(d.virt, cursor)?;
            items.push(PlanItem::Bytes {
                sector: cursor,
                data: entry,
            });
            cursor = cursor.saturating_add(1);
        }
        // The new VAT: counts, previous VAT, the table.
        let mut header = self.header.clone();
        if header.len() >= VAT_HEADER {
            put(&mut header, 132, &self.previous_vat.to_le_bytes());
            put(&mut header, 136, &self.files.to_le_bytes());
            put(&mut header, 140, &self.folders.to_le_bytes());
        }
        let mut body = header;
        for entry in &self.table {
            body.extend_from_slice(&entry.to_le_bytes());
        }
        let size = body.len() as u64;
        let head = if self.extended { 216usize } else { 176 };
        let commit_sector;
        let (form, area, count) = if head.saturating_add(body.len()) <= bsu {
            commit_sector = cursor;
            (AdForm::Embedded, body, 0u32)
        } else {
            // The table in blocks of its own, below the entry.
            let count = u32::try_from(size.div_ceil(bs)).map_err(|_| too_big())?;
            let at = phys(cursor)?;
            let mut padded = body;
            padded.resize(
                usize::try_from(u64::from(count).saturating_mul(bs)).map_err(|_| too_big())?,
                0,
            );
            commit_sector = cursor;
            items.push(PlanItem::Bytes {
                sector: cursor,
                data: padded,
            });
            cursor = cursor.saturating_add(u64::from(count));
            let blocks: Vec<u32> = (0..count).map(|i| at.saturating_add(i)).collect();
            (AdForm::Short, extents(&blocks, size, bs)?, count)
        };
        let icb_block = phys(cursor)?;
        let times = NewTimes::default();
        let vat = entry_bytes(
            &self.template,
            bsu,
            self.extended,
            &Fields {
                block: icb_block,
                file_type: 248,
                links: 0,
                size,
                lbr: u64::from(count),
                unique: 0,
                form,
                area: &area,
                times: &times,
            },
        )?;
        items.push(PlanItem::Bytes {
            sector: cursor,
            data: vat,
        });
        cursor = cursor.saturating_add(1);
        if cursor > self.end_sector {
            return Err(Error::NoSpace {
                needed: cursor.saturating_sub(self.end_sector).saturating_mul(bs),
                free: self
                    .end_sector
                    .saturating_sub(self.first_sector)
                    .saturating_mul(bs),
                what: "write-once disc is full",
            });
        }
        let plan = AppendPlan {
            sector_size: u32::try_from(bs).map_err(|_| too_big())?,
            first_sector: self.first_sector,
            end_sector: cursor,
            commit_sector,
            items,
        };
        plan.validate()?;
        Ok(plan)
    }

    fn set_entry_slot(&mut self, virt: u32, sector: u64) -> Result<()> {
        let at = sector
            .checked_sub(self.part_start)
            .filter(|&b| b < self.part_blocks)
            .and_then(|b| u32::try_from(b).ok())
            .ok_or_else(too_big)?;
        let slot = self
            .table
            .get_mut(usize::try_from(virt).unwrap_or(usize::MAX))
            .ok_or_else(too_big)?;
        *slot = at;
        Ok(())
    }
}

fn too_big() -> Error {
    Error::unsupported("a change list too large for one append plan")
}

/// A name as the volume compares them: a name that differs only in case is
/// the same name (as `Udf::lookup`, and so as X4's writer).
fn fold(name: &str) -> String {
    name.chars().flat_map(char::to_lowercase).collect()
}

/// The names a folder's records hold (deleted records and the parent
/// record left out).
fn folder_names(data: &[u8]) -> HashSet<String> {
    let mut names = HashSet::new();
    let mut pos = 0usize;
    while let Some(head) = data.get(pos..pos.saturating_add(38)) {
        let l_fi = usize::from(head.get(19).copied().unwrap_or(0));
        let l_iu = usize::from(le16(head, 36).unwrap_or(0));
        let total = 38usize
            .saturating_add(l_iu)
            .saturating_add(l_fi)
            .saturating_add(3)
            & !3;
        let flags = head.get(18).copied().unwrap_or(0);
        if flags & 0x0C == 0 {
            let from = pos.saturating_add(38).saturating_add(l_iu);
            if let Some(raw) = data.get(from..from.saturating_add(l_fi)) {
                names.insert(fold(&crate::osta(raw).replace(['/', '\0'], "_")));
            }
        }
        pos = pos.saturating_add(total);
    }
    names
}

/// A name record, not yet sealed.
fn record(template: &[u8], bs: u64, name: &[u8], flags: u8, target: Loc, unique: u64) -> Vec<u8> {
    let l_fi = name.len();
    let total = 38usize.saturating_add(l_fi).saturating_add(3) & !3;
    let mut buf = vec![0u8; total];
    tag::begin(&mut buf, TAG_FID, le16(template, 2).unwrap_or(2));
    put(&mut buf, 6, template.get(6..8).unwrap_or(&[0, 0]));
    put(&mut buf, 16, &1u16.to_le_bytes());
    put(&mut buf, 18, &[flags]);
    put(&mut buf, 19, &[u8::try_from(l_fi).unwrap_or(0)]);
    put(
        &mut buf,
        20,
        &u32::try_from(bs).unwrap_or(2048).to_le_bytes(),
    );
    put(&mut buf, 24, &target.block.to_le_bytes());
    put(&mut buf, 28, &target.part.to_le_bytes());
    put(
        &mut buf,
        32,
        &u32::try_from(unique & 0xFFFF_FFFF)
            .unwrap_or(0)
            .to_le_bytes(),
    );
    put(&mut buf, 38, name);
    buf
}

/// Seals every record of `data`; `location(pos)` is the tag location of the
/// record that starts at byte `pos`.
fn seal_records(data: &mut [u8], location: impl Fn(usize) -> u32) {
    let mut pos = 0usize;
    while pos.saturating_add(38) <= data.len() {
        let l_fi = usize::from(data.get(pos.saturating_add(19)).copied().unwrap_or(0));
        let l_iu = usize::from(le16(data, pos.saturating_add(36)).unwrap_or(0));
        let total = 38usize
            .saturating_add(l_iu)
            .saturating_add(l_fi)
            .saturating_add(3)
            & !3;
        let at = location(pos);
        let Some(rec) = data.get_mut(pos..pos.saturating_add(total)) else {
            break;
        };
        tag::seal(rec, at);
        pos = pos.saturating_add(total);
    }
}

/// Short allocation descriptors for the blocks `blocks` (consecutive ones
/// merged) holding `len` bytes.
fn extents(blocks: &[u32], len: u64, bs: u64) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let per = MAX_EXTENT.checked_div(bs).unwrap_or(1).max(1);
    let mut left = len;
    let mut i = 0usize;
    while i < blocks.len() {
        let first = blocks.get(i).copied().unwrap_or(0);
        let mut n = 1u64;
        while n < per
            && blocks.get(i.saturating_add(usize::try_from(n).unwrap_or(usize::MAX)))
                == first
                    .checked_add(u32::try_from(n).unwrap_or(u32::MAX))
                    .as_ref()
        {
            n = n.saturating_add(1);
        }
        let bytes = left.min(n.saturating_mul(bs));
        out.extend_from_slice(&u32::try_from(bytes).map_err(|_| too_big())?.to_le_bytes());
        out.extend_from_slice(&first.to_le_bytes());
        left = left.saturating_sub(bytes);
        i = i.saturating_add(usize::try_from(n).unwrap_or(usize::MAX));
    }
    Ok(out)
}

/// Long allocation descriptors for `count` consecutive blocks from `first`
/// in partition `part`, holding `len` bytes.
fn long_extents(part: u16, first: u32, count: u32, len: u64, bs: u64) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let per = MAX_EXTENT.checked_div(bs).unwrap_or(1).max(1);
    let (mut left, mut block, mut blocks_left) = (len, first, u64::from(count));
    while blocks_left > 0 {
        let n = per.min(blocks_left);
        let bytes = left.min(n.saturating_mul(bs));
        out.extend_from_slice(&u32::try_from(bytes).map_err(|_| too_big())?.to_le_bytes());
        out.extend_from_slice(&block.to_le_bytes());
        out.extend_from_slice(&part.to_le_bytes());
        out.extend_from_slice(&[0u8; 6]);
        left = left.saturating_sub(bytes);
        blocks_left = blocks_left.saturating_sub(n);
        block = block.saturating_add(u32::try_from(n).map_err(|_| too_big())?);
    }
    Ok(out)
}

/// What a new entry holds.
struct Fields<'a> {
    block: u32,
    file_type: u8,
    links: u16,
    size: u64,
    lbr: u64,
    unique: u64,
    form: AdForm,
    area: &'a [u8],
    times: &'a NewTimes,
}

/// A new file entry (an EFE when the volume's are, else an FE), sealed for
/// `f.block`.
fn entry_bytes(template: &[u8], bs: usize, extended: bool, f: &Fields<'_>) -> Result<Vec<u8>> {
    let header = if extended { 216usize } else { 176 };
    let used = header.saturating_add(f.area.len());
    if used > bs {
        return Err(Error::unsupported(
            "an entry whose descriptor spans more than one block",
        ));
    }
    let mut buf = vec![0u8; bs];
    tag::begin(
        &mut buf,
        if extended { TAG_EFE } else { TAG_FE },
        le16(template, 2).unwrap_or(2),
    );
    put(&mut buf, 6, template.get(6..8).unwrap_or(&[0, 0]));
    put(&mut buf, 20, &4u16.to_le_bytes());
    put(&mut buf, 24, &1u16.to_le_bytes());
    put(&mut buf, 27, &[f.file_type]);
    let code: u16 = match f.form {
        AdForm::Short => 0,
        AdForm::Long => 1,
        AdForm::Embedded => 3,
    };
    put(&mut buf, 34, &code.to_le_bytes());
    put(&mut buf, 36, &u32::MAX.to_le_bytes());
    put(&mut buf, 40, &u32::MAX.to_le_bytes());
    let perm: u32 = if f.file_type == 4 { 0x7CA5 } else { 0x7884 };
    put(&mut buf, 44, &perm.to_le_bytes());
    put(&mut buf, 48, &f.links.to_le_bytes());
    put(&mut buf, 56, &f.size.to_le_bytes());
    let now = timestamp_now();
    let modified = timestamp_of(f.times.modified);
    let l_ad = u32::try_from(f.area.len()).unwrap_or(0).to_le_bytes();
    if extended {
        put(&mut buf, 64, &f.size.to_le_bytes());
        put(&mut buf, 72, &f.lbr.to_le_bytes());
        put(&mut buf, 80, &now);
        put(&mut buf, 92, &modified);
        put(&mut buf, 104, &timestamp_of(f.times.created));
        put(&mut buf, 116, &now);
        put(&mut buf, 128, &1u32.to_le_bytes());
        put(&mut buf, 169, b"*Disk Atlas");
        put(&mut buf, 200, &f.unique.to_le_bytes());
        put(&mut buf, 212, &l_ad);
    } else {
        put(&mut buf, 64, &f.lbr.to_le_bytes());
        put(&mut buf, 72, &now);
        put(&mut buf, 84, &modified);
        put(&mut buf, 96, &now);
        put(&mut buf, 108, &1u32.to_le_bytes());
        put(&mut buf, 129, b"*Disk Atlas");
        put(&mut buf, 160, &f.unique.to_le_bytes());
        put(&mut buf, 172, &l_ad);
    }
    put(&mut buf, header, f.area);
    if let Some(desc) = buf.get_mut(..used) {
        tag::seal(desc, f.block);
    }
    Ok(buf)
}

/// An existing folder's entry with its new content, links and size: its
/// other fields (dates of creation, permissions, owner, unique ID, extended
/// attributes) are kept as they are.
#[allow(clippy::too_many_arguments)]
fn patch_entry(
    raw: &[u8],
    old: &Entry,
    bs: usize,
    block: u32,
    links: u16,
    size: u64,
    count: u32,
    form: AdForm,
    area: &[u8],
) -> Result<Vec<u8>> {
    let (header, lbr_at, mod_at, l_ad_at) = if old.extended {
        (216usize, 72usize, 92usize, 212usize)
    } else {
        (176, 64, 84, 172)
    };
    let keep = header.saturating_add(usize::try_from(old.ea_len).unwrap_or(0));
    let used = keep.saturating_add(area.len());
    if used > bs || raw.len() < keep {
        return Err(Error::unsupported(
            "an entry whose descriptor spans more than one block",
        ));
    }
    let mut buf = vec![0u8; bs];
    put(&mut buf, 0, raw.get(..keep).unwrap_or(&[]));
    let code: u16 = match form {
        AdForm::Short => 0,
        AdForm::Long => 1,
        AdForm::Embedded => 3,
    };
    let flags = le16(raw, 34).unwrap_or(0) & !7 | code;
    put(&mut buf, 34, &flags.to_le_bytes());
    put(&mut buf, 48, &links.to_le_bytes());
    put(&mut buf, 56, &size.to_le_bytes());
    if old.extended {
        put(&mut buf, 64, &size.to_le_bytes());
    }
    put(&mut buf, lbr_at, &u64::from(count).to_le_bytes());
    put(&mut buf, mod_at, &timestamp_now());
    put(
        &mut buf,
        l_ad_at,
        &u32::try_from(area.len()).unwrap_or(0).to_le_bytes(),
    );
    put(&mut buf, keep, area);
    if let Some(desc) = buf.get_mut(..used) {
        tag::seal(desc, block);
    }
    Ok(buf)
}
