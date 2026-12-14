// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Fuzzes the append writer on a damaged write-once (VAT) volume.
//!
//! The volume is one of the write-once test images (`mkudffs` cdr, dvdr, the 1.50 VAT form, and the
//! 2.00 and 2.60 VAT forms), padded to a disc's 64 MiB with the unrecorded tail
//! a disc has. The input names damage to its descriptors (the tag put right again
//! when asked) and then change-list operations: create, folder, remove,
//! rename, overwrite. The list is planned, the plan written, and the disc read
//! again. Errors are fine; a panic is the bug, and so is anything that writes
//! below the first writable sector, or a disc that was not damaged and does not
//! check clean (and mount again) after its plan.

#![no_main]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

use atlas_fs_core::error::Result;
use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem, NewTimes, NodeId, NodeKind};
use atlas_fs_core::io::block::{BlockSource, BlockTarget, check_range};
use libfuzzer_sys::fuzz_target;

const SECTOR: usize = 2048;
const MAX_PATCHES: usize = 16;
const MAX_OPS: usize = 24;
/// A disc's fixed capacity, as the tests pad it (`tests_vat::disc`).
const DISC: usize = 64 << 20;
const NAMES: [&str; 8] = [
    "a",
    "bb",
    "docs",
    "hello.txt",
    "\u{fc}n\u{ef} \u{2713}",
    "new folder",
    "a name that is a little longer than the others, to push a folder past a sector",
    "",
];

type Pieces = BTreeMap<u64, Box<[u8; SECTOR]>>;

struct Volume {
    bytes: Arc<Vec<u8>>,
    /// The last sector with data: the VAT's entry.
    last: u64,
    descriptors: Vec<u64>,
}

fn volumes() -> &'static [Volume] {
    static V: OnceLock<Vec<Volume>> = OnceLock::new();
    V.get_or_init(|| {
        let packed: [&[u8]; 5] = [
            include_bytes!("../../fixtures/cdr.img.zst"),
            include_bytes!("../../fixtures/dvdr.img.zst"),
            include_bytes!("../../fixtures/vat-cdr-2.00.img.zst"),
            include_bytes!("../../fixtures/vat-bdr-2.60.img.zst"),
            include_bytes!("../../fixtures/vat-cdr-1.50.img.zst"),
        ];
        packed
            .iter()
            .map(|p| {
                let mut bytes = zstd::decode_all(*p).unwrap();
                // The last recorded sector: the VAT's entry, the last one with data.
                let last = bytes
                    .chunks(SECTOR)
                    .rposition(|c| c.iter().any(|b| *b != 0))
                    .unwrap() as u64;
                let descriptors = (0..=last as usize)
                    .filter(|s| {
                        bytes.len() >= s * SECTOR + 16
                            && tag_ok(&bytes[s * SECTOR..s * SECTOR + 16])
                    })
                    .map(|s| s as u64)
                    .collect();
                bytes.resize(DISC.max(bytes.len()), 0);
                Volume {
                    bytes: Arc::new(bytes),
                    last,
                    descriptors,
                }
            })
            .collect()
    })
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn checksum(tag: &[u8]) -> u8 {
    tag[..16]
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 4)
        .fold(0u8, |a, (_, b)| a.wrapping_add(*b))
}

fn tag_ok(tag: &[u8]) -> bool {
    let id = u16::from_le_bytes([tag[0], tag[1]]);
    (1..=266).contains(&id) && tag[4] == checksum(tag) && tag[..16] != [0; 16]
}

/// Puts a descriptor's checksum and CRC right again.
fn reseal(sector: &mut [u8]) {
    let len = usize::from(u16::from_le_bytes([sector[10], sector[11]])).min(sector.len() - 16);
    let crc = crc16(&sector[16..16 + len]);
    sector[8..10].copy_from_slice(&crc.to_le_bytes());
    sector[4] = checksum(sector);
}

struct Overlay {
    base: Arc<Vec<u8>>,
    pieces: Mutex<Pieces>,
}

