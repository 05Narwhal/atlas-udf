// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::sync::Arc;

use atlas_fs_core::error::Error;
use atlas_fs_core::fs::{FileSystem, FileSystemWrite, NewTimes, NodeKind};
use atlas_fs_core::io::block::MemTarget;

use super::mount_writable;

/// A packed test volume: `mkudffs` 1.02 and 2.01 with 512 and 2048 byte
/// blocks, and a Windows 2.50 volume with a metadata partition (see
/// `fixtures/README.md`).
pub(super) fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/fixtures/{name}.zst", env!("CARGO_MANIFEST_DIR"));
    let packed = std::fs::read(path).unwrap();
    zstd::decode_all(packed.as_slice()).unwrap()
}

pub(super) const IMAGES: [&str; 9] = [
    "hd102-512.img",
    "hd102-2048.img",
    "hd201-512.img",
    "hd201-2048.img",
    "win102.img",
    "win150.img",
    "win200.img",
    "win201.img",
    "win250.img",
];

#[test]
fn the_scan_agrees_with_real_volumes() {
    for name in IMAGES {
        let bytes = fixture(name);
        let volume = mount_writable(Arc::new(MemTarget::new(bytes)))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        // A clean volume is vetted as it lies: nothing the scan cannot explain.
        assert!(
            !volume
                .write_check()
                .unwrap_or_else(|e| panic!("{name}: {e}"))
        );
        let report = volume.check().unwrap();
        assert!(report.checked > 0, "{name}: nothing checked");
        assert!(report.is_clean(), "{name}: {:?}", report.problems);
    }
}

/// Leaves the volume open, as a cut in the middle of an operation does, with
/// a leaked block and a link count one too high.
pub(super) fn leave_damaged(name: &str, stamp: bool) -> (Arc<MemTarget>, u32) {
    let bytes = fixture(name);
    let target = Arc::new(MemTarget::new(bytes));
    let volume = mount_writable(target.clone()).unwrap();
    let leak = {
        let mut guard = volume.state();
        let state = &mut *guard;
        let map = &mut state.maps[0];
        let leak = (0..map.bits()).find(|b| map.is_free(*b)).unwrap();
        map.set(leak, false);
        map.flush(&*target).unwrap();
        state.lvid.set_type(true);
        if stamp {
            state.lvid.stamp();
        }
        state.lvid.write(&*target).unwrap();
        leak
    };
    let root = volume.fs.root;
    let stored = volume.fs.inner.entry(root).unwrap().links;
    volume.set_link_count(root, stored + 3).unwrap();
    (target, leak)
}

#[test]
fn a_volume_left_open_by_disk_atlas_is_replayed() {
    for name in IMAGES {
        let (target, leak) = leave_damaged(name, true);
        let broken = mount_writable_unchecked(&target);
        assert!(
            broken.contains("Leftover"),
            "{name}: the damage is not seen: {broken}"
        );
        let volume = mount_writable(target.clone()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            volume.write_check().unwrap(),
            "{name}: the repair is not announced"
        );
        replay(&volume).unwrap_or_else(|e| panic!("{name}: {e}"));
        let report = volume.check().unwrap();
        // The first write opened the volume again; closing makes it clean.
        volume.finish_for_test();
        let report2 = volume.check().unwrap();
        assert!(
            report2.is_clean(),
            "{name}: {:?} / {:?}",
            report.problems,
            report2.problems
        );
        assert!(
            volume.state().maps[0].is_free(leak),
            "{name}: the leaked block stays used"
        );
        // Replayed once: a second mount finds it closed and does nothing.
        let again = mount_writable(Arc::new(MemTarget::new(target.snapshot()))).unwrap();
        assert!(!again.write_check().unwrap());
        assert!(again.check().unwrap().is_clean());
    }
}

/// What `check` says of the volume as the cut left it, without the replay.
fn mount_writable_unchecked(target: &Arc<MemTarget>) -> String {
    let source: Arc<dyn atlas_fs_core::io::block::BlockSource> = target.clone();
    let (fs, facts) = crate::mount_with(source, None).unwrap();
    let _ = (fs, facts);
    // The replay runs inside `mount_writable`; here the damage is read from a
    // copy mounted without it.
    super::mount::findings_of(target.snapshot())
}

