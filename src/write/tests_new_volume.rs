// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! New volumes for blank write-once discs: the layout against what `mkudffs`
//! lays down, appends on top, the write unit, and a cut at every sector of a
//! first burn.

use std::sync::Arc;

use atlas_fs_core::error::Error;
use atlas_fs_core::fs::{FileSystem, NewTimes};
use atlas_fs_core::io::block::{MemSource, MemTarget};
use atlas_fs_core::testkit::ops::{self, Data, Op, Step};

use super::tests_ops::fixture;
use super::tests_vat::DataSource;
use super::{BlankMedia, NewVolume, check_append, mount_append, new_volume};
use crate::{is_unfinished_disc, mount_recorded};

const MEDIA: [(BlankMedia, &str, u64); 3] = [
    (BlankMedia::CdR, "vat-cdr.img", 300),
    (BlankMedia::DvdR, "vat-dvdr.img", 288),
    (BlankMedia::BdR, "vat-bdr.img", 320),
];

/// Whether byte `off` of a descriptor with tag `id` is one the comparison
/// leaves out: the tag's checksum and CRC (they follow the times), times, the
/// volume set's identifier, and the identifiers of the implementation (the
/// layout is `mkudffs`'s, the writer is not).
fn masked(id: u16, off: usize) -> bool {
    if off == 4 || off == 8 || off == 9 {
        return true;
    }
    let r = |a: usize, b: usize| (a..b).contains(&off);
    match id {
        1 => r(72, 200) || r(344, 420),
        6 => r(272, 304) || r(476, 478),
        5 => r(196, 228),
        4 => r(46, 48) || r(352, 384),
        9 => r(16, 28) || r(96, 128),
        0x100 => r(16, 28),
        266 => r(80, 128) || r(168, 200),
        _ => false,
    }
}

/// The (sector, offset) of every byte that differs and is not masked.
fn differences(ours: &[u8], theirs: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for sector in 0..ours.len().max(theirs.len()) / 2048 {
        let a = ours.get(sector * 2048..(sector + 1) * 2048).unwrap_or(&[]);
        let b = theirs
            .get(sector * 2048..(sector + 1) * 2048)
            .unwrap_or(&[]);
        let id = u16::from_le_bytes([
            a.first()
                .copied()
                .unwrap_or(0)
                .max(b.first().copied().unwrap_or(0)),
            a.get(1)
                .copied()
                .unwrap_or(0)
                .max(b.get(1).copied().unwrap_or(0)),
        ]);
        for off in 0..2048 {
            if a.get(off) != b.get(off) && !masked(id, off) {
                out.push((sector, off));
            }
        }
    }
    out
}

fn volume(media: BlankMedia, min_end: u64, label: &str) -> super::BlankVolume {
    let mut p = NewVolume::new(media, label, 32768);
    p.min_end = min_end;
    new_volume(&p).unwrap()
}

fn flat(plan: &super::AppendPlan) -> Vec<u8> {
    let mut out = vec![0u8; usize::try_from(plan.end_sector * 2048).unwrap()];
    let target = MemTarget::new(std::mem::take(&mut out));
    plan.write_to(&target).unwrap();
    target.snapshot()
}

/// The layout is `mkudffs`'s, byte for byte but for what `masked` names, on
/// a CD-R, a DVD-R and a BD-R image. Control: another label differs.
#[test]
fn the_blank_layout_is_what_mkudffs_lays_down() {
    for (media, image, end) in MEDIA {
        let theirs = fixture(image);
        assert_eq!(theirs.len() as u64, end * 2048, "{image}");
        let blank = volume(media, end, "LinuxUDF");
        assert_eq!(blank.plan.end_sector, end, "{image}");
        let ours = flat(&blank.plan);
        let diffs = differences(&ours, &theirs);
        assert!(
            diffs.is_empty(),
            "{image}: {} bytes differ: {:?}",
            diffs.len(),
            &diffs[..diffs.len().min(24)]
        );
        let other = flat(&volume(media, end, "Other").plan);
        assert!(!differences(&other, &theirs).is_empty(), "{image}: control");
    }
}

