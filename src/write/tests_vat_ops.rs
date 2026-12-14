// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Overwrite, rename and remove on a write-once volume, as appends: each
//! leaves a disc our check passes and our reader reads as the tree the steps
//! make, a cut at every write leaves the old tree or the new one in full,
//! and the refusals leave the change list as it was.

use std::collections::HashMap;
use std::sync::Arc;

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::fs::{FileSystem, NewTimes, NodeId};
use atlas_fs_core::io::block::{BlockTarget, MemSource, MemTarget};
use atlas_fs_core::testkit::ops::{self, Data, Op, Step, find};
use atlas_fs_core::testkit::{CutMode, run_crash_cuts};

use super::tests_vat::{DataSource, disc};
use super::{AppendPlan, UdfAppend, check_append, mount_append};
use crate::mount_recorded;

const IMAGES: [&str; 4] = [
    "cdr.img",
    "vat-dvdr.img",
    "vat-bdr-2.60.img",
    "vat-cdr-1.50.img",
];

fn d(len: u64, seed: u64) -> Data {
    Data { len, seed }
}

/// What the volume holds before the operations under test.
fn base_steps() -> Vec<Step> {
    vec![
        Step::Folder("atlas".into()),
        Step::Folder("atlas/deep".into()),
        Step::Folder("box".into()),
        Step::Create("atlas/one.txt".into(), d(3000, 1)),
        Step::Create("atlas/deep/big.bin".into(), d(300_000, 2)),
        Step::Create("tiny".into(), d(100, 3)),
        Step::Create("empty".into(), d(0, 4)),
        Step::Create("exact".into(), d(4096, 5)),
    ]
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

type Staged = HashMap<String, NodeId>;

fn resolve(a: &UdfAppend, staged: &Staged, path: &str) -> Result<NodeId> {
    match staged.get(path) {
        Some(n) => Ok(*n),
        None if path.is_empty() => Ok(a.volume().root()),
        None => find(a.volume(), path),
    }
}

/// Does one step on a change list (names of the disc, or folders this list
/// made, by path).
fn apply(a: &mut UdfAppend, staged: &mut Staged, step: &Step) -> Result<()> {
    let times = NewTimes::default();
    match step {
        Step::Folder(p) => {
            let (parent, name) = split(p);
            let parent = resolve(a, staged, parent)?;
            let node = a.create_dir(parent, name, &times)?;
            staged.insert(p.clone(), node);
            Ok(())
        }
        Step::Create(p, data) => {
            let (parent, name) = split(p);
            let parent = resolve(a, staged, parent)?;
            let source = Arc::new(DataSource(*data));
            a.create_file(parent, name, source, data.len, &times)
                .map(|_| ())
        }
        Step::Overwrite(p, data) => {
            let node = resolve(a, staged, p)?;
            a.overwrite(node, Arc::new(DataSource(*data)), data.len, &times)
        }
        Step::Remove(p) => {
            let (parent, name) = split(p);
            let parent = resolve(a, staged, parent)?;
            a.remove(parent, name)
        }
        Step::Rename(from, to) => {
            let (fp, fname) = split(from);
            let (tp, tname) = split(to);
            let (fp, tp) = (resolve(a, staged, fp)?, resolve(a, staged, tp)?);
            a.rename(fp, fname, tp, tname)
        }
    }
}

fn commit(target: &Arc<MemTarget>, last: u64, end: u64, steps: &[Step]) -> Result<AppendPlan> {
    let mut a = mount_append(target.clone(), last, last + 1, end)?;
    let mut staged = Staged::new();
    for step in steps {
        apply(&mut a, &mut staged, step)?;
    }
    a.plan()
}

struct Base {
    bytes: Vec<u8>,
    last: u64,
    end: u64,
    /// The disc's own top level names, which no step knows of.
    ignore: Vec<String>,
}

/// `image` with the base tree written as one change list.
fn base(image: &str) -> Base {
    let (bytes, last) = disc(image);
    let end = bytes.len() as u64 / 2048;
    let ignore = {
        let udf = mount_recorded(Arc::new(MemSource::new(bytes.clone())), last).unwrap();
        ops::top_names(&udf).unwrap()
    };
    let target = Arc::new(MemTarget::new(bytes));
    let plan = commit(&target, last, end, &base_steps()).unwrap();
    plan.write_to(&*target).unwrap();
    Base {
        bytes: target.snapshot(),
        last: plan.end_sector - 1,
        end,
        ignore,
    }
}

fn problems(bytes: &[u8], last: u64) -> Vec<String> {
    check_append(Arc::new(MemSource::new(bytes.to_vec())), last)
        .unwrap()
        .problems
        .iter()
        .map(|p| format!("{:?}: {}", p.kind, p.message))
        .collect()
}

fn tree_after(setup: &[Step], steps: &[Step]) -> atlas_fs_core::testkit::ops::Tree {
    Op {
        name: "ops",
        setup: setup.to_vec(),
        steps: steps.to_vec(),
        heavy: false,
    }
    .after()
}

fn scenarios() -> Vec<(&'static str, Vec<Step>)> {
    vec![
        (
            "overwrite",
            vec![
                Step::Overwrite("atlas/one.txt".into(), d(70_000, 11)),
                Step::Overwrite("tiny".into(), d(5000, 12)),
                Step::Overwrite("exact".into(), d(50, 13)),
                Step::Overwrite("empty".into(), d(10, 14)),
                Step::Overwrite("atlas/deep/big.bin".into(), d(0, 15)),
            ],
        ),
        (
            "remove",
            vec![
                Step::Remove("tiny".into()),
                Step::Remove("atlas/one.txt".into()),
                Step::Remove("empty".into()),
                Step::Remove("atlas/deep/big.bin".into()),
                Step::Remove("atlas/deep".into()),
                Step::Remove("box".into()),
            ],
        ),
        (
            "rename",
            vec![
                Step::Rename("tiny".into(), "tiny2".into()),
                Step::Rename("atlas/one.txt".into(), "one.txt".into()),
                Step::Rename("atlas/deep".into(), "deep".into()),
                Step::Rename("exact".into(), "EXACT".into()),
                Step::Rename("box".into(), "atlas/box".into()),
            ],
        ),
        (
            "mixed",
            vec![
                Step::Overwrite("atlas/one.txt".into(), d(9000, 21)),
                Step::Rename("atlas/one.txt".into(), "atlas/two.txt".into()),
                Step::Remove("tiny".into()),
                Step::Create("tiny".into(), d(7, 77)),
                Step::Folder("new".into()),
                Step::Create("new/f".into(), d(2500, 78)),
                Step::Remove("exact".into()),
            ],
        ),
    ]
}

/// Every kind of operation, on every write-once image: the check is clean,
/// the tree is what the steps make, and nothing below the plan changed.
#[test]
fn overwrite_rename_and_remove_leave_a_clean_disc() {
    for image in IMAGES {
        for (name, steps) in scenarios() {
            let b = base(image);
            let target = Arc::new(MemTarget::new(b.bytes.clone()));
            let plan = commit(&target, b.last, b.end, &steps)
                .unwrap_or_else(|e| panic!("{image} / {name}: {e}"));
            plan.write_to(&*target).unwrap();
            let after = target.snapshot();
            let below = usize::try_from((b.last + 1) * 2048).unwrap();
            assert_eq!(&after[..below], &b.bytes[..below], "{image} / {name}");
            let last = plan.end_sector - 1;
            let found = problems(&after, last);
            assert!(found.is_empty(), "{image} / {name}: {found:?}");
            let udf = mount_recorded(Arc::new(MemSource::new(after)), last).unwrap();
            let want = tree_after(&base_steps(), &steps);
            let diffs = ops::verify(&udf, &want, true, &b.ignore);
            assert!(diffs.is_empty(), "{image} / {name}: {diffs:?}");
        }
    }
}

/// A second list after the first, then a third that undoes some of it.
#[test]
fn lists_follow_one_another() {
    let b = base("cdr.img");
    let target = Arc::new(MemTarget::new(b.bytes.clone()));
    let mut last = b.last;
    let mut done = base_steps();
    let lists = [
        vec![
            Step::Overwrite("atlas/deep/big.bin".into(), d(40_000, 31)),
            Step::Rename("atlas/deep".into(), "deep".into()),
        ],
        vec![
            Step::Remove("deep/big.bin".into()),
            Step::Overwrite("deep".into(), d(1, 1)),
        ],
        vec![
            Step::Remove("deep".into()),
            Step::Create("deep".into(), d(33, 32)),
            Step::Rename("tiny".into(), "box/tiny".into()),
        ],
    ];
    for (i, steps) in lists.iter().enumerate() {
        let plan = commit(&target, last, b.end, steps);
        if i == 1 {
            // A file's overwrite cannot name a folder.
            assert!(plan.is_err(), "overwriting a folder was accepted");
            let steps = &steps[..1];
            let plan = commit(&target, last, b.end, steps).unwrap();
            plan.write_to(&*target).unwrap();
            last = plan.end_sector - 1;
            done.extend_from_slice(steps);
        } else {
            let plan = plan.unwrap();
            plan.write_to(&*target).unwrap();
            last = plan.end_sector - 1;
            done.extend_from_slice(steps);
        }
        let after = target.snapshot();
        let found = problems(&after, last);
        assert!(found.is_empty(), "list {i}: {found:?}");
        let udf = mount_recorded(Arc::new(MemSource::new(after)), last).unwrap();
        let want = tree_after(&[], &done);
        let diffs = ops::verify(&udf, &want, true, &b.ignore);
        assert!(diffs.is_empty(), "list {i}: {diffs:?}");
    }
}

/// Virtual blocks an earlier change list freed are used again: a list that
/// makes 12 files, one that removes them and one that makes 12 others leave
/// the table the length the first list did (it grew by 12 every time before).
#[test]
fn freed_virtual_blocks_are_used_again() {
    for image in IMAGES {
        let b = base(image);
        let target = Arc::new(MemTarget::new(b.bytes.clone()));
        let mut last = b.last;
        let mut done = base_steps();
        let make = |tag: &str| -> Vec<Step> {
            (0..12)
                .map(|i| Step::Create(format!("{tag}{i}"), d(30 + i, 200 + i)))
                .collect()
        };
        let lists = [
            make("a"),
            (0..12).map(|i| Step::Remove(format!("a{i}"))).collect(),
            make("b"),
        ];
        let mut lens = Vec::new();
        for (i, steps) in lists.iter().enumerate() {
            let plan = commit(&target, last, b.end, steps)
                .unwrap_or_else(|e| panic!("{image} list {i}: {e}"));
            plan.write_to(&*target).unwrap();
            last = plan.end_sector - 1;
            done.extend_from_slice(steps);
            let after = target.snapshot();
            let found = problems(&after, last);
            assert!(found.is_empty(), "{image} list {i}: {found:?}");
            let udf = mount_recorded(Arc::new(MemSource::new(after)), last).unwrap();
            let diffs = ops::verify(&udf, &tree_after(&[], &done), true, &b.ignore);
            assert!(diffs.is_empty(), "{image} list {i}: {diffs:?}");
            lens.push(
                mount_append(target.clone(), last, last + 1, b.end)
                    .unwrap()
                    .table_len_for_test(),
            );
        }
        assert!(lens[1] >= lens[0], "{image}: {lens:?}");
        assert_eq!(lens[2], lens[1], "{image}: the table grew: {lens:?}");
    }
}

/// What a cut leaves: the old tree or the new one in full, the check clean
/// either way.
fn judge(
    bytes: &[u8],
    first: u64,
    old: &[Step],
    new: &[Step],
    ignore: &[String],
) -> Result<bool, String> {
    let last = last_written(bytes, first);
    let udf = mount_recorded(Arc::new(MemSource::new(bytes.to_vec())), last)
        .map_err(|e| format!("mount: {e}"))?;
    let is_old = ops::verify(&udf, &tree_after(&[], old), true, ignore).is_empty();
    let is_new = ops::verify(&udf, &tree_after(old, new), true, ignore).is_empty();
    if !is_old && !is_new {
        return Err("the tree is neither the old nor the new one".into());
    }
    let found = problems(bytes, last);
    if !found.is_empty() {
        return Err(format!("check: {found:?}"));
    }
    Ok(is_new && !is_old)
}

/// The last sector with anything in it (at or above `first - 1`).
fn last_written(bytes: &[u8], first: u64) -> u64 {
    let ss = 2048usize;
    for s in (first..(bytes.len() / ss) as u64).rev() {
        let at = usize::try_from(s).unwrap() * ss;
        if bytes[at..at + ss].iter().any(|&b| b != 0) {
            return s;
        }
    }
    first - 1
}

/// What a drive's next append does with a cut disc: the next change list
/// (here an empty one) puts a fresh VAT after whatever the cut left.
fn recover(bytes: &[u8], first: u64, end: u64) -> Result<Vec<u8>, String> {
    let last = last_written(bytes, first);
    let target = Arc::new(MemTarget::new(bytes.to_vec()));
    let plan = mount_append(target.clone(), last, last + 1, end)
        .and_then(|a| a.plan())
        .map_err(|e| format!("recover: {e}"))?;
    plan.write_to(&*target)
        .map_err(|e| format!("recover: {e}"))?;
    Ok(target.snapshot())
}

/// A power cut at every write of each kind of change list, all three ways a
/// device can fail: the disc opens at the old VAT or the new one.
#[test]
fn every_cut_of_an_overwrite_rename_or_remove_leaves_a_whole_disc() {
    for image in IMAGES {
        let b = base(image);
        for (name, steps) in scenarios() {
            for mode in [CutMode::Fail, CutMode::DropSilently, CutMode::TearSector] {
                let result = run_crash_cuts(
                    mode,
                    &mut || b.bytes.clone(),
                    &mut |target: Arc<dyn BlockTarget>| {
                        let mut a = mount_append(target.clone(), b.last, b.last + 1, b.end)?;
                        let mut staged = Staged::new();
                        for step in &steps {
                            apply(&mut a, &mut staged, step)?;
                        }
                        a.plan()?.write_to(&*target)
                    },
                    &mut |after, bytes: &[u8]| {
                        let at = |e: String| format!("{e} (after {after} writes)");
                        let (old, new) = (base_steps(), &steps);
                        let first = b.last + 1;
                        let is_new = judge(bytes, first, &old, new, &b.ignore).map_err(at)?;
                        // The next append recovers the disc: the same tree.
                        let again = recover(bytes, first, b.end).map_err(at)?;
                        let now = judge(&again, first, &old, new, &b.ignore)
                            .map_err(|e| format!("{e} (recovered, after {after} writes)"))?;
                        if now != is_new {
                            return Err(format!(
                                "recovery changed the tree (after {after} writes)"
                            ));
                        }
                        if let (Ok(dir), CutMode::Fail) =
                            (std::env::var("ATLAS_UDF_OUTSIDE_DIR"), mode)
                        {
                            let none: Vec<Step> = Vec::new();
                            let steps = if is_new { new } else { &none };
                            let cut_image =
                                &again[..usize::try_from((last_written(&again, first) + 1) * 2048)
                                    .unwrap()];
                            ops::dump(
                                std::path::Path::new(&dir),
                                &format!("x7r-{}-{name}-{after}", image.trim_end_matches(".img")),
                                "udf",
                                cut_image,
                                &tree_after(&base_steps(), steps),
                                &[],
                            )
                            .map_err(|e| e.to_string())?;
                        }
                        Ok(())
                    },
                )
                .unwrap();
                assert!(
                    result.is_clean(),
                    "{image} / {name} / {mode:?}: {result} ({} writes)",
                    result.writes
                );
                assert!(result.writes > 2, "{image} / {name}: the cuts saw nothing");
            }
        }
    }
}

/// A refusal leaves the change list as it was: the list that follows it
/// still plans a clean disc.
#[test]
fn refusals_leave_the_change_list_as_it_was() {
    let b = base("cdr.img");
    let target = Arc::new(MemTarget::new(b.bytes.clone()));
    let mut a = mount_append(target.clone(), b.last, b.last + 1, b.end).unwrap();
    let times = NewTimes::default();
    let root = a.volume().root();
    let atlas = find(a.volume(), "atlas").unwrap();
    let deep = find(a.volume(), "atlas/deep").unwrap();
    let tiny = find(a.volume(), "tiny").unwrap();
    // Not empty.
    assert!(matches!(a.remove(root, "atlas"), Err(Error::NotEmpty)));
    assert!(matches!(a.remove(atlas, "deep"), Err(Error::NotEmpty)));
    // A name that is not there; a name that is.
    assert!(matches!(
        a.remove(root, "nothing"),
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        a.rename(root, "nothing", root, "x"),
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        a.rename(root, "tiny", root, "empty"),
        Err(Error::AlreadyExists { .. })
    ));
    assert!(matches!(
        a.rename(root, "tiny", root, "EMPTY"),
        Err(Error::AlreadyExists { .. })
    ));
    // A folder into itself or below itself.
    assert!(a.rename(root, "atlas", atlas, "atlas").is_err());
    assert!(a.rename(root, "atlas", deep, "atlas").is_err());
    assert!(a.rename(atlas, "deep", deep, "deep").is_err());
    // A folder is not a file.
    assert!(matches!(
        a.overwrite(atlas, Arc::new(DataSource(d(1, 1))), 1, &times),
        Err(Error::IsADirectory { .. })
    ));
    // A bad name.
    assert!(a.rename(root, "tiny", root, "a/b").is_err());
    // A node whose name went is gone for the rest of the list.
    a.remove(root, "tiny").unwrap();
    assert!(matches!(
        a.overwrite(tiny, Arc::new(DataSource(d(1, 1))), 1, &times),
        Err(Error::NotFound { .. })
    ));
    a.remove(deep, "big.bin").unwrap();
    a.remove(atlas, "deep").unwrap();
    assert!(matches!(
        a.create_dir(deep, "late", &times),
        Err(Error::NotFound { .. })
    ));
    a.create_file(root, "ok", Arc::new(DataSource(d(10, 9))), 10, &times)
        .unwrap();
    let plan = a.plan().unwrap();
    plan.write_to(&*target).unwrap();
    let after = target.snapshot();
    let last = plan.end_sector - 1;
    assert!(problems(&after, last).is_empty());
    let udf = mount_recorded(Arc::new(MemSource::new(after)), last).unwrap();
    let steps = [
        Step::Remove("tiny".into()),
        Step::Remove("atlas/deep/big.bin".into()),
        Step::Remove("atlas/deep".into()),
        Step::Create("ok".into(), d(10, 9)),
    ];
    let want = tree_after(&base_steps(), &steps);
    let diffs = ops::verify(&udf, &want, true, &b.ignore);
    assert!(diffs.is_empty(), "{diffs:?}");
}

/// Things made and changed in one list: the staged ones are changed in
/// place and what is left is exactly what a plan holds.
#[test]
fn what_a_list_makes_it_can_change_and_drop() {
    let b = base("cdr.img");
    let target = Arc::new(MemTarget::new(b.bytes.clone()));
    let mut a = mount_append(target.clone(), b.last, b.last + 1, b.end).unwrap();
    let times = NewTimes::default();
    let root = a.volume().root();
    let s = a.create_dir(root, "s", &times).unwrap();
    let f = a
        .create_file(s, "a", Arc::new(DataSource(d(10, 1))), 10, &times)
        .unwrap();
    a.overwrite(f, Arc::new(DataSource(d(9000, 2))), 9000, &times)
        .unwrap();
    a.rename(s, "a", s, "b").unwrap();
    let kept = a
        .create_file(s, "keep", Arc::new(DataSource(d(5000, 3))), 5000, &times)
        .unwrap();
    a.overwrite(kept, Arc::new(DataSource(d(20, 4))), 20, &times)
        .unwrap();
    let t = a.create_dir(root, "t", &times).unwrap();
    a.rename(s, "b", t, "moved").unwrap();
    a.create_file(root, "c", Arc::new(DataSource(d(1, 5))), 1, &times)
        .unwrap();
    a.remove(root, "c").unwrap();
    a.remove(t, "moved").unwrap();
    a.remove(root, "t").unwrap();
    let plan = a.plan().unwrap();
    plan.write_to(&*target).unwrap();
    let after = target.snapshot();
    let last = plan.end_sector - 1;
    assert!(
        problems(&after, last).is_empty(),
        "{:?}",
        problems(&after, last)
    );
    let udf = mount_recorded(Arc::new(MemSource::new(after)), last).unwrap();
    let steps = [
        Step::Folder("s".into()),
        Step::Create("s/keep".into(), d(20, 4)),
    ];
    let diffs = ops::verify(&udf, &tree_after(&base_steps(), &steps), true, &b.ignore);
    assert!(diffs.is_empty(), "{diffs:?}");
}

/// A file that has two names (what a disc from another system can hold):
/// renaming is refused, removing one name keeps the file under the other, and
/// removing the last takes it away.
#[test]
fn a_file_with_two_names() {
    let b = base("cdr.img");
    let target = Arc::new(MemTarget::new(b.bytes.clone()));
    let mut a = mount_append(target.clone(), b.last, b.last + 1, b.end).unwrap();
    let root = a.volume().root();
    let tiny = find(a.volume(), "tiny").unwrap();
    a.link_for_tests(root, "tiny.lnk", tiny).unwrap();
    let plan = a.plan().unwrap();
    plan.write_to(&*target).unwrap();
    let mut last = plan.end_sector - 1;
    let found = problems(&target.snapshot(), last);
    assert!(found.is_empty(), "two names: {found:?}");

    // Refused; the file stays whole; one name goes.
    let mut a = mount_append(target.clone(), last, last + 1, b.end).unwrap();
    assert!(a.rename(root, "tiny", root, "other").is_err());
    assert!(a.rename(root, "tiny.lnk", root, "other").is_err());
    a.remove(root, "tiny").unwrap();
    let plan = a.plan().unwrap();
    plan.write_to(&*target).unwrap();
    last = plan.end_sector - 1;
    let after = target.snapshot();
    let found = problems(&after, last);
    assert!(found.is_empty(), "one name left: {found:?}");
    let udf = mount_recorded(Arc::new(MemSource::new(after)), last).unwrap();
    let mut steps = vec![
        Step::Remove("tiny".into()),
        Step::Create("tiny.lnk".into(), d(100, 3)),
    ];
    let diffs = ops::verify(&udf, &tree_after(&base_steps(), &steps), true, &b.ignore);
    assert!(diffs.is_empty(), "{diffs:?}");

    // Now it is an ordinary file with one name: rename works, then remove.
    let mut a = mount_append(target.clone(), last, last + 1, b.end).unwrap();
    a.rename(root, "tiny.lnk", root, "one").unwrap();
    let plan = a.plan().unwrap();
    plan.write_to(&*target).unwrap();
    last = plan.end_sector - 1;
    steps.push(Step::Rename("tiny.lnk".into(), "one".into()));
    let after = target.snapshot();
    assert!(problems(&after, last).is_empty());
    let udf = mount_recorded(Arc::new(MemSource::new(after)), last).unwrap();
    let diffs = ops::verify(&udf, &tree_after(&base_steps(), &steps), true, &b.ignore);
    assert!(diffs.is_empty(), "{diffs:?}");
    let mut a = mount_append(target.clone(), last, last + 1, b.end).unwrap();
    a.remove(root, "one").unwrap();
    let plan = a.plan().unwrap();
    plan.write_to(&*target).unwrap();
    last = plan.end_sector - 1;
    steps.push(Step::Remove("one".into()));
    let after = target.snapshot();
    assert!(problems(&after, last).is_empty());
    let udf = mount_recorded(Arc::new(MemSource::new(after)), last).unwrap();
    let diffs = ops::verify(&udf, &tree_after(&base_steps(), &steps), true, &b.ignore);
    assert!(diffs.is_empty(), "{diffs:?}");
}

/// The judge is not vacuous: the whole plan is the new tree and the disc
/// before it the old one, and neither is the other, nor a list that lacks a
/// step.
#[test]
fn the_judge_tells_old_from_new_and_from_neither() {
    let b = base("cdr.img");
    for (name, steps) in scenarios() {
        let target = Arc::new(MemTarget::new(b.bytes.clone()));
        let plan = commit(&target, b.last, b.end, &steps).unwrap();
        plan.write_to(&*target).unwrap();
        let whole = target.snapshot();
        let first = b.last + 1;
        judge(&b.bytes, first, &base_steps(), &steps, &b.ignore).unwrap();
        judge(&whole, first, &base_steps(), &steps, &b.ignore).unwrap();
        let mut short = steps.clone();
        short.pop();
        assert!(
            judge(&whole, first, &base_steps(), &short, &b.ignore).is_err(),
            "{name}: a list without its last step was accepted"
        );
    }
}

/// The images of every scenario for the outside checkers
/// (`ATLAS_UDF_OUTSIDE_DIR`): the disc as the plan leaves it, cut at its VAT.
#[test]
#[ignore = "writes images for the outside checkers"]
fn vat_ops_outside_images() {
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_UDF_OUTSIDE_DIR").unwrap());
    for image in IMAGES {
        for (name, steps) in scenarios() {
            let b = base(image);
            let target = Arc::new(MemTarget::new(b.bytes.clone()));
            let plan = commit(&target, b.last, b.end, &steps).unwrap();
            plan.write_to(&*target).unwrap();
            let bytes = target.snapshot();
            let cut = bytes[..usize::try_from(plan.end_sector * 2048).unwrap()].to_vec();
            let stem = image.trim_end_matches(".img");
            ops::dump(
                &dir,
                &format!("x7o-{stem}-{name}"),
                "udf",
                &cut,
                &tree_after(&base_steps(), &steps),
                &[],
            )
            .unwrap();
        }
    }
}

/// Discs after three change lists that make, remove and make again (the third
/// takes the blocks the second freed), for the outside checkers.
#[test]
#[ignore = "writes images for the outside checkers"]
fn vat_reuse_outside_images() {
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_UDF_OUTSIDE_DIR").unwrap());
    for image in IMAGES {
        let b = base(image);
        let target = Arc::new(MemTarget::new(b.bytes.clone()));
        let mut last = b.last;
        let mut done = base_steps();
        let make = |tag: &str| -> Vec<Step> {
            (0..12)
                .map(|i| Step::Create(format!("{tag}{i}"), d(30 + i * 700, 200 + i)))
                .collect()
        };
        let lists = [
            make("a"),
            (0..12).map(|i| Step::Remove(format!("a{i}"))).collect(),
            make("b"),
        ];
        for steps in &lists {
            let plan = commit(&target, last, b.end, steps).unwrap();
            plan.write_to(&*target).unwrap();
            last = plan.end_sector - 1;
            done.extend_from_slice(steps);
        }
        let bytes = target.snapshot();
        let cut = bytes[..usize::try_from((last + 1) * 2048).unwrap()].to_vec();
        let stem = image.trim_end_matches(".img");
        ops::dump(
            &dir,
            &format!("x7r-{stem}"),
            "udf",
            &cut,
            &tree_after(&[], &done),
            &[],
        )
        .unwrap();
    }
}

/// A refused operation costs the disc nothing: the folders it looked into
/// are not written again, so a list of refusals is a plan of the VAT alone,
/// and a list with refusals among its steps is as long as the same list
/// without them.
#[test]
fn a_refusal_writes_nothing() {
    let b = base("cdr.img");
    let target = Arc::new(MemTarget::new(b.bytes.clone()));
    let times = NewTimes::default();
    let empty = mount_append(target.clone(), b.last, b.last + 1, b.end)
        .unwrap()
        .plan()
        .unwrap();
    let refuse = |a: &mut UdfAppend| {
        let root = a.volume().root();
        let atlas = find(a.volume(), "atlas").unwrap();
        let deep = find(a.volume(), "atlas/deep").unwrap();
        assert!(a.remove(root, "atlas").is_err());
        assert!(a.remove(root, "nothing").is_err());
        assert!(a.rename(root, "tiny", root, "empty").is_err());
        assert!(a.rename(root, "atlas", deep, "atlas").is_err());
        assert!(a.rename(atlas, "deep", atlas, "one.txt").is_err());
        assert!(
            a.overwrite(
                atlas,
                Arc::new(DataSource(d(1, 1))),
                1,
                &NewTimes::default()
            )
            .is_err()
        );
        assert!(
            a.create_file(
                root,
                "tiny",
                Arc::new(DataSource(d(1, 1))),
                1,
                &NewTimes::default()
            )
            .is_err()
        );
    };
    let mut a = mount_append(target.clone(), b.last, b.last + 1, b.end).unwrap();
    refuse(&mut a);
    let refused = a.plan().unwrap();
    assert_eq!(
        refused.end_sector, empty.end_sector,
        "refusals were written"
    );
    // Among real steps.
    let mut a = mount_append(target.clone(), b.last, b.last + 1, b.end).unwrap();
    let root = a.volume().root();
    refuse(&mut a);
    a.create_dir(root, "made", &times).unwrap();
    refuse(&mut a);
    let mixed = a.plan().unwrap();
    let mut a = mount_append(target.clone(), b.last, b.last + 1, b.end).unwrap();
    a.create_dir(root, "made", &times).unwrap();
    let clean = a.plan().unwrap();
    assert_eq!(mixed.end_sector, clean.end_sector);
}

/// The relinked form for the outside checkers: a file with two names, then
/// one name removed (its entry written again with one link less).
#[test]
#[ignore = "writes images for the outside checkers"]
fn vat_relinked_outside_images() {
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_UDF_OUTSIDE_DIR").unwrap());
    for image in IMAGES {
        let b = base(image);
        let target = Arc::new(MemTarget::new(b.bytes.clone()));
        let mut a = mount_append(target.clone(), b.last, b.last + 1, b.end).unwrap();
        let root = a.volume().root();
        let tiny = find(a.volume(), "tiny").unwrap();
        a.link_for_tests(root, "tiny.lnk", tiny).unwrap();
        let plan = a.plan().unwrap();
        plan.write_to(&*target).unwrap();
        let mut a =
            mount_append(target.clone(), plan.end_sector - 1, plan.end_sector, b.end).unwrap();
        a.remove(root, "tiny").unwrap();
        let plan = a.plan().unwrap();
        plan.write_to(&*target).unwrap();
        let bytes = target.snapshot();
        let cut = bytes[..usize::try_from(plan.end_sector * 2048).unwrap()].to_vec();
        let steps = [
            Step::Remove("tiny".into()),
            Step::Create("tiny.lnk".into(), d(100, 3)),
        ];
        let stem = image.trim_end_matches(".img");
        ops::dump(
            &dir,
            &format!("x7l-{stem}"),
            "udf",
            &cut,
            &tree_after(&base_steps(), &steps),
            &[],
        )
        .unwrap();
    }
}