#[test]
fn a_volume_left_open_by_another_system_is_refused() {
    for name in IMAGES {
        let (target, _) = leave_damaged(name, false);
        // Unstamped: whoever wrote the volume last was not Disk Atlas.
        refused(&target, name, "not closed properly");
    }
}

/// `write_check` and a write both refuse with `ReadOnly` (the state forbids
/// writing, the format does not), and the volume keeps every byte.
pub(super) fn refused(target: &Arc<MemTarget>, name: &str, why: &str) {
    let before = target.snapshot();
    let volume = mount_writable(target.clone()).unwrap_or_else(|e| panic!("{name}: {e}"));
    let asked = volume.write_check().map(|_| ());
    let written = volume.create_dir(volume.root(), "new", &NewTimes::default());
    for result in [asked, written.map(|_| ())] {
        let Err(Error::ReadOnly { reason }) = result else {
            panic!("{name}: not refused as read-only: {result:?}");
        };
        assert!(reason.contains(why), "{name}: {reason}");
    }
    volume.close().unwrap();
    assert!(target.snapshot() == before, "{name}: a refused write wrote");
}

#[test]
fn a_volume_with_a_damaged_entry_or_bitmap_is_refused() {
    for name in IMAGES {
        // A block in use marked free.
        let target = Arc::new(MemTarget::new(fixture(name)));
        {
            let volume = mount_writable(target.clone()).unwrap();
            let mut state = volume.state();
            let map = &mut state.maps[0];
            let used = (0..map.bits()).rev().find(|b| !map.is_free(*b)).unwrap();
            map.set(used, true);
            map.flush(&*target).unwrap();
        }
        refused(&target, name, "run the disk check");

        // A file entry whose descriptor does not verify.
        let target = Arc::new(MemTarget::new(fixture(name)));
        let at = {
            let volume = mount_writable(target.clone()).unwrap();
            let node = atlas_fs_core::testkit::ops::top_names(&volume)
                .unwrap()
                .iter()
                .filter_map(|n| volume.lookup(volume.root(), n).unwrap())
                .find(|n| volume.metadata(*n).unwrap().kind == NodeKind::File)
                .unwrap();
            let loc = crate::Loc::from_node(node).unwrap();
            let inner = &volume.fs.inner;
            inner.resolve(loc.part, loc.block, inner.bs).unwrap()[0].0
        };
        let mut bytes = target.snapshot();
        bytes[usize::try_from(at).unwrap() + 4] ^= 0xFF;
        refused(
            &Arc::new(MemTarget::new(bytes)),
            name,
            "the volume is damaged",
        );
    }
}

/// Two files on one block with the bitmap right about it (what a writer that
/// handed out a block in use leaves): writing either would ruin the other.
#[test]
fn a_volume_with_two_files_on_one_block_is_refused() {
    use atlas_fs_core::testkit::ops::{Data, Op, Step};
    for name in IMAGES {
        let target = Arc::new(MemTarget::new(fixture(name)));
        let (entry_at, block_number, shared) = {
            let volume = mount_writable(target.clone()).unwrap();
            let data = |seed| Data { len: 5000, seed };
            Op {
                name: "cross",
                setup: vec![],
                steps: vec![
                    Step::Create("first".into(), data(1)),
                    Step::Create("second".into(), data(2)),
                ],
                heavy: false,
            }
            .run(&volume)
            .unwrap();
            let inner = &volume.fs.inner;
            let of = |file| {
                let node = volume.lookup(volume.root(), file).unwrap().unwrap();
                let loc = crate::Loc::from_node(node).unwrap();
                let entry = inner.entry(loc).unwrap();
                let (list, _) = super::scan::extents(inner, &entry).unwrap();
                (loc, list[0])
            };
            let (_, (part, shared, _)) = of("first");
            let (second, (_, own, len)) = of("second");
            // The second file's blocks are free once nothing names them.
            let mut state = volume.state();
            let map = state.maps.iter_mut().find(|m| m.part == part);
            let map = map.unwrap_or_else(|| panic!("{name}: no bitmap"));
            for i in 0..len.div_ceil(inner.bs) {
                map.set(own + u32::try_from(i).unwrap(), true);
            }
            map.flush(&*target).unwrap();
            let at = inner.resolve(second.part, second.block, inner.bs).unwrap()[0].0;
            (at, second.block, (own, shared))
        };
        let mut bytes = target.snapshot();
        let at = usize::try_from(entry_at).unwrap();
        let entry = &mut bytes[at..at + 512];
        let word = |e: &[u8], o: usize| u32::from_le_bytes(e[o..o + 4].try_into().unwrap());
        let (head, ea_at) = if entry[0..2] == 266u16.to_le_bytes() {
            (216, 208)
        } else {
            (176, 168)
        };
        let start = head + word(entry, ea_at) as usize;
        let end = start + word(entry, ea_at + 4) as usize;
        let (own, shared) = shared;
        assert_eq!(word(entry, start + 4), own, "{name}");
        entry[start + 4..start + 8].copy_from_slice(&shared.to_le_bytes());
        super::tag::seal(&mut entry[..end], block_number);
        refused(
            &Arc::new(MemTarget::new(bytes)),
            name,
            "belongs to two files",
        );
    }
}