/// Our check is clean on the blank volume and the reader opens it with
/// nothing in it; the descriptors are the same as the plan's bytes.
#[test]
fn a_blank_volume_opens_empty_and_checks_clean() {
    for (media, _, _) in MEDIA {
        let blank = volume(media, 0, "Blank");
        let end = blank.plan.end_sector;
        assert_eq!(end % u64::from(media.write_unit()), 0, "{media:?}");
        let source = Arc::new(MemSource::new(flat(&blank.plan)));
        let udf = mount_recorded(source.clone(), end - 1).unwrap();
        let root = udf.root();
        assert!(udf.lookup(root, "atlas").unwrap().is_none(), "{media:?}");
        let report = check_append(source, end - 1).unwrap();
        assert!(report.is_clean(), "{media:?}: {:?}", report.problems);
    }
}

fn files(a: &mut super::UdfAppend) {
    let root = a.volume().root();
    let times = NewTimes::default();
    let sub = a.create_dir(root, "atlas", &times).unwrap();
    for (parent, name, len, seed) in [
        (sub, "one.txt", 3000u64, 1u64),
        (sub, "mid.bin", 300_000, 2),
        (root, "tiny", 100, 3),
        (root, "empty", 0, 4),
    ] {
        let data = Data { len, seed };
        a.create_file(parent, name, Arc::new(DataSource(data)), len, &times)
            .unwrap();
    }
}

fn tree() -> Op {
    Op {
        name: "new",
        setup: vec![],
        steps: vec![
            Step::Folder("atlas".into()),
            Step::Create("atlas/one.txt".into(), Data { len: 3000, seed: 1 }),
            Step::Create(
                "atlas/mid.bin".into(),
                Data {
                    len: 300_000,
                    seed: 2,
                },
            ),
            Step::Create("tiny".into(), Data { len: 100, seed: 3 }),
            Step::Create("empty".into(), Data { len: 0, seed: 4 }),
        ],
        heavy: false,
    }
}

/// A first burn: the new volume and files in one plan, on every medium, and
/// then a second change list on top (padded to the write unit).
#[test]
fn files_on_a_new_volume_and_a_second_append() {
    for (media, _, _) in MEDIA {
        let blank = volume(media, 0, "Burn");
        let mut a = blank.open().unwrap();
        files(&mut a);
        let plan = blank.plan.clone().then(a.plan().unwrap()).unwrap();
        let unit = u64::from(media.write_unit());
        assert_eq!(plan.first_sector, 0);
        commit_on_unit(&blank.plan, unit, "blank volume");
        commit_on_unit(&plan, unit, "first burn");
        assert_eq!(plan.end_sector % unit, 0, "{media:?}: ends on a unit");
        let bytes = flat(&plan);
        let source = Arc::new(MemSource::new(bytes.clone()));
        let udf = mount_recorded(source.clone(), plan.end_sector - 1).unwrap();
        let diffs = ops::verify(&udf, &tree().after(), false, &[]);
        assert!(diffs.is_empty(), "{media:?}: {diffs:?}");
        let report = check_append(source, plan.end_sector - 1).unwrap();
        assert!(report.is_clean(), "{media:?}: {:?}", report.problems);

        // A second change list: a folder and a file, again ending on a unit.
        let mut image = bytes;
        image.resize(32768 * 2048, 0);
        let target = Arc::new(MemTarget::new(image));
        let b = mount_append(target.clone(), plan.end_sector - 1, plan.end_sector, 32768).unwrap();
        let mut b = b.with_write_unit(media.write_unit());
        let root = b.volume().root();
        let times = NewTimes::default();
        b.create_dir(root, "more", &times).unwrap();
        let data = Data { len: 5000, seed: 9 };
        b.create_file(root, "later.bin", Arc::new(DataSource(data)), 5000, &times)
            .unwrap();
        let second = b.plan().unwrap();
        assert_eq!(
            second.end_sector % unit,
            0,
            "{media:?}: second plan ends on a unit"
        );
        assert!(second.commit_sector >= second.first_sector);
        second.write_to(&*target).unwrap();
        let after = target.snapshot();
        let udf = mount_recorded(
            Arc::new(MemSource::new(after.clone())),
            second.end_sector - 1,
        )
        .unwrap();
        let root = udf.root();
        assert!(udf.lookup(root, "later.bin").unwrap().is_some());
        assert!(udf.lookup(root, "atlas").unwrap().is_some());
        let report = check_append(Arc::new(MemSource::new(after)), second.end_sector - 1).unwrap();
        assert!(report.is_clean(), "{media:?}: {:?}", report.problems);
    }
}

