// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The in-place writer on sparable volumes (CD-RW, DVD-RW): every write
//! reaches the medium as whole packets, and the operation and cut suites of
//! the rewritable volumes pass unchanged.

use std::sync::Arc;

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::fs::{FileSystem, FileSystemWrite};
use atlas_fs_core::io::block::{BlockSource, BlockTarget, MemTarget};
use atlas_fs_core::testkit::ops;

use super::mount_writable;
use super::tests_ops::{cuts_of, fixture};

/// A medium that refuses any write that is not a whole packet at a packet
/// boundary, and counts the writes it took.
struct Strict {
    inner: MemTarget,
    packet: u64,
    writes: std::sync::atomic::AtomicU64,
}

impl BlockSource for Strict {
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

impl BlockTarget for Strict {
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        let n = buf.len() as u64;
        if !offset.is_multiple_of(self.packet) || !n.is_multiple_of(self.packet) || n == 0 {
            return Err(Error::unsupported(format!(
                "write of {n} bytes at {offset} is not whole packets of {}",
                self.packet
            )));
        }
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.write_at(offset, buf)
    }
    fn flush(&self) -> Result<()> {
        self.inner.flush()
    }
}

/// (image, block size, packet length in blocks), as the images' sparable
/// maps say.
const VOLUMES: [(&str, u64, u64); 2] =
    [("cdrw-empty.img", 2048, 32), ("dvdrw-empty.img", 2048, 16)];

fn strict(image: &str, packet_blocks: u64) -> Arc<Strict> {
    let bytes = fixture(image);
    Arc::new(Strict {
        inner: MemTarget::new(bytes),
        packet: packet_blocks * 2048,
        writes: 0.into(),
    })
}

#[test]
fn a_sparable_volume_mounts_writable_and_is_clean() {
    for (image, _, packet) in VOLUMES {
        let volume = mount_writable(strict(image, packet)).unwrap();
        assert!(volume.check().unwrap().is_clean(), "{image}");
    }
}

