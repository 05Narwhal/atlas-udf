// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The append writer on write-once volumes: what is appended reads back, the
//! old VAT still opens the disc before the commit, and nothing below the
//! first writable sector changes.

use std::sync::Arc;

use atlas_fs_core::error::Result;
use atlas_fs_core::fs::{FileSystem, NewTimes};
use atlas_fs_core::io::block::{BlockSource, MemSource, MemTarget};
use atlas_fs_core::testkit::ops::{self, Data, Op, Step};

use super::mount_append;
use super::tests_ops::fixture;
use crate::{PartMap, mount_recorded, mount_with};

/// A file's bytes, from the test kit's pattern.
pub(super) struct DataSource(pub Data);

impl BlockSource for DataSource {
    fn len(&self) -> u64 {
        self.0.len
    }
    fn sector_size(&self) -> u32 {
        1
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.0.fill(offset, buf);
        Ok(())
    }
}

/// The write-once images: a whole one per medium and the cut ones, padded to
/// 64 MiB with the unrecorded tail a disc has.
pub(super) const IMAGES: [&str; 8] = [
    "cdr.img",
    "dvdr.img",
    "vat-cdr.img",
    "vat-cdr-1.50.img",
    "vat-cdr-2.00.img",
    "vat-dvdr.img",
    "vat-bdr.img",
    "vat-bdr-2.60.img",
];