#[test]
fn a_damaged_integrity_descriptor_is_refused_at_the_mount() {
    for name in IMAGES {
        let target = Arc::new(MemTarget::new(fixture(name)));
        let at = {
            let volume = mount_writable(target.clone()).unwrap();
            let state = volume.state();
            state.lvid.offset_for_test()
        };
        let mut bytes = target.snapshot();
        bytes[usize::try_from(at).unwrap() + 4] ^= 0xFF;
        let result = mount_writable(Arc::new(MemTarget::new(bytes))).map(|_| ());
        let Err(Error::ReadOnly { reason }) = result else {
            panic!("{name}: not refused as read-only: {result:?}");
        };
        assert!(reason.contains("integrity descriptor"), "{name}: {reason}");
    }
}

/// Runs the first write's preparation on a volume: what `begin` does.
fn replay(volume: &super::UdfWrite) -> atlas_fs_core::error::Result<()> {
    let mut guard = volume.state();
    volume.begin(&mut guard)
}

#[test]
fn mounting_writes_nothing() {
    for name in IMAGES {
        let bytes = fixture(name);
        let target = Arc::new(MemTarget::new(bytes.clone()));
        let volume = mount_writable(target.clone()).unwrap();
        drop(volume);
        assert!(target.snapshot() == bytes, "{name}: the mount wrote");
    }
}

#[test]
fn the_first_write_opens_and_stamps_and_close_closes() {
    for name in IMAGES {
        let target = Arc::new(MemTarget::new(fixture(name)));
        let volume = mount_writable(target.clone()).unwrap();
        replay(&volume).unwrap();
        let open = findings(&target);
        assert!(open.contains("was not closed"), "{name}: {open}");
        volume.finish_for_test();
        let closed = findings(&target);
        assert!(closed.is_empty(), "{name}: {closed}");
    }
}

fn findings(target: &Arc<MemTarget>) -> String {
    super::mount::findings_of(target.snapshot())
}

/// Volumes written once (the VAT writer is a separate path).
#[test]
fn write_once_volumes_are_refused() {
    for name in ["vat-cdr", "vat-bdr", "vat-dvdr", "dvdr", "cdr"] {
        let bytes = fixture(&format!("{name}.img"));
        let error = mount_writable(Arc::new(MemTarget::new(bytes)))
            .err()
            .map(|e| e.to_string())
            .unwrap_or_else(|| panic!("{name}: mounted writable"));
        let want = "virtual partition";
        assert!(error.contains(want), "{name}: {error}");
    }
}

#[test]
fn a_newer_writer_revision_is_refused() {
    let target = Arc::new(MemTarget::new(fixture("hd201-2048.img")));
    {
        let volume = mount_writable(target.clone()).unwrap();
        let mut state = volume.state();
        state.lvid.set_min_write_for_test(0x0300);
        state.lvid.write(&*target).unwrap();
    }
    let error = mount_writable(target)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(error.contains("newer than the 2.60"), "{error}");
}
