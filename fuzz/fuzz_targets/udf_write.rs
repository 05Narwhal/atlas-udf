// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Fuzzes writing to a UDF volume that is damaged.
//!
//! The volume is one of the writer's test volumes (made by `mkudffs` and by
//! Windows). The input names damage to its descriptors (the tag put right
//! again when asked) and then operations: create, folder, remove, rename and
//! overwrite, on nodes the volume holds. The volume is mounted writable,
//! checked, written to, checked again and closed. Errors are fine; a panic is
//! the bug, and so is a volume that was not damaged and does not check clean
//! after its operations.

#![no_main]

use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, OnceLock};

use atlas_fs_core::error::Result;
use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem, NewTimes, NodeId, NodeKind};
use atlas_fs_core::io::block::{BlockSource, BlockTarget, check_range};
use libfuzzer_sys::fuzz_target;

const MAX_PATCHES: usize = 16;
const MAX_OPS: usize = 64;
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

type Pieces = std::collections::BTreeMap<u64, [u8; 512]>;

/// A volume's bytes and the sectors that hold a descriptor.
struct Volume {
    bytes: Arc<Vec<u8>>,
    descriptors: Vec<u64>,
}

fn volumes() -> &'static [Volume] {
    static V: OnceLock<Vec<Volume>> = OnceLock::new();
    V.get_or_init(|| {
        // The last two are sparable (CD-RW and DVD-RW packets): the writer
        // wraps them in a packet target itself.
        // The two before it are sparable as said above; the last is `hd102-512` left open by a cut
        // rename, a file under two names: the first write replays it.
        let packed: [&[u8]; 6] = [
            include_bytes!("../../fixtures/hd102-512.img.zst"),
            include_bytes!("../../fixtures/hd201-2048.img.zst"),
            include_bytes!("../../fixtures/win250.img.zst"),
            include_bytes!("../../fixtures/cdrw-empty.img.zst"),
            include_bytes!("../../fixtures/dvdrw-empty.img.zst"),
            include_bytes!("../../fixtures/cut-rename.img.zst"),
        ];
        packed
            .iter()
            .map(|p| {
                let bytes = zstd::decode_all(*p).unwrap();
                let descriptors = (0..bytes.len() / 512)
                    .filter(|s| tag_ok(&bytes[s * 512..s * 512 + 512]))
                    .map(|s| s as u64 * 512)
                    .collect();
                Volume {
                    bytes: Arc::new(bytes),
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

fn tag_ok(sector: &[u8]) -> bool {
    let id = u16::from_le_bytes([sector[0], sector[1]]);
    (1..=266).contains(&id) && sector[4] == checksum(sector) && sector[..16] != [0; 16]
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
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_range(offset, buf.len(), self.len())?;
        let start = offset as usize;
        buf.copy_from_slice(&self.base[start..start + buf.len()]);
        let pieces = self.pieces.lock().unwrap();
        let end = offset + buf.len() as u64;
        for (&at, piece) in pieces.range(offset / 512..end.div_ceil(512)) {
            let s = at * 512;
            let from = s.max(offset);
            let to = (s + 512).min(end);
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
            let within = (at % 512) as usize;
            let n = (512 - within).min(buf.len() - done);
            let mut piece = [0u8; 512];
            self.read_at(at - within as u64, &mut piece)?;
            piece[within..within + n].copy_from_slice(&buf[done..done + n]);
            self.pieces.lock().unwrap().insert(at / 512, piece);
            done += n;
        }
        Ok(())
    }
    fn flush(&self) -> Result<()> {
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

fn go(_: u64) -> ControlFlow<()> {
    ControlFlow::Continue(())
}

/// Every node under `dir`, with its kind, to a small bound.
fn nodes(fs: &dyn FileSystem, dir: NodeId, out: &mut Vec<(NodeId, NodeKind)>, depth: usize) {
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
            out.push((e.node, e.kind));
            if e.kind == NodeKind::Directory {
                subs.push(e.node);
            }
        }
        if !matches!(progress, Ok(DirProgress::More)) {
            break;
        }
    }
    for s in subs {
        nodes(fs, s, out, depth + 1);
    }
}

fuzz_target!(|data: &[u8]| {
    let mut input = Input(data);
    let vols = volumes();
    let vol = &vols[usize::from(input.byte()) % vols.len()];
    let overlay = Overlay {
        base: vol.bytes.clone(),
        pieces: Mutex::new(Pieces::new()),
    };
    let patches = usize::from(input.byte()) % (MAX_PATCHES + 1);
    for _ in 0..patches {
        let sector = vol.descriptors[input.word() % vol.descriptors.len()];
        let at = (input.word() % 512) as u64;
        let xor = input.byte();
        let seal = input.byte() & 1 == 1;
        let mut s = [0u8; 512];
        overlay.read_at(sector, &mut s).unwrap();
        s[at as usize] ^= xor;
        if seal {
            reseal(&mut s);
        }
        overlay.write_at(sector, &s).unwrap();
    }
    let Ok(fs) = atlas_udf::mount_writable(Arc::new(overlay)) else {
        return;
    };
    let Some(w) = fs.writer() else { return };
    let _ = w.check();
    let times = NewTimes::default();
    let mut known = vec![(fs.root(), NodeKind::Directory)];
    nodes(&fs, fs.root(), &mut known, 0);
    let mut ops = 0;
    while input.more() && ops < MAX_OPS {
        ops += 1;
        let kind = input.byte() % 7;
        let (a, ak) = known[usize::from(input.byte()) % known.len()];
        let (b, _) = known[usize::from(input.byte()) % known.len()];
        let name = NAMES[usize::from(input.byte()) % NAMES.len()];
        let len = match input.byte() % 4 {
            0 => 0,
            1 => 1,
            2 => u64::from(input.byte()) * 37,
            _ => input.word() as u64 * 3,
        };
        let result = match kind {
            0 => w
                .create_file(a, name, &mut std::io::repeat(0x5A), len, &times, &mut go)
                .map(|n| known.push((n, NodeKind::File))),
            1 => w
                .create_dir(a, name, &times)
                .map(|n| known.push((n, NodeKind::Directory))),
            2 => w.remove(a),
            3 => w.rename(a, b, name),
            5 => w.remove_name(a, name),
            4 if ak == NodeKind::File => {
                w.overwrite(a, &mut std::io::repeat(0xA5), len, &times, &mut go)
            }
            _ => w.check_name(a, name),
        };
        if std::env::var_os("UDF_FUZZ_TRACE").is_some() {
            eprintln!(
                "op {kind} {name:?} len {len} on {a:?} {ak:?} -> {:?}",
                result.as_ref().err().map(|e| e.to_string())
            );
            if let Ok(r) = w.check() {
                if !r.is_clean() {
                    eprintln!("   NOT CLEAN: {:?}", r.problems);
                }
            }
        }
    }
    // A volume left open stays so until a write: make one before judging it.
    let _ = w.create_dir(fs.root(), "replayed", &times);
    let report = w.check();
    let _ = w.close();
    if patches == 0 {
        // An undamaged volume stays whole whatever was asked of it.
        if let Ok(report) = report {
            assert!(report.is_clean(), "{:?}", report.problems);
        }
    }
});