/// The image as a drive holds it (a fixed capacity) and the last sector
/// recorded: the VAT's entry.
pub(super) fn disc(image: &str) -> (Vec<u8>, u64) {
    let mut bytes = fixture(image);
    let whole = 64usize << 20;
    if bytes.len() < whole {
        bytes.resize(whole, 0);
    }
    let (udf, _) = mount_with(Arc::new(MemSource::new(bytes.clone())), None).unwrap();
    let inner = &udf.inner;
    let last = inner
        .maps
        .iter()
        .find_map(|m| match m {
            PartMap::Virtual { under, vat } => match inner.maps.get(usize::from(*under)) {
                Some(PartMap::Physical { start, .. }) => {
                    Some(start / inner.bs + u64::from(vat.icb))
                }
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    (bytes, last)
}

fn d(len: u64, seed: u64) -> Data {
    Data { len, seed }
}

#[test]
fn appended_files_and_folders_read_back() {
    for image in IMAGES {
        let (bytes, last) = disc(image);
        let end = bytes.len() as u64 / 2048;
        let target = Arc::new(MemTarget::new(bytes.clone()));
        let mut a = mount_append(target.clone(), last, last + 1, end).unwrap();
        let root = a.volume().root();
        let times = NewTimes::default();
        let sub = a.create_dir(root, "atlas", &times).unwrap();
        let deep = a.create_dir(sub, "deep", &times).unwrap();
        let steps = vec![
            Step::Folder("atlas".into()),
            Step::Folder("atlas/deep".into()),
            Step::Create("atlas/one.txt".into(), d(3000, 1)),
            Step::Create("atlas/deep/big.bin".into(), d(5 << 20, 2)),
            Step::Create("tiny".into(), d(100, 3)),
            Step::Create("empty".into(), d(0, 4)),
            Step::Create("exact".into(), d(4096, 5)),
        ];
        for (path, data) in [
            (("atlas", "one.txt"), d(3000, 1)),
            (("deep", "big.bin"), d(5 << 20, 2)),
            (("", "tiny"), d(100, 3)),
            (("", "empty"), d(0, 4)),
            (("", "exact"), d(4096, 5)),
        ] {
            let parent = match path.0 {
                "atlas" => sub,
                "deep" => deep,
                _ => root,
            };
            a.create_file(parent, path.1, Arc::new(DataSource(data)), data.len, &times)
                .unwrap();
        }
        let plan = a.plan().unwrap();
        assert_eq!(plan.first_sector, last + 1, "{image}");
        plan.write_to(&*target).unwrap();
        // Nothing below the plan changed.
        let after = target.snapshot();
        let below = usize::try_from((last + 1) * 2048).unwrap();
        assert_eq!(&after[..below], &bytes[..below], "{image}: below the plan");
        let tail = usize::try_from(plan.end_sector * 2048).unwrap();
        assert_eq!(&after[tail..], &bytes[tail..], "{image}: past the plan");
        let op = Op {
            name: "append",
            setup: vec![],
            steps,
            heavy: false,
        };
        let udf = mount_recorded(Arc::new(MemSource::new(after)), plan.end_sector - 1).unwrap();
        let diffs = ops::verify(&udf, &op.after(), false, &[]);
        assert!(diffs.is_empty(), "{image}: {diffs:?}");
    }
}

/// One change list on a write-once image: a folder, files in it and in the
/// root. Returns the plan (nothing written) and the first node's parent.
fn first_plan(target: &Arc<MemTarget>, last: u64, end: u64) -> super::AppendPlan {
    let mut a = mount_append(target.clone(), last, last + 1, end).unwrap();
    let root = a.volume().root();
    let times = NewTimes::default();
    let sub = a.create_dir(root, "atlas", &times).unwrap();
    for (parent, name, data) in [
        (sub, "one.txt", d(3000, 1)),
        (sub, "mid.bin", d(300_000, 2)),
        (root, "tiny", d(100, 3)),
        (root, "empty", d(0, 4)),
    ] {
        a.create_file(parent, name, Arc::new(DataSource(data)), data.len, &times)
            .unwrap();
    }
    a.plan().unwrap()
}

/// The disc after the first `sectors` sectors of the plan reached it.
fn prefix(base: &[u8], plan: &super::AppendPlan, sectors: u64) -> Vec<u8> {
    let mut out = base.to_vec();
    let ss = u64::from(plan.sector_size);
    let mut left = sectors;
    let _ = plan.stream(1, &mut |chunk| {
        if left == 0 {
            return Err(atlas_fs_core::error::Error::Cancelled);
        }
        let at = usize::try_from(chunk.sector * ss).unwrap();
        out[at..at + chunk.data.len()].copy_from_slice(chunk.data);
        left -= 1;
        Ok(())
    });
    out
}

/// A cut after any sector of the plan leaves the disc as it was; the whole
/// plan makes the change. (Both: the reader opens the last whole VAT.)
#[test]
fn a_cut_plan_leaves_the_old_disc_and_a_whole_one_the_new() {
    for image in [
        "cdr.img",
        "vat-dvdr.img",
        "vat-cdr-2.00.img",
        "vat-cdr-1.50.img",
    ] {
        let (bytes, last) = disc(image);
        let end = bytes.len() as u64 / 2048;
        let target = Arc::new(MemTarget::new(bytes.clone()));
        let plan = first_plan(&target, last, end);
        let total = plan.sectors();
        let mut cuts: Vec<u64> = (0..total).collect();
        if cuts.len() > 150 {
            cuts = (0..64)
                .chain((64..total).step_by(37))
                .chain([total - 1])
                .collect();
        }
        for k in cuts {
            let cut = prefix(&bytes, &plan, k);
            let report = super::check_append(
                Arc::new(MemSource::new(cut.clone())),
                plan.first_sector + k - 1,
            )
            .unwrap_or_else(|e| panic!("{image}: check after {k} sectors: {e}"));
            assert!(
                report.is_clean(),
                "{image}: cut after {k} of {total} sectors: {:?}",
                report.problems
            );
            let udf = mount_recorded(Arc::new(MemSource::new(cut)), plan.first_sector + k - 1)
                .unwrap_or_else(|e| panic!("{image}: cut after {k} sectors: {e}"));
            let root = udf.root();
            assert!(
                udf.lookup(root, "atlas").unwrap().is_none()
                    && udf.lookup(root, "tiny").unwrap().is_none(),
                "{image}: cut after {k} of {total} sectors shows the change"
            );
        }
        let whole = prefix(&bytes, &plan, total);
        let udf = mount_recorded(Arc::new(MemSource::new(whole)), plan.end_sector - 1).unwrap();
        let op = Op {
            name: "append",
            setup: vec![],
            steps: vec![
                Step::Folder("atlas".into()),
                Step::Create("atlas/one.txt".into(), d(3000, 1)),
                Step::Create("atlas/mid.bin".into(), d(300_000, 2)),
                Step::Create("tiny".into(), d(100, 3)),
                Step::Create("empty".into(), d(0, 4)),
            ],
            heavy: false,
        };
        assert!(
            ops::verify(&udf, &op.after(), false, &[]).is_empty(),
            "{image}"
        );
    }
}

/// A second change list on the result of the first: a file into the folder
/// the first one made, one in the root, a new folder; the first one's files
/// are all still there and the old VAT is linked as the previous one.
#[test]
fn a_second_plan_appends_to_the_first() {
    for image in ["cdr.img", "vat-bdr-2.60.img", "vat-cdr-1.50.img"] {
        let (bytes, last) = disc(image);
        let end = bytes.len() as u64 / 2048;
        let target = Arc::new(MemTarget::new(bytes));
        let plan = first_plan(&target, last, end);
        plan.write_to(&*target).unwrap();
        let mut a =
            mount_append(target.clone(), plan.end_sector - 1, plan.end_sector, end).unwrap();
        let root = a.volume().root();
        let atlas = a.volume().lookup(root, "atlas").unwrap().unwrap();
        let times = NewTimes::default();
        a.create_file(
            atlas,
            "two.txt",
            Arc::new(DataSource(d(70_000, 7))),
            70_000,
            &times,
        )
        .unwrap();
        let later = a.create_dir(root, "later", &times).unwrap();
        a.create_file(later, "x", Arc::new(DataSource(d(5, 8))), 5, &times)
            .unwrap();
        assert!(
            a.create_file(root, "tiny", Arc::new(DataSource(d(1, 1))), 1, &times)
                .is_err(),
            "a name that exists"
        );
        assert!(
            a.create_file(root, "TINY", Arc::new(DataSource(d(1, 1))), 1, &times)
                .is_err(),
            "a name that differs in case only, as X4's writer and the reader's lookup have it"
        );
        let plan2 = a.plan().unwrap();
        assert_eq!(plan2.first_sector, plan.end_sector);
        plan2.write_to(&*target).unwrap();
        let udf = mount_recorded(
            Arc::new(MemSource::new(target.snapshot())),
            plan2.end_sector - 1,
        )
        .unwrap();
        let op = Op {
            name: "append2",
            setup: vec![],
            steps: vec![
                Step::Folder("atlas".into()),
                Step::Create("atlas/one.txt".into(), d(3000, 1)),
                Step::Create("atlas/mid.bin".into(), d(300_000, 2)),
                Step::Create("atlas/two.txt".into(), d(70_000, 7)),
                Step::Create("tiny".into(), d(100, 3)),
                Step::Create("empty".into(), d(0, 4)),
                Step::Folder("later".into()),
                Step::Create("later/x".into(), d(5, 8)),
            ],
            heavy: false,
        };
        let diffs = ops::verify(&udf, &op.after(), false, &[]);
        assert!(diffs.is_empty(), "{image}: {diffs:?}");
    }
}

/// Images for the outside checkers: each write-once image after one change
/// list and after two, cut at their last sector (what a drive holds) and
/// written as `x4-x7-<name>[-2].img` with an `expect.json` into
/// `ATLAS_UDF_OUTSIDE_DIR`.
/// Run: `cargo test --release --lib vat_outside_images -- --ignored`.
#[test]
#[ignore = "writes images for the outside checkers"]
fn vat_outside_images() {
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_UDF_OUTSIDE_DIR").unwrap());
    for image in [
        "cdr.img",
        "dvdr.img",
        "vat-cdr-1.50.img",
        "vat-cdr-2.00.img",
        "vat-bdr-2.60.img",
    ] {
        let name = image.trim_end_matches(".img");
        let (bytes, last) = disc(image);
        let end = bytes.len() as u64 / 2048;
        let target = Arc::new(MemTarget::new(bytes));
        let plan = first_plan(&target, last, end);
        plan.write_to(&*target).unwrap();
        let steps1 = vec![
            Step::Folder("atlas".into()),
            Step::Create("atlas/one.txt".into(), d(3000, 1)),
            Step::Create("atlas/mid.bin".into(), d(300_000, 2)),
            Step::Create("tiny".into(), d(100, 3)),
            Step::Create("empty".into(), d(0, 4)),
        ];
        let cut = |end_sector: u64, bytes: Vec<u8>| {
            bytes[..usize::try_from(end_sector * 2048).unwrap()].to_vec()
        };
        let op1 = Op {
            name: "x7",
            setup: vec![],
            steps: steps1.clone(),
            heavy: false,
        };
        ops::dump(
            &dir,
            &format!("x4-x7-{name}"),
            "udf",
            &cut(plan.end_sector, target.snapshot()),
            &op1.after(),
            &[],
        )
        .unwrap();
        let mut a =
            mount_append(target.clone(), plan.end_sector - 1, plan.end_sector, end).unwrap();
        let root = a.volume().root();
        let atlas = a.volume().lookup(root, "atlas").unwrap().unwrap();
        let times = NewTimes::default();
        a.create_file(
            atlas,
            "two.txt",
            Arc::new(DataSource(d(70_000, 7))),
            70_000,
            &times,
        )
        .unwrap();
        let later = a.create_dir(root, "later", &times).unwrap();
        a.create_file(later, "x", Arc::new(DataSource(d(5, 8))), 5, &times)
            .unwrap();
        let plan2 = a.plan().unwrap();
        plan2.write_to(&*target).unwrap();
        let mut steps2 = steps1;
        steps2.extend([
            Step::Create("atlas/two.txt".into(), d(70_000, 7)),
            Step::Folder("later".into()),
            Step::Create("later/x".into(), d(5, 8)),
        ]);
        let op2 = Op {
            name: "x7b",
            setup: vec![],
            steps: steps2,
            heavy: false,
        };
        ops::dump(
            &dir,
            &format!("x4-x7-{name}-2"),
            "udf",
            &cut(plan2.end_sector, target.snapshot()),
            &op2.after(),
            &[],
        )
        .unwrap();
    }
}

/// The big-table image for the outside checkers (`x4-x7-many.img`).
#[test]
#[ignore = "writes images for the outside checkers"]
fn vat_outside_many() {
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_UDF_OUTSIDE_DIR").unwrap());
    for image in ["cdr.img", "vat-bdr-2.60.img", "vat-cdr-1.50.img"] {
        let name = image.trim_end_matches(".img");
        let (bytes, last) = disc(image);
        let end = bytes.len() as u64 / 2048;
        let target = Arc::new(MemTarget::new(bytes));
        let (plan, steps) = many_plan(&target, last, end, 1000);
        plan.write_to(&*target).unwrap();
        let op = Op {
            name: "x7many",
            setup: vec![],
            steps,
            heavy: false,
        };
        ops::dump(
            &dir,
            &format!("x4-x7-many-{name}"),
            "udf",
            &target.snapshot()[..usize::try_from(plan.end_sector * 2048).unwrap()],
            &op.after(),
            &[],
        )
        .unwrap();
    }
}

/// The plan never starts on the old VAT's entry: the commit point of the
/// disc as it is.
#[test]
fn a_plan_may_not_start_on_the_old_vat() {
    let (bytes, last) = disc("cdr.img");
    let end = bytes.len() as u64 / 2048;
    let target = Arc::new(MemTarget::new(bytes));
    assert!(mount_append(target.clone(), last, last, end).is_err());
    assert!(mount_append(target.clone(), last, last - 1, end).is_err());
    assert!(mount_append(target, last, last + 1, end).is_ok());
}

/// A folder of `n` files, each from 0 to 2800 bytes: the table outgrows one
/// block, the folder's records outgrow the entry, and every create looks
/// the name up in the folder's name set. Returns the plan and the steps.
pub(super) fn many_plan(
    target: &Arc<MemTarget>,
    last: u64,
    end: u64,
    n: u64,
) -> (super::AppendPlan, Vec<Step>) {
    let mut a = mount_append(target.clone(), last, last + 1, end).unwrap();
    let root = a.volume().root();
    let times = NewTimes::default();
    let dir = a.create_dir(root, "many", &times).unwrap();
    let mut steps = vec![Step::Folder("many".into())];
    let started = std::time::Instant::now();
    for i in 0..n {
        let data = d((i % 5) * 700, i + 100);
        let name = format!("f{i:05}");
        a.create_file(dir, &name, Arc::new(DataSource(data)), data.len, &times)
            .unwrap();
        steps.push(Step::Create(format!("many/{name}"), data));
    }
    // Rule 11: a create is a hash lookup, not a scan of the folder (1000
    // creates took 1 ms on the build machine; the bound is generous).
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "{n} creates took {:?}",
        started.elapsed()
    );
    assert!(
        a.create_file(dir, "f00007", Arc::new(DataSource(d(1, 1))), 1, &times)
            .is_err(),
        "a name that exists"
    );
    (a.plan().unwrap(), steps)
}

/// A table larger than one block (its own blocks, below the entry), and a
/// folder whose records fill several blocks, read back; a second plan
/// adds to the folder, which keeps the first one's virtual blocks.
#[test]
fn a_table_of_many_blocks_and_a_big_folder() {
    for image in ["cdr.img", "vat-cdr-1.50.img"] {
        many_blocks(image);
    }
}
fn many_blocks(image: &str) {
    let (bytes, last) = disc(image);
    let end = bytes.len() as u64 / 2048;
    let target = Arc::new(MemTarget::new(bytes));
    let (plan, mut steps) = many_plan(&target, last, end, 1000);
    plan.write_to(&*target).unwrap();
    let check = |steps: &[Step], at: u64| {
        let udf = mount_recorded(Arc::new(MemSource::new(target.snapshot())), at).unwrap();
        let op = Op {
            name: "many",
            setup: vec![],
            steps: steps.to_vec(),
            heavy: false,
        };
        let diffs = ops::verify(&udf, &op.after(), false, &[]);
        assert!(diffs.is_empty(), "{diffs:?}");
    };
    check(&steps, plan.end_sector - 1);
    let vat_before = {
        let (u, _) = mount_with(
            Arc::new(MemSource::new(target.snapshot())),
            Some(plan.end_sector - 1),
        )
        .unwrap();
        u.inner
            .maps
            .iter()
            .find_map(|m| match m {
                PartMap::Virtual { vat, .. } => Some(vat.table.len()),
                _ => None,
            })
            .unwrap()
    };
    // Second plan: more names in the same folder.
    let mut a = mount_append(target.clone(), plan.end_sector - 1, plan.end_sector, end).unwrap();
    let root = a.volume().root();
    let dir = a.volume().lookup(root, "many").unwrap().unwrap();
    let times = NewTimes::default();
    for i in 1000..1010u64 {
        let data = d(10, i);
        let name = format!("f{i:05}");
        a.create_file(dir, &name, Arc::new(DataSource(data)), data.len, &times)
            .unwrap();
        steps.push(Step::Create(format!("many/{name}"), data));
    }
    assert!(
        a.create_file(dir, "f00999", Arc::new(DataSource(d(1, 1))), 1, &times)
            .is_err()
    );
    let plan2 = a.plan().unwrap();
    plan2.write_to(&*target).unwrap();
    check(&steps, plan2.end_sector - 1);
    let (u, _) = mount_with(
        Arc::new(MemSource::new(target.snapshot())),
        Some(plan2.end_sector - 1),
    )
    .unwrap();
    let vat_after = u
        .inner
        .maps
        .iter()
        .find_map(|m| match m {
            PartMap::Virtual { vat, .. } => Some(vat.table.len()),
            _ => None,
        })
        .unwrap();
    // 10 new entries, one new virtual block for the longer folder at most.
    assert!(
        vat_after <= vat_before + 10 + 1,
        "the table grew {} -> {}",
        vat_before,
        vat_after
    );
}

/// `write_image` leaves the image ending at the VAT, and the volume opens
/// from the image alone (no hint: the end of the source is the last
/// recorded sector), twice over.
#[test]
fn an_image_written_with_write_image_ends_at_its_vat() {
    for image in ["cdr.img", "vat-bdr-2.60.img", "vat-cdr-1.50.img"] {
        let (bytes, last) = disc(image);
        let end = bytes.len() as u64 / 2048;
        let target = Arc::new(MemTarget::new(bytes));
        let plan = first_plan(&target, last, end);
        plan.write_image(&*target).unwrap();
        assert_eq!(target.len(), plan.end_sector * 2048, "{image}");
        let udf = mount_with(Arc::new(MemSource::new(target.snapshot())), None)
            .unwrap()
            .0;
        assert!(
            udf.lookup(udf.root(), "atlas").unwrap().is_some(),
            "{image}"
        );
        let mut a =
            mount_append(target.clone(), plan.end_sector - 1, plan.end_sector, end).unwrap();
        let root = a.volume().root();
        a.create_dir(root, "more", &NewTimes::default()).unwrap();
        let plan2 = a.plan().unwrap();
        plan2.write_image(&*target).unwrap();
        assert_eq!(target.len(), plan2.end_sector * 2048, "{image}");
        let udf = mount_with(Arc::new(MemSource::new(target.snapshot())), None)
            .unwrap()
            .0;
        assert!(udf.lookup(udf.root(), "more").unwrap().is_some(), "{image}");
    }
}

/// A plan for a drive: the commit starts on a write unit and the plan ends on one with the VAT's
/// entry as its last sector, so the flush before the commit leaves the next writable address where
/// the plan expects it. The image reads back as before, on both VAT forms and every medium.
#[test]
fn a_unit_aligned_plan_commits_on_a_unit_and_ends_on_one() {
    for image in IMAGES {
        for unit in [16u32, 32] {
            let u = u64::from(unit);
            let (bytes, last) = disc(image);
            let end = bytes.len() as u64 / 2048;
            let target = Arc::new(MemTarget::new(bytes));
            let mut a = mount_append(target.clone(), last, last + 1, end)
                .unwrap()
                .with_write_unit(unit);
            let root = a.volume().root();
            let times = NewTimes::default();
            for (name, data) in [
                ("one", d(3000, 1)),
                ("two", d(70_000, 2)),
                ("none", d(0, 3)),
            ] {
                a.create_file(root, name, Arc::new(DataSource(data)), data.len, &times)
                    .unwrap();
            }
            let plan = a.plan().unwrap();
            assert_eq!(plan.commit_sector % u, 0, "{image} {unit}: commit");
            assert_eq!(plan.end_sector % u, 0, "{image} {unit}: end");
            assert!(
                plan.end_sector - plan.commit_sector >= 2,
                "{image}: table and entry"
            );
            plan.write_to(&*target).unwrap();
            let udf = mount_recorded(
                Arc::new(MemSource::new(target.snapshot())),
                plan.end_sector - 1,
            )
            .unwrap();
            for name in ["one", "two", "none"] {
                assert!(
                    udf.lookup(udf.root(), name).is_ok(),
                    "{image} {unit}: {name}"
                );
            }
        }
    }
}