impl BlockSource for Overlay {
    fn len(&self) -> u64 {
        self.base.len() as u64
    }
    fn sector_size(&self) -> u32 {
        SECTOR as u32
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_range(offset, buf.len(), self.len())?;
        let start = offset as usize;
        buf.copy_from_slice(&self.base[start..start + buf.len()]);
        let pieces = self.pieces.lock().unwrap();
        let end = offset + buf.len() as u64;
        for (&at, piece) in pieces.range(offset / SECTOR as u64..end.div_ceil(SECTOR as u64)) {
            let s = at * SECTOR as u64;
            let from = s.max(offset);
            let to = (s + SECTOR as u64).min(end);
            buf[(from - offset) as usize..(to - offset) as usize]
                .copy_from_slice(&piece[(from - s) as usize..(to - s) as usize]);
        }
        Ok(())
    }
}

impl BlockTarget for Overlay {
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        check_range(offset, buf.len(), self.len())?;
        let mut done = 0;
        while done < buf.len() {
            let at = offset + done as u64;
            let within = (at % SECTOR as u64) as usize;
            let n = (SECTOR - within).min(buf.len() - done);
            let mut piece = Box::new([0u8; SECTOR]);
            self.read_at(at - within as u64, &mut piece[..])?;
            piece[within..within + n].copy_from_slice(&buf[done..done + n]);
            self.pieces
                .lock()
                .unwrap()
                .insert(at / SECTOR as u64, piece);
            done += n;
        }
        Ok(())
    }
    fn flush(&self) -> Result<()> {
        Ok(())
    }
}

/// A file's bytes: one repeated byte.
struct Repeat(u64, u8);

impl BlockSource for Repeat {
    fn len(&self) -> u64 {
        self.0
    }
    fn sector_size(&self) -> u32 {
        1
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_range(offset, buf.len(), self.0)?;
        buf.fill(self.1);
        Ok(())
    }
}

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    fn byte(&mut self) -> u8 {
        let (&b, rest) = self.0.split_first().unwrap_or((&0, &[]));
        self.0 = rest;
        b
    }
    fn word(&mut self) -> usize {
        usize::from(self.byte()) | usize::from(self.byte()) << 8
    }
    fn more(&self) -> bool {
        !self.0.is_empty()
    }
}

/// A name in the tree: its folder, the name, the node and its kind.
type Known = (NodeId, String, NodeId, NodeKind);

fn walk(fs: &dyn FileSystem, dir: NodeId, out: &mut Vec<Known>, depth: usize) {
    if depth > 3 || out.len() > 200 {
        return;
    }
    let Ok(mut stream) = fs.read_dir(dir) else {
        return;
    };
    let mut batch = DirBatch::new();
    let mut subs = Vec::new();
    for _ in 0..8 {
        batch.clear();
        let progress = stream.next_batch(&mut batch, 64);
        for e in batch.iter() {
            out.push((dir, e.name.to_owned(), e.node, e.kind));
            if e.kind == NodeKind::Directory {
                subs.push(e.node);
            }
        }
        if !matches!(progress, Ok(DirProgress::More)) {
            break;
        }
    }
    for s in subs {
        walk(fs, s, out, depth + 1);
    }
}