/// A plan on an existing disc with a write unit of 1 does not pad; with 16
/// it does, and a cut inside the padding opens the disc as it was.
#[test]
fn the_write_unit_pads_before_the_commit() {
    let (bytes, last) = super::tests_vat::disc("vat-cdr.img");
    for unit in [1u32, 16, 32] {
        let target = Arc::new(MemTarget::new(bytes.clone()));
        let a = mount_append(target.clone(), last, last + 1, 32768).unwrap();
        let mut a = a.with_write_unit(unit);
        let root = a.volume().root();
        let data = Data { len: 3000, seed: 5 };
        a.create_file(
            root,
            "f",
            Arc::new(DataSource(data)),
            3000,
            &NewTimes::default(),
        )
        .unwrap();
        let plan = a.plan().unwrap();
        assert_eq!(plan.end_sector % u64::from(unit), 0, "unit {unit}");
        commit_on_unit(&plan, u64::from(unit), "write-unit test");
        assert!(plan.commit_sector < plan.end_sector);
        // Everything before the commit but the data and entries is zeros: a
        // cut at any sector before the commit opens the old disc.
        for k in 0..plan.sectors() {
            let mut cut = bytes.clone();
            let mut left = k;
            let _ = plan.stream(1, &mut |chunk| {
                if left == 0 {
                    return Err(Error::Cancelled);
                }
                let at = usize::try_from(chunk.sector * 2048).unwrap();
                cut[at..at + chunk.data.len()].copy_from_slice(chunk.data);
                left -= 1;
                Ok(())
            });
            let udf = mount_recorded(Arc::new(MemSource::new(cut)), plan.first_sector + k - 1)
                .unwrap_or_else(|e| panic!("unit {unit}: cut after {k}: {e}"));
            assert!(
                udf.lookup(udf.root(), "f").unwrap().is_none(),
                "unit {unit}: cut after {k} shows the file"
            );
        }
    }
}