/// Every standard operation on a medium that takes only whole packets.
#[test]
fn every_standard_operation_writes_whole_packets_only() {
    let mut failures = Vec::new();
    for (image, block, packet) in VOLUMES {
        for op in ops::standard(block) {
            if op.name == "create-large" {
                continue;
            }
            let target = strict(image, packet);
            let run = || -> std::result::Result<(), String> {
                let ignore =
                    ops::top_names(&mount_writable(target.clone()).map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?;
                {
                    let v = mount_writable(target.clone()).map_err(|e| e.to_string())?;
                    op.prepare(&v).map_err(|e| format!("setup: {e}"))?;
                    v.close().map_err(|e| e.to_string())?;
                }
                let v = mount_writable(target.clone()).map_err(|e| e.to_string())?;
                op.run(&v).map_err(|e| format!("run: {e}"))?;
                v.close().map_err(|e| e.to_string())?;
                let report = v.check().map_err(|e| e.to_string())?;
                if !report.is_clean() {
                    return Err(format!("check: {:?}", report.problems));
                }
                let again = mount_writable(Arc::new(MemTarget::new(target.inner.snapshot())))
                    .map_err(|e| e.to_string())?;
                let diffs = ops::verify(&again, &op.after(), true, &ignore);
                if !diffs.is_empty() {
                    return Err(format!("read back: {diffs:?}"));
                }
                Ok(())
            };
            if let Err(e) = run() {
                failures.push(format!("{image} / {}: {e}", op.name));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A write inside one packet leaves the rest of the packet as it was.
#[test]
fn a_partial_write_keeps_the_rest_of_the_packet() {
    let target = strict("cdrw-empty.img", 32);
    let packet = target.packet;
    let wrapped = super::packet::PacketTarget::new(target.clone(), packet);
    let before = {
        let mut b = vec![0u8; usize::try_from(packet * 2).unwrap()];
        target.read_at(packet * 40, &mut b).unwrap();
        b
    };
    // Across the boundary of two packets, starting mid-sector.
    let at = packet * 41 - 700;
    wrapped.write_at(at, &[0xAB; 1500]).unwrap();
    let mut after = vec![0u8; before.len()];
    target.read_at(packet * 40, &mut after).unwrap();
    let from = usize::try_from(at - packet * 40).unwrap();
    for (i, (a, b)) in after.iter().zip(&before).enumerate() {
        if (from..from + 1500).contains(&i) {
            assert_eq!(*a, 0xAB, "byte {i}");
        } else {
            assert_eq!(a, b, "byte {i}");
        }
    }
    assert_eq!(
        target.writes.load(std::sync::atomic::Ordering::Relaxed),
        2,
        "two packets, two writes"
    );
}

/// The cuts: a power loss after any packet write.
#[test]
fn cuts_of_every_operation_on_sparable_volumes() {
    use atlas_fs_core::testkit::CutMode;
    let mut failures = Vec::new();
    for (image, block, _) in VOLUMES {
        for mode in [CutMode::Fail, CutMode::DropSilently, CutMode::TearSector] {
            failures.extend(cuts_of(image, block, mode));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// An engine-written volume the Linux kernel wrote to afterwards (a file, a
/// folder and a removal, `rwmount.sh`): our check on what it left.
/// Run: `ATLAS_UDF_RW_IMAGE=<img> cargo test --release --lib kernel_rewritten -- --ignored`.
#[test]
#[ignore = "needs an image the kernel wrote to"]
fn kernel_rewritten_volume_is_clean_to_our_check() {
    let path = std::env::var("ATLAS_UDF_RW_IMAGE").unwrap();
    let target = Arc::new(MemTarget::new(std::fs::read(path).unwrap()));
    let volume = mount_writable(target).unwrap();
    let report = volume.check().unwrap();
    assert!(report.is_clean(), "{:?}", report.problems);
}

/// The negative control of the stream directory walk: an entry marked used
/// that no name and no stream refers to is a leak the check reports and the
/// writer refuses, on a volume the walk does not touch.
#[test]
fn an_orphan_file_entry_is_still_a_leak() {
    use super::tag;
    use crate::{Loc, le16};
    let target = Arc::new(MemTarget::new(fixture("hd201-2048.img")));
    let (entry_disk, part, bs) = {
        let v = mount_writable(target.clone()).unwrap();
        ops::Op {
            name: "orphan",
            setup: vec![],
            steps: vec![ops::Step::Create("z".into(), ops::Data { len: 0, seed: 1 })],
            heavy: false,
        }
        .run(&v)
        .unwrap();
        v.close().unwrap();
        let node = v.lookup(v.root(), "z").unwrap().unwrap();
        let loc = Loc::from_node(node).unwrap();
        let bs = v.fs.inner.bs;
        let run = v.fs.inner.resolve(loc.part, loc.block, bs).unwrap();
        (run[0].0, loc.part, bs)
    };
    let v = mount_writable(target.clone()).unwrap();
    assert!(v.check().unwrap().is_clean());
    let mut block = vec![0u8; usize::try_from(bs).unwrap()];
    target.read_at(entry_disk, &mut block).unwrap();
    let crc_len = usize::from(le16(&block, 10).unwrap());
    let free = {
        let state = v.state();
        let m = state.maps.iter().find(|m| m.part == part).unwrap();
        (0..m.bits()).rev().find(|&b| m.is_free(b)).unwrap()
    };
    let run = v.fs.inner.resolve(part, free, bs).unwrap();
    tag::seal(&mut block[..16 + crc_len], free);
    target.write_at(run[0].0, &block).unwrap();
    {
        let mut state = v.state();
        let m = state.maps.iter_mut().find(|m| m.part == part).unwrap();
        m.set(free, false);
        m.flush(&*target).unwrap();
    }
    let again = mount_writable(Arc::new(MemTarget::new(target.snapshot()))).unwrap();
    let report = again.check().unwrap();
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.message.contains("marked used that nothing refers to")),
        "{:?}",
        report.problems
    );
    assert!(again.write_check().is_err());
}