fuzz_target!(|data: &[u8]| {
    let mut input = Input(data);
    let vols = volumes();
    // One byte names the volume and the write unit (1, 16 or 32 sectors: a CD, a DVD
    // or a BD), so an input written before the unit existed keeps its meaning (unit 1).
    let pick_volume = usize::from(input.byte());
    let vol = &vols[pick_volume % vols.len()];
    let unit = [1u32, 16, 32][pick_volume / vols.len() % 3];
    let overlay = Arc::new(Overlay {
        base: vol.bytes.clone(),
        pieces: Mutex::new(Pieces::new()),
    });
    let patches = usize::from(input.byte()) % (MAX_PATCHES + 1);
    for _ in 0..patches {
        let sector = vol.descriptors[input.word() % vol.descriptors.len()];
        let at = input.word() % SECTOR;
        let xor = input.byte();
        let seal = input.byte() & 1 == 1;
        let mut s = [0u8; SECTOR];
        overlay.read_at(sector * SECTOR as u64, &mut s).unwrap();
        s[at] ^= xor;
        if seal {
            reseal(&mut s);
        }
        overlay.write_at(sector * SECTOR as u64, &s).unwrap();
    }
    // What the damage left: the plan must not touch any sector below `first`.
    let damaged = overlay.pieces.lock().unwrap().clone();
    let first = vol.last + 1;
    let end = overlay.len() / SECTOR as u64;
    let trace = std::env::var_os("UDF_FUZZ_TRACE").is_some();
    let mut a = match atlas_udf::mount_append(overlay.clone(), vol.last, first, end) {
        Ok(a) => a,
        Err(e) => {
            if trace {
                eprintln!("mount_append: {e}");
            }
            return;
        }
    };
    let mut a = a.with_write_unit(unit);
    let times = NewTimes::default();
    let root = a.volume().root();
    let mut known: Vec<Known> = Vec::new();
    walk(a.volume(), root, &mut known, 0);
    let mut folders = vec![root];
    folders.extend(
        known
            .iter()
            .filter(|k| k.3 == NodeKind::Directory)
            .map(|k| k.2),
    );
    let mut ops = 0;
    while input.more() && ops < MAX_OPS {
        ops += 1;
        let kind = input.byte() % 5;
        let folder = folders[usize::from(input.byte()) % folders.len()];
        let other = folders[usize::from(input.byte()) % folders.len()];
        let name = NAMES[usize::from(input.byte()) % NAMES.len()];
        let pick =
            (!known.is_empty()).then(|| known[usize::from(input.byte()) % known.len()].clone());
        let len = match input.byte() % 4 {
            0 => 0,
            1 => 1,
            2 => u64::from(input.byte()) * 37,
            _ => input.word() as u64 * 3,
        };
        match kind {
            0 => {
                if let Ok(n) = a.create_file(folder, name, Arc::new(Repeat(len, 0x5A)), len, &times)
                {
                    known.push((folder, name.to_owned(), n, NodeKind::File));
                }
            }
            1 => {
                if let Ok(n) = a.create_dir(folder, name, &times) {
                    known.push((folder, name.to_owned(), n, NodeKind::Directory));
                    folders.push(n);
                }
            }
            2 => {
                if let Some((p, n, _, _)) = &pick {
                    let _ = a.remove(*p, n);
                }
            }
            3 => {
                if let Some((p, n, _, _)) = &pick {
                    let _ = a.rename(*p, n, other, name);
                }
            }
            _ => {
                if let Some((_, _, node, NodeKind::File)) = &pick {
                    let _ = a.overwrite(*node, Arc::new(Repeat(len, 0xA5)), len, &times);
                }
            }
        }
    }
    let plan = match a.plan() {
        Ok(p) => p,
        Err(e) => {
            if trace {
                eprintln!("plan: {e}");
            }
            return;
        }
    };
    // Whatever the damage, a plan stays between the first writable sector and
    // the end of the disc, and ends with its VAT.
    plan.stream(64, &mut |chunk| {
        let sectors = (chunk.data.len() as u64).div_ceil(SECTOR as u64);
        assert!(
            chunk.sector >= first && chunk.sector + sectors <= end,
            "a chunk at {} ({sectors} sectors) is outside {first}..{end}",
            chunk.sector
        );
        Ok(())
    })
    .unwrap();
    // The commit starts on a write unit and the plan ends on one: a drive pads a
    // partly written unit when it is flushed.
    let mut first_commit = None;
    plan.stream(64, &mut |chunk| {
        if chunk.commit && first_commit.is_none() {
            first_commit = Some(chunk.sector);
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(first_commit, Some(plan.commit_sector));
    assert_eq!(
        plan.commit_sector % u64::from(unit),
        0,
        "the commit starts inside a unit"
    );
    assert_eq!(
        plan.end_sector % u64::from(unit),
        0,
        "the plan ends inside a unit"
    );
    // The overlay fails only a write outside the disc: that is the bug.
    plan.write_to(&*overlay).unwrap();
    for (at, piece) in overlay.pieces.lock().unwrap().iter() {
        assert!(
            *at >= first || damaged.get(at).is_some_and(|d| d == piece),
            "sector {at} below {first} was written"
        );
    }
    if patches == 0 {
        // An undamaged disc stays whole whatever was asked of it.
        let last = overlay
            .pieces
            .lock()
            .unwrap()
            .keys()
            .next_back()
            .copied()
            .unwrap_or(vol.last);
        let report = atlas_udf::check_append(overlay.clone(), last).unwrap();
        assert!(report.is_clean(), "{:?}", report.problems);
    }
});