/// A cut of a first burn at every sector (a disc of 1024 sectors): before
/// the anchor nothing opens, from the anchor to the first VAT the disc is
/// unfinished, from the VAT it is the empty volume; with files in the plan,
/// every cut after the blank VAT opens as the empty volume until the last
/// sector, which makes the whole tree.
#[test]
fn a_cut_first_burn_is_unfinished_not_damaged() {
    for (media, _, _) in MEDIA {
        let mut p = NewVolume::new(media, "Cut", 1024);
        p.min_end = 0;
        let blank = new_volume(&p).unwrap();
        let blank_end = blank.plan.end_sector;
        let mut a = blank.open().unwrap();
        files(&mut a);
        let plan = blank.plan.clone().then(a.plan().unwrap()).unwrap();
        let total = plan.sectors();
        for k in 0..=total {
            let mut cut = vec![0u8; 1024 * 2048];
            let mut left = k;
            let _ = plan.stream(1, &mut |chunk| {
                if left == 0 {
                    return Err(Error::Cancelled);
                }
                let at = usize::try_from(chunk.sector * 2048).unwrap();
                cut[at..at + chunk.data.len()].copy_from_slice(chunk.data);
                left -= 1;
                Ok(())
            });
            let result = mount_recorded(Arc::new(MemSource::new(cut.clone())), k.max(1) - 1);
            if k < 257 {
                // No anchor yet: not a UDF disc, and not "unfinished".
                match &result {
                    Err(e) => assert!(!is_unfinished_disc(e), "{media:?}: cut {k}: {e}"),
                    Ok(_) => panic!("{media:?}: cut {k} opened"),
                }
            } else if k < blank_end {
                let e = result
                    .err()
                    .unwrap_or_else(|| panic!("{media:?}: cut {k} opened"));
                assert!(is_unfinished_disc(&e), "{media:?}: cut {k}: {e}");
            } else {
                let udf = result.unwrap_or_else(|e| panic!("{media:?}: cut {k}: {e}"));
                let has = udf.lookup(udf.root(), "atlas").unwrap().is_some();
                assert_eq!(has, k == total, "{media:?}: cut {k} of {total}");
                let report = check_append(Arc::new(MemSource::new(cut)), k - 1).unwrap();
                assert!(
                    report.is_clean(),
                    "{media:?}: cut {k}: {:?}",
                    report.problems
                );
            }
        }
    }
}

/// The refusals: a disc too small, a first track too long, and a damaged VAT
/// is still damage (control for the unfinished answer).
#[test]
fn refusals_and_damage_is_not_unfinished() {
    let tiny = NewVolume::new(BlankMedia::DvdR, "x", 200);
    assert!(matches!(new_volume(&tiny), Err(Error::NoSpace { .. })));
    let mut long = NewVolume::new(BlankMedia::CdR, "x", 1 << 20);
    long.min_end = 1 << 17;
    assert!(new_volume(&long).is_err());
    let blank = volume(BlankMedia::CdR, 0, "Dmg");
    let mut bytes = flat(&blank.plan);
    // Damage a byte the CRC covers, not the tag: a VAT that is not whole.
    let at = usize::try_from((blank.plan.end_sector - 1) * 2048).unwrap();
    bytes[at + 100] ^= 0xFF;
    let e = mount_recorded(Arc::new(MemSource::new(bytes)), blank.plan.end_sector - 1)
        .err()
        .unwrap();
    assert!(!is_unfinished_disc(&e), "damage said unfinished: {e}");
    // The same disc with the VAT's sector blank is unfinished.
    let mut bytes = flat(&blank.plan);
    bytes[at..at + 2048].fill(0);
    let e = mount_recorded(Arc::new(MemSource::new(bytes)), blank.plan.end_sector - 1)
        .err()
        .unwrap();
    assert!(is_unfinished_disc(&e), "{e}");
    // A VAT whose tag checksum byte, or whose identifier bytes, are damaged is damage too: the
    // sector still says "VAT file entry" (type 248) at its own block number. It is not a sector
    // that was never written.
    for (what, bytes_at) in [("tag checksum", at + 4), ("identifier", at)] {
        let mut bytes = flat(&blank.plan);
        bytes[bytes_at] ^= 0xFF;
        let e = mount_recorded(Arc::new(MemSource::new(bytes)), blank.plan.end_sector - 1)
            .err()
            .unwrap();
        assert!(
            !is_unfinished_disc(&e),
            "{what} damage said unfinished: {e}"
        );
    }
}

/// New volumes for the outside checkers (the kernel, `udfinfo`): the blank
/// volume, a first burn with files, that and a second change list, and a
/// first burn cut inside its files then recovered by an empty append, on
/// every medium, as `x4-x7-new-<medium>-<what>.img` with an `expect.json`
/// in `ATLAS_UDF_OUTSIDE_DIR`, each cut at its last sector.
/// Run: `cargo test --release --lib new_volume_outside_images -- --ignored`.
#[test]
#[ignore = "writes images for the outside checkers"]
fn new_volume_outside_images() {
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_UDF_OUTSIDE_DIR").unwrap());
    let empty = Op {
        name: "x7new",
        setup: vec![],
        steps: vec![],
        heavy: false,
    };
    for (media, name) in [
        (BlankMedia::CdR, "cdr"),
        (BlankMedia::DvdR, "dvdr"),
        (BlankMedia::BdR, "bdr"),
    ] {
        let dump = |what: &str, bytes: &[u8], op: &Op| {
            ops::dump(
                &dir,
                &format!("x4-x7-new-{name}-{what}"),
                "udf",
                bytes,
                &op.after(),
                &[],
            )
            .unwrap();
        };
        let blank = new_volume(&NewVolume::new(media, "AtlasNew", 32768)).unwrap();
        dump("blank", &flat(&blank.plan), &empty);

        let mut a = blank.open().unwrap();
        files(&mut a);
        let plan = blank.plan.clone().then(a.plan().unwrap()).unwrap();
        let bytes = flat(&plan);
        dump("files", &bytes, &tree());

        // A second change list.
        let mut image = bytes.clone();
        image.resize(32768 * 2048, 0);
        let target = Arc::new(MemTarget::new(image));
        let b = mount_append(target.clone(), plan.end_sector - 1, plan.end_sector, 32768).unwrap();
        let mut b = b.with_write_unit(media.write_unit());
        let root = b.volume().root();
        let times = NewTimes::default();
        let later = b.create_dir(root, "later", &times).unwrap();
        let data = Data { len: 5000, seed: 9 };
        b.create_file(later, "x", Arc::new(DataSource(data)), 5000, &times)
            .unwrap();
        let second = b.plan().unwrap();
        second.write_to(&*target).unwrap();
        let mut op2 = tree();
        op2.steps.extend([
            Step::Folder("later".into()),
            Step::Create("later/x".into(), data),
        ]);
        let end = usize::try_from(second.end_sector * 2048).unwrap();
        dump("files-2", &target.snapshot()[..end], &op2);

        // Cut inside the files, recovered by an empty append.
        let blank_end = blank.plan.end_sector;
        let k = blank_end + (plan.end_sector - blank_end) / 2;
        let mut cut = vec![0u8; 32768 * 2048];
        let mut left = k;
        let _ = plan.stream(1, &mut |chunk| {
            if left == 0 {
                return Err(Error::Cancelled);
            }
            let at = usize::try_from(chunk.sector * 2048).unwrap();
            cut[at..at + chunk.data.len()].copy_from_slice(chunk.data);
            left -= 1;
            Ok(())
        });
        let target = Arc::new(MemTarget::new(cut));
        let c = mount_append(target.clone(), k - 1, k, 32768).unwrap();
        let c = c.with_write_unit(media.write_unit());
        let recover = c.plan().unwrap();
        recover.write_to(&*target).unwrap();
        let end = usize::try_from(recover.end_sector * 2048).unwrap();
        dump("recovered", &target.snapshot()[..end], &empty);
    }
}

/// The first chunk of the commit starts on a unit (a drive pads a partly
/// written unit when it is flushed, so a commit that began inside one would
/// be refused), and nothing before it does the commit's work.
fn commit_on_unit(plan: &super::AppendPlan, unit: u64, what: &str) {
    let mut first = None;
    plan.stream(7, &mut |chunk| {
        if chunk.commit && first.is_none() {
            first = Some(chunk.sector);
        }
        Ok(())
    })
    .unwrap();
    let first = first.unwrap_or_else(|| panic!("{what}: no commit chunk"));
    assert_eq!(first, plan.commit_sector, "{what}");
    assert_eq!(first % unit, 0, "{what}: the commit starts inside a unit");
    assert_eq!(
        plan.end_sector % unit,
        0,
        "{what}: the plan ends inside a unit"
    );
}
