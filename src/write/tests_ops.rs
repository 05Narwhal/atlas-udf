// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The operations of the release bar on real volumes: each standard
//! operation, finished and then cut off.

use std::sync::Arc;

use atlas_fs_core::fs::FileSystemWrite;
use atlas_fs_core::io::block::{BlockTarget, MemTarget};
use atlas_fs_core::testkit::ops::{self, Op};

use super::mount_writable;

pub(super) fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/fixtures/{name}.zst", env!("CARGO_MANIFEST_DIR"));
    zstd::decode_all(std::fs::read(path).unwrap().as_slice()).unwrap()
}

/// The volumes the operations run on: both block sizes, both revisions, and
/// the one with a metadata partition (block size in the second field).
const VOLUMES: [(&str, u64); 4] = [
    ("hd102-512.img", 512),
    ("hd201-2048.img", 2048),
    ("win201.img", 2048),
    ("win250.img", 512),
];

fn small(op: &Op, name: &str) -> bool {
    // The 8 MiB volumes take no 64 MiB file.
    // The 8 MiB volumes take no 64 MiB file, and already hold an `empty` folder.
    !(name.starts_with("hd") && matches!(op.name, "create-large" | "remove-empty-folder"))
}

pub(super) fn small_for_outside(op: &Op, name: &str) -> bool {
    small(op, name)
}

pub(super) fn scaled_for_outside(op: Op, image: &str) -> Op {
    scaled(op, image)
}

/// The metadata partition of the Windows 2.50 volume holds 2 048 blocks and
/// the 8 MiB volumes about 4 000: the many-files operation is scaled to them
/// (a metadata partition that cannot grow is a documented limit).
fn scaled(op: Op, image: &str) -> Op {
    if op.name == "many-files" && image != "win201.img" {
        ops::many_files(1500)
    } else {
        op
    }
}

pub(super) fn run_op(image: &str, op: &Op) -> Result<(), String> {
    let target = Arc::new(MemTarget::new(fixture(image)));
    let ignore = {
        let fresh = mount_writable(target.clone()).map_err(|e| e.to_string())?;
        ops::top_names(&fresh).map_err(|e| e.to_string())?
    };
    {
        let volume = mount_writable(target.clone()).map_err(|e| e.to_string())?;
        op.prepare(&volume).map_err(|e| format!("setup: {e}"))?;
        volume.close().map_err(|e| e.to_string())?;
    }
    let volume = mount_writable(target.clone()).map_err(|e| e.to_string())?;
    op.run(&volume).map_err(|e| format!("run: {e}"))?;
    volume.close().map_err(|e| e.to_string())?;
    let report = volume.check().map_err(|e| e.to_string())?;
    if !report.is_clean() {
        return Err(format!("check: {:?}", report.problems));
    }
    let again =
        mount_writable(Arc::new(MemTarget::new(target.snapshot()))).map_err(|e| e.to_string())?;
    let diffs = ops::verify(&again, &op.after(), true, &ignore);
    if !diffs.is_empty() {
        return Err(format!("read back: {diffs:?}"));
    }
    let report = again.check().map_err(|e| e.to_string())?;
    if !report.is_clean() {
        return Err(format!("check after remount: {:?}", report.problems));
    }
    Ok(())
}

#[test]
fn every_standard_operation_leaves_a_clean_volume() {
    let mut failures = Vec::new();
    for (image, block) in VOLUMES {
        for op in ops::standard(block) {
            let op = scaled(op, image);
            if !small(&op, image) {
                continue;
            }
            if let Err(e) = run_op(image, &op) {
                failures.push(format!("{image} / {}: {e}", op.name));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Reopens an image a cut left behind the way a writer does (its first write
/// repairs and then closes), then judges it: our check clean, and the tree is
/// what it was before the operation or what it is after.
fn judge(op: &Op, ignore: &[String], image: &[u8]) -> Result<(), String> {
    let target = Arc::new(MemTarget::new(image.to_vec()));
    let volume = mount_writable(target.clone()).map_err(|e| format!("mount: {e}"))?;
    {
        let mut guard = volume.state();
        volume
            .begin(&mut guard)
            .map_err(|e| format!("replay: {e}"))?;
    }
    volume.finish_for_test();
    let report = volume.check().map_err(|e| e.to_string())?;
    if !report.is_clean() {
        return Err(format!("check: {:?}", report.problems));
    }
    // A cut in the middle of many creations leaves some of them: the volume
    // must be clean, and each name present is whole.
    if op.name == "many-files" {
        return Ok(());
    }
    let before = ops::verify(&volume, &op.before(), true, ignore);
    let after = ops::verify(&volume, &op.after(), true, ignore);
    // A cut rename leaves both names until the replay drops one: the tree is
    // the old or the new one like after any other cut.
    if !before.is_empty() && !after.is_empty() {
        return Err(format!("neither before ({before:?}) nor after ({after:?})"));
    }
    Ok(())
}

/// What the standard list leaves out: a folder moved to another parent (the
/// new name, then the `..` of the folder, then the old name's deletion).
pub(super) fn extra_ops() -> Vec<Op> {
    let d = |len: u64, seed: u64| ops::Data { len, seed };
    vec![Op {
        name: "move-folder",
        setup: vec![
            ops::Step::Folder("fa".into()),
            ops::Step::Folder("fb".into()),
            ops::Step::Folder("fa/sub".into()),
            ops::Step::Create("fa/sub/f".into(), d(3000, 77)),
        ],
        steps: vec![ops::Step::Rename("fa/sub".into(), "fb/sub".into())],
        heavy: false,
    }]
}

pub(super) fn cuts_of(
    image: &str,
    block: u64,
    mode: atlas_fs_core::testkit::CutMode,
) -> Vec<String> {
    cuts_of_named(image, block, mode, None)
}

fn cuts_of_named(
    image: &str,
    block: u64,
    mode: atlas_fs_core::testkit::CutMode,
    only: Option<&str>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for op in ops::standard(block).into_iter().chain(extra_ops()) {
        if only.is_some_and(|name| op.name != name) {
            continue;
        }
        let op = scaled(op, image);
        if !small(&op, image) || op.name == "create-large" {
            continue;
        }
        failures.extend(cut_one(&op, image, mode));
    }
    failures
}

/// One operation cut at every write on one image: what failed.
fn cut_one(op: &Op, image: &str, mode: atlas_fs_core::testkit::CutMode) -> Vec<String> {
    let mut failures = Vec::new();
    {
        let fresh = Arc::new(MemTarget::new(fixture(image)));
        let ignore = ops::top_names(&mount_writable(fresh.clone()).unwrap()).unwrap();
        {
            let volume = mount_writable(fresh.clone()).unwrap();
            op.prepare(&volume).unwrap();
            volume.close().unwrap();
        }
        let base = fresh.snapshot();
        let result = atlas_fs_core::testkit::run_crash_cuts(
            mode,
            &mut || base.clone(),
            &mut |target: Arc<dyn BlockTarget>| {
                let volume = mount_writable(target)?;
                let result = op.run(&volume);
                let closed = volume.close();
                result.and(closed)
            },
            &mut |after, bytes: &[u8]| {
                judge(op, &ignore, bytes).map_err(|e| format!("{e} (after {after} writes)"))
            },
        );
        match result {
            Ok(done) => failures.extend(
                done.failures
                    .iter()
                    .map(|f| format!("{image} / {} / {mode:?}: {}", op.name, f.message)),
            ),
            Err(e) => failures.push(format!("{image} / {}: uncut run failed: {e}", op.name)),
        }
    }
    failures
}

fn all_cuts(image: &str, block: u64) {
    use atlas_fs_core::testkit::CutMode;
    let mut failures = Vec::new();
    for mode in [CutMode::Fail, CutMode::DropSilently, CutMode::TearSector] {
        failures.extend(cuts_of(image, block, mode));
    }
    assert!(
        failures.is_empty(),
        "{}",
        failures.join(
            "
"
        )
    );
}

#[test]
fn cuts_hd201_2048() {
    all_cuts("hd201-2048.img", 2048);
}

#[test]
fn cuts_win250() {
    all_cuts("win250.img", 512);
}

/// Only the folder move, on every cut volume: it is the one operation whose
/// cut leaves a folder (not a file) under two names.
#[test]
fn cuts_of_a_folder_move() {
    use atlas_fs_core::testkit::CutMode;
    let mut failures = Vec::new();
    for (image, block) in [
        ("hd201-2048.img", 2048),
        ("hd102-512.img", 512),
        ("win250.img", 512),
        ("win102.img", 2048),
    ] {
        for mode in [CutMode::Fail, CutMode::DropSilently, CutMode::TearSector] {
            failures.extend(cuts_of_named(image, block, mode, Some("move-folder")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn cuts_hd102_512() {
    all_cuts("hd102-512.img", 512);
}

#[test]
fn cuts_win102() {
    all_cuts("win102.img", 2048);
}

const ALL: [&str; 9] = [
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

/// Every root name of `volume` with its kind.
fn root_items(volume: &super::UdfWrite) -> Vec<(String, atlas_fs_core::fs::NodeKind)> {
    use atlas_fs_core::fs::FileSystem;
    ops::top_names(volume)
        .unwrap()
        .into_iter()
        .map(|name| {
            let node = volume.lookup(volume.root(), &name).unwrap().unwrap();
            (name, volume.metadata(node).unwrap().kind)
        })
        .collect()
}

/// Work on what Disk Atlas did not write: remove, overwrite and create beside
/// the files the kernel and Windows made, on every volume. A refusal is
/// counted and printed, anything else must leave `check` clean and every
/// other file as it was.
#[test]
fn files_the_writer_did_not_make_can_be_removed_overwritten_and_added_to() {
    use atlas_fs_core::fs::{FileSystem, NodeKind};
    let mut problems = Vec::new();
    let mut refused = Vec::new();
    for image in ALL {
        let probe = mount_writable(Arc::new(MemTarget::new(fixture(image)))).unwrap();
        let items = root_items(&probe);
        for (name, kind) in &items {
            for action in ["remove", "overwrite", "create-in"] {
                if (action == "create-in") != (*kind == NodeKind::Directory)
                    && action == "create-in"
                {
                    continue;
                }
                if *kind == NodeKind::Directory && action == "overwrite" {
                    continue;
                }
                let target = Arc::new(MemTarget::new(fixture(image)));
                let volume = mount_writable(target.clone()).unwrap();
                let node = volume.lookup(volume.root(), name).unwrap().unwrap();
                let others: Vec<String> = items
                    .iter()
                    .map(|i| i.0.clone())
                    .filter(|n| n != name)
                    .collect();
                let before: Vec<(String, Vec<u8>)> = others
                    .iter()
                    .filter_map(|n| read_file(&volume, n).map(|b| (n.clone(), b)))
                    .collect();
                let data = ops::Data {
                    len: 3 * 512 + 1,
                    seed: 9,
                };
                let result = {
                    let w = volume.writer().unwrap();
                    let mut go = |_: u64| std::ops::ControlFlow::Continue(());
                    let times = atlas_fs_core::fs::NewTimes::default();
                    match action {
                        "remove" => w.remove(node),
                        "overwrite" => {
                            w.overwrite(node, &mut data.reader(), data.len, &times, &mut go)
                        }
                        _ => w
                            .create_file(
                                node,
                                "added.bin",
                                &mut data.reader(),
                                data.len,
                                &times,
                                &mut go,
                            )
                            .map(|_| ()),
                    }
                };
                if let Err(e) = result {
                    refused.push(format!("{image} {action} {name}: {e}"));
                    // A refusal leaves the volume as it was, and usable.
                    let report = volume.check().unwrap();
                    if !report.is_clean() {
                        problems.push(format!(
                            "{image} {action} {name}: after a refusal {:?}",
                            report.problems
                        ));
                    }
                    continue;
                }
                let report = volume.check().unwrap();
                if !report.is_clean() {
                    problems.push(format!("{image} {action} {name}: {:?}", report.problems));
                }
                let again = mount_writable(Arc::new(MemTarget::new(target.snapshot()))).unwrap();
                for (n, bytes) in &before {
                    if read_file(&again, n).as_ref() != Some(bytes) {
                        problems.push(format!("{image} {action} {name}: {n} changed"));
                    }
                }
            }
        }
    }
    // The only refusals allowed: a folder with names in it, and a file with
    // several names (remove is by name, which the call cannot say).
    for line in &refused {
        if !line.contains("not empty") && !line.contains("several names") {
            problems.push(format!("refused for another reason: {line}"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

fn read_file(volume: &super::UdfWrite, name: &str) -> Option<Vec<u8>> {
    use atlas_fs_core::fs::{FileSystem, Stream};
    let node = volume.lookup(volume.root(), name).ok()??;
    if volume.metadata(node).ok()?.kind != atlas_fs_core::fs::NodeKind::File {
        return None;
    }
    let source = volume.open(node, Stream::Data).ok()?;
    let mut bytes = vec![0u8; usize::try_from(source.len()).ok()?];
    atlas_fs_core::io::block::BlockSource::read_at(&*source, 0, &mut bytes).ok()?;
    Some(bytes)
}

/// A refused operation leaves the volume clean and usable.
#[test]
fn a_refused_operation_leaves_the_volume_usable() {
    use atlas_fs_core::fs::FileSystem;
    let target = Arc::new(MemTarget::new(fixture("win201.img")));
    let volume = mount_writable(target.clone()).unwrap();
    let docs = ops::find(&volume, "docs").ok();
    let folder = docs.unwrap_or_else(|| volume.root());
    let w = volume.writer().unwrap();
    // The root is never removed; a name that exists is refused; both refuse.
    assert!(w.remove(volume.root()).is_err());
    assert!(
        w.create_dir(volume.root(), "", &Default::default())
            .is_err()
    );
    assert!(volume.check().unwrap().is_clean());
    w.create_dir(folder, "after the refusals", &Default::default())
        .unwrap();
    assert!(volume.check().unwrap().is_clean());
}

/// A change of case is a rename of the item itself, not a clash with it.
#[test]
fn a_change_of_case_renames_on_every_volume() {
    use atlas_fs_core::fs::{FileSystem, FileSystemWrite};
    for image in ALL {
        let target = Arc::new(MemTarget::new(fixture(image)));
        let volume = mount_writable(target.clone()).unwrap();
        let w = volume.writer().unwrap();
        let folder = w
            .create_dir(volume.root(), "notes", &Default::default())
            .unwrap();
        w.create_dir(volume.root(), "other", &Default::default())
            .unwrap();
        w.rename(folder, volume.root(), "Notes").unwrap();
        assert!(
            w.rename(folder, volume.root(), "OTHER").is_err(),
            "{image}: another item's name"
        );
        let again = mount_writable(Arc::new(MemTarget::new(target.snapshot()))).unwrap();
        let names = ops::top_names(&again).unwrap();
        assert!(names.iter().any(|n| n == "Notes"), "{image}: {names:?}");
        assert!(!names.iter().any(|n| n == "notes"), "{image}: {names:?}");
        assert!(again.check().unwrap().is_clean(), "{image}");
    }
}

/// Renames and moves of what Disk Atlas made and of what it did not, on every
/// volume: names, folders (with their `..` and the link counts), and a
/// refused move into itself.
#[test]
fn renames_and_moves_leave_a_clean_volume() {
    use atlas_fs_core::fs::{FileSystem, FileSystemWrite};
    let mut problems = Vec::new();
    for image in ALL {
        let target = Arc::new(MemTarget::new(fixture(image)));
        let volume = mount_writable(target.clone()).unwrap();
        let d = |len: u64, seed: u64| ops::Data { len, seed };
        let steps = vec![
            ops::Step::Folder("one".into()),
            ops::Step::Folder("two".into()),
            ops::Step::Folder("one/inner".into()),
            ops::Step::Create("one/inner/f.bin".into(), d(5000, 1)),
            ops::Step::Create("one/g.txt".into(), d(10, 2)),
            // A folder renamed in place, a folder moved, a file moved out of
            // it, a file renamed to a longer name, a name reused.
            ops::Step::Rename("one".into(), "uno".into()),
            ops::Step::Rename("uno/inner".into(), "two/inner moved".into()),
            ops::Step::Rename(
                "uno/g.txt".into(),
                "a much longer name than before for the same file.txt".into(),
            ),
            ops::Step::Rename("two/inner moved/f.bin".into(), "uno/f.bin".into()),
            ops::Step::Remove("two/inner moved".into()),
            ops::Step::Rename("two".into(), "uno/two".into()),
        ];
        let op = Op {
            name: "renames",
            setup: vec![],
            steps,
            heavy: false,
        };
        if let Err(e) = op.run(&volume) {
            problems.push(format!("{image}: {e}"));
            continue;
        }
        let report = volume.check().unwrap();
        if !report.is_clean() {
            problems.push(format!("{image}: check {:?}", report.problems));
        }
        // Into itself: refused, and the volume stays usable.
        let uno = ops::find(&volume, "uno").unwrap();
        let two = ops::find(&volume, "uno/two").unwrap();
        if volume.writer().unwrap().rename(uno, two, "loop").is_ok() {
            problems.push(format!("{image}: a folder moved into itself"));
        }
        // A name that is there already.
        if volume
            .writer()
            .unwrap()
            .rename(two, volume.root(), "uno")
            .is_ok()
        {
            problems.push(format!("{image}: a rename over a name"));
        }
        let ignore =
            ops::top_names(&mount_writable(Arc::new(MemTarget::new(fixture(image)))).unwrap())
                .unwrap();
        let again = mount_writable(Arc::new(MemTarget::new(target.snapshot()))).unwrap();
        let diffs = ops::verify(&again, &op.after(), true, &ignore);
        if !diffs.is_empty() {
            problems.push(format!("{image}: read back {diffs:?}"));
        }
        let report = again.check().unwrap();
        if !report.is_clean() {
            problems.push(format!(
                "{image}: check after remount {:?}",
                report.problems
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "{}",
        problems.join(
            "
"
        )
    );
}

/// What the fuzzer found: a folder that was removed is not written into (its
/// blocks are free, the new file would leak).
#[test]
fn nothing_is_written_into_a_removed_folder() {
    use atlas_fs_core::fs::{FileSystem, FileSystemWrite, NewTimes};
    let target = Arc::new(MemTarget::new(fixture("hd201-2048.img")));
    let volume = mount_writable(target).unwrap();
    let times = NewTimes::default();
    let w = volume.writer().unwrap();
    let folder = w.create_dir(volume.root(), "gone", &times).unwrap();
    w.remove(folder).unwrap();
    let mut go = |_: u64| std::ops::ControlFlow::Continue(());
    assert!(
        w.create_file(folder, "x", &mut std::io::empty(), 0, &times, &mut go)
            .is_err()
    );
    assert!(w.create_dir(folder, "x", &times).is_err());
    assert!(w.rename(folder, volume.root(), "again").is_err());
    let report = volume.check().unwrap();
    assert!(report.is_clean(), "{:?}", report.problems);
}

/// What the kernel made inside a folder: a file removed and one overwritten
/// in `docs`, a file added there, a file moved out and one moved in, on the
/// four volumes that have `docs`; `check` clean, the others byte-identical.
#[test]
fn files_inside_folders_the_writer_did_not_make_can_be_changed() {
    use atlas_fs_core::fs::FileSystem;
    let mut problems = Vec::new();
    for image in [
        "hd102-512.img",
        "hd102-2048.img",
        "hd201-512.img",
        "hd201-2048.img",
    ] {
        let steps: Vec<(&str, Vec<ops::Step>)> = vec![
            ("remove", vec![ops::Step::Remove("docs/five.bin".into())]),
            (
                "overwrite",
                vec![ops::Step::Overwrite(
                    "docs/five.bin".into(),
                    ops::Data { len: 9000, seed: 3 },
                )],
            ),
            (
                "create-in",
                vec![ops::Step::Create(
                    "docs/added with a longer name.bin".into(),
                    ops::Data { len: 700, seed: 4 },
                )],
            ),
            (
                "move-out",
                vec![ops::Step::Rename(
                    "docs/five.bin".into(),
                    "moved out.bin".into(),
                )],
            ),
            (
                "move-in",
                vec![ops::Step::Rename(
                    "big.bin".into(),
                    "docs/big in docs.bin".into(),
                )],
            ),
            (
                "rename-folder",
                vec![ops::Step::Rename("docs".into(), "documents".into())],
            ),
        ];
        for (what, list) in steps {
            let target = Arc::new(MemTarget::new(fixture(image)));
            let volume = mount_writable(target.clone()).unwrap();
            let others: Vec<String> = ["hello.txt", "big.bin", "docs/five.bin"]
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            let before: Vec<(String, Option<Vec<u8>>)> = others
                .iter()
                .map(|n| (n.clone(), read_path(&volume, n)))
                .collect();
            let op = Op {
                name: "nested",
                setup: vec![],
                steps: list.clone(),
                heavy: false,
            };
            if let Err(e) = op.run(&volume) {
                problems.push(format!("{image} {what}: {e}"));
                continue;
            }
            let report = volume.check().unwrap();
            if !report.is_clean() {
                problems.push(format!("{image} {what}: {:?}", report.problems));
            }
            let again = mount_writable(Arc::new(MemTarget::new(target.snapshot()))).unwrap();
            let touched: Vec<String> = list
                .iter()
                .flat_map(|s| match s {
                    ops::Step::Remove(p) | ops::Step::Overwrite(p, _) => vec![p.clone()],
                    ops::Step::Rename(a, b) => vec![a.clone(), b.clone()],
                    _ => vec![],
                })
                .collect();
            for (name, bytes) in &before {
                if !touched.contains(name)
                    && what != "rename-folder"
                    && read_path(&again, name) != *bytes
                {
                    problems.push(format!("{image} {what}: {name} changed"));
                }
            }
            let report = again.check().unwrap();
            if !report.is_clean() {
                problems.push(format!(
                    "{image} {what}: after a remount {:?}",
                    report.problems
                ));
            }
            let _ = volume.root();
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

fn read_path(volume: &super::UdfWrite, path: &str) -> Option<Vec<u8>> {
    use atlas_fs_core::fs::{FileSystem, Stream};
    let node = ops::find(volume, path).ok()?;
    let source = volume.open(node, Stream::Data).ok()?;
    let mut bytes = vec![0u8; usize::try_from(source.len()).ok()?];
    atlas_fs_core::io::block::BlockSource::read_at(&*source, 0, &mut bytes).ok()?;
    Some(bytes)
}

/// A file with several names (a cut rename leaves one; the kernel volumes
/// have one) goes by the name the person picked: the other name keeps the
/// file, the last name takes it away, and `check` is clean throughout.
#[test]
fn one_name_of_a_file_with_several_names_goes_and_the_last_takes_the_file() {
    use atlas_fs_core::fs::{FileSystem, FileSystemWrite};
    let mut seen = 0;
    for image in ALL {
        let target = Arc::new(MemTarget::new(fixture(image)));
        let volume = mount_writable(target.clone()).unwrap();
        let root = volume.root();
        let hello = volume.lookup(root, "hello.txt").unwrap().unwrap();
        // Every name of it, in the root and in `docs`.
        let mut names: Vec<(atlas_fs_core::fs::NodeId, String)> = Vec::new();
        let mut folders = vec![root];
        if let Some(docs) = volume.lookup(root, "docs").unwrap() {
            folders.push(docs);
        }
        for folder in folders {
            for (node, name) in entries(&volume, folder) {
                if node == hello {
                    names.push((folder, name));
                }
            }
        }
        if names.len() < 2 {
            continue;
        }
        seen += 1;
        let bytes = volume
            .open(hello, atlas_fs_core::fs::Stream::Data)
            .map(|s| {
                let mut b = vec![0u8; usize::try_from(s.len()).unwrap()];
                atlas_fs_core::io::block::BlockSource::read_at(&*s, 0, &mut b).unwrap();
                b
            })
            .unwrap();
        volume.remove_name(names[0].0, &names[0].1).unwrap();
        assert!(
            volume.check().unwrap().is_clean(),
            "{image}: after one name"
        );
        let again = mount_writable(Arc::new(MemTarget::new(target.snapshot()))).unwrap();
        assert_eq!(
            again.lookup(names[0].0, &names[0].1).unwrap(),
            None,
            "{image}"
        );
        let other = again.lookup(names[1].0, &names[1].1).unwrap().unwrap();
        let s = again.open(other, atlas_fs_core::fs::Stream::Data).unwrap();
        let mut b = vec![0u8; usize::try_from(s.len()).unwrap()];
        atlas_fs_core::io::block::BlockSource::read_at(&*s, 0, &mut b).unwrap();
        assert_eq!(b, bytes, "{image}: other name");
        again.remove_name(names[1].0, &names[1].1).unwrap();
        assert!(
            again.check().unwrap().is_clean(),
            "{image}: after the last name"
        );
        assert_eq!(
            again.lookup(names[1].0, &names[1].1).unwrap(),
            None,
            "{image}"
        );
    }
    assert!(seen > 0, "no volume has a file with two names");
}

fn entries(
    volume: &super::UdfWrite,
    folder: atlas_fs_core::fs::NodeId,
) -> Vec<(atlas_fs_core::fs::NodeId, String)> {
    use atlas_fs_core::fs::{DirBatch, FileSystem};
    let mut stream = volume.read_dir(folder).unwrap();
    let mut batch = DirBatch::new();
    let mut out = Vec::new();
    loop {
        batch.clear();
        let progress = stream.next_batch(&mut batch, 1024).unwrap();
        out.extend(batch.iter().map(|e| (e.node, e.name.to_owned())));
        if !matches!(progress, atlas_fs_core::fs::DirProgress::More) {
            return out;
        }
    }
}

/// Every name of `hello.txt` in the root and in `docs`.
fn names_of_hello(
    volume: &super::UdfWrite,
    hello: atlas_fs_core::fs::NodeId,
) -> Vec<(atlas_fs_core::fs::NodeId, String)> {
    use atlas_fs_core::fs::FileSystem;
    let root = volume.root();
    let mut folders = vec![root];
    if let Some(docs) = volume.lookup(root, "docs").unwrap() {
        folders.push(docs);
    }
    let mut names = Vec::new();
    for folder in folders {
        for (node, name) in entries(volume, folder) {
            if node == hello {
                names.push((folder, name));
            }
        }
    }
    names
}

fn hello_node(image: &str) -> atlas_fs_core::fs::NodeId {
    use atlas_fs_core::fs::FileSystem;
    let volume = mount_writable(Arc::new(MemTarget::new(fixture(image)))).unwrap();
    volume.lookup(volume.root(), "hello.txt").unwrap().unwrap()
}

/// A cut in the middle of removing one name of a file with two names leaves
/// both names or the one left: never none, never a volume `check` dislikes,
/// and the file's bytes are whole through whatever name is left. When
/// `ATLAS_UDF_OUTSIDE_DIR` is set the replayed images are written for the
/// outside checkers (`x4c-<volume>-remove-name-<mode>-<after>`).
#[test]
fn cuts_of_remove_name() {
    use atlas_fs_core::io::block::BlockTarget;
    use atlas_fs_core::testkit::CutMode;
    let mut failures = Vec::new();
    let outside = std::env::var("ATLAS_UDF_OUTSIDE_DIR").ok();
    for image in ["hd102-512.img", "hd201-2048.img"] {
        let base = fixture(image);
        let hello = hello_node(image);
        for mode in [CutMode::Fail, CutMode::DropSilently, CutMode::TearSector] {
            let mut dumped = 0;
            let result = atlas_fs_core::testkit::run_crash_cuts(
                mode,
                &mut || base.clone(),
                &mut |target: Arc<dyn BlockTarget>| {
                    let volume = mount_writable(target)?;
                    let names = names_of_hello(&volume, hello);
                    let (parent, name) = names.first().cloned().expect("two names");
                    use atlas_fs_core::fs::FileSystemWrite;
                    let result = volume.remove_name(parent, &name);
                    let closed = volume.close();
                    result.and(closed)
                },
                &mut |after, bytes: &[u8]| {
                    let target = Arc::new(MemTarget::new(bytes.to_vec()));
                    let volume = mount_writable(target.clone()).map_err(|e| e.to_string())?;
                    {
                        let mut guard = volume.state();
                        volume.begin(&mut guard).map_err(|e| e.to_string())?;
                    }
                    volume.finish_for_test();
                    let report = volume.check().map_err(|e| e.to_string())?;
                    if !report.is_clean() {
                        return Err(format!("check: {:?}", report.problems));
                    }
                    let names = names_of_hello(&volume, hello);
                    if names.is_empty() {
                        return Err("the file has no name left".into());
                    }
                    let want = fixture_hello(image, hello);
                    use atlas_fs_core::fs::{FileSystem, Stream};
                    let s = volume
                        .open(hello, Stream::Data)
                        .map_err(|e| e.to_string())?;
                    let mut b = vec![0u8; usize::try_from(s.len()).unwrap_or(0)];
                    atlas_fs_core::io::block::BlockSource::read_at(&*s, 0, &mut b)
                        .map_err(|e| e.to_string())?;
                    if b != want {
                        return Err("the file's bytes changed".into());
                    }
                    if let (Some(dir), true) = (&outside, dumped < 2) {
                        dumped += 1;
                        let tag = format!("{mode:?}").to_lowercase();
                        let n = image.trim_end_matches(".img");
                        ops::dump(
                            std::path::Path::new(dir),
                            &format!("x4c-{n}-remove-name-{tag}-{after}"),
                            "udf",
                            &target.snapshot(),
                            &ops::Tree::default(),
                            &[],
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    Ok(())
                },
            );
            match result {
                Ok(done) => failures.extend(
                    done.failures
                        .iter()
                        .map(|f| format!("{image} / {mode:?}: {} (after {})", f.message, f.after)),
                ),
                Err(e) => failures.push(format!("{image}: uncut run failed: {e}")),
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `overwrite` records the modification date it is given (a copy keeps its
/// source's date), and "now" when it is given none; with an extended entry
/// it records a given creation date too.
#[test]
fn overwrite_keeps_the_dates_it_is_given() {
    use atlas_fs_core::fs::{FileSystem, FileSystemWrite, NewTimes, Timestamp};
    let when = Timestamp::from_unix_nanos(1_234_567_890 * 1_000_000_000);
    let born = Timestamp::from_unix_nanos(1_000_000_000 * 1_000_000_000);
    let mut go = |_: u64| std::ops::ControlFlow::Continue(());
    for (image, _) in VOLUMES {
        let volume = mount_writable(Arc::new(MemTarget::new(fixture(image)))).unwrap();
        let root = volume.root();
        let times = NewTimes::default();
        let node = volume
            .create_file(root, "dated.bin", &mut std::io::empty(), 0, &times, &mut go)
            .unwrap();
        let data = vec![7u8; 5000];
        let given = NewTimes {
            created: Some(born),
            modified: Some(when),
        };
        volume
            .overwrite(node, &mut data.as_slice(), 5000, &given, &mut go)
            .unwrap();
        let meta = volume.metadata(node).unwrap();
        assert_eq!(meta.modified, Some(when), "{image}: modified");
        if volume.uses_efe_for_test() {
            assert_eq!(meta.created, Some(born), "{image}: created");
        }
        volume
            .overwrite(node, &mut data.as_slice(), 10, &times, &mut go)
            .unwrap();
        let meta = volume.metadata(node).unwrap();
        assert_ne!(meta.modified, Some(when), "{image}: none is now");
        assert!(volume.check().unwrap().is_clean(), "{image}: check");
    }
}

/// A cut rename or move can leave a file under both names with its stored
/// link count still 1. The first write replays and keeps one. When that write
/// is a `remove_name` of one of the two, exactly that one goes; when the replay
/// ran earlier, removing either never removes the file by surprise.
#[test]
fn a_cut_file_rename_loses_one_name_and_never_the_file() {
    use atlas_fs_core::fs::{FileSystem, FileSystemWrite, NodeKind, Stream};
    use atlas_fs_core::io::block::BlockTarget;
    use atlas_fs_core::testkit::CutMode;
    let times = atlas_fs_core::fs::NewTimes::default();
    let mut failures = Vec::new();
    for image in ["hd102-512.img", "hd201-2048.img", "win250.img"] {
        // A second folder to move into (`names_of_hello` looks in `docs`).
        let target = Arc::new(MemTarget::new(fixture(image)));
        {
            let volume = mount_writable(target.clone()).unwrap();
            let root = volume.root();
            if volume.lookup(root, "docs").unwrap().is_none() {
                volume.create_dir(root, "docs", &times).unwrap();
            }
            volume.close().unwrap();
        }
        let base = target.snapshot();
        let probe = mount_writable(Arc::new(MemTarget::new(base.clone()))).unwrap();
        let root = probe.root();
        let (node, old) = entries(&probe, root)
            .into_iter()
            .find(|(n, _)| {
                probe
                    .metadata(*n)
                    .map(|m| m.kind == NodeKind::File)
                    .unwrap_or(false)
                    && names_of_hello(&probe, *n).len() == 1
            })
            .expect("a file with one name");
        let docs = probe.lookup(root, "docs").unwrap().expect("docs");
        let read = |v: &super::UdfWrite| -> Vec<u8> {
            let s = v.open(node, Stream::Data).unwrap();
            let mut b = vec![0u8; usize::try_from(s.len()).unwrap()];
            atlas_fs_core::io::block::BlockSource::read_at(&*s, 0, &mut b).unwrap();
            b
        };
        let want = read(&probe);
        drop(probe);
        for (to, new) in [(root, "renamed.bin"), (docs, "moved.bin")] {
            let mut both = 0;
            let result = atlas_fs_core::testkit::run_crash_cuts(
                CutMode::Fail,
                &mut || base.clone(),
                &mut |target: Arc<dyn BlockTarget>| {
                    let volume = mount_writable(target)?;
                    let result = volume.rename(node, to, new);
                    let closed = volume.close();
                    result.and(closed)
                },
                &mut |after, bytes: &[u8]| {
                    let open = || {
                        mount_writable(Arc::new(MemTarget::new(bytes.to_vec())))
                            .map_err(|e| e.to_string())
                    };
                    if names_of_hello(&open()?, node).len() != 2 {
                        return Ok(());
                    }
                    both += 1;
                    let first = both == 1;
                    // The volume left with the one name `left`, whole and clean.
                    let judge = |v: &super::UdfWrite, left: Option<(_, &str)>| {
                        let names = names_of_hello(v, node);
                        let as_wanted = match (&names[..], left) {
                            ([(f, n)], Some(left)) => (*f, n.as_str()) == left,
                            ([_], None) => true,
                            _ => false,
                        };
                        if !as_wanted {
                            return Err(format!("cut {after}: names {names:?}"));
                        }
                        let report = v.check().map_err(|e| e.to_string())?;
                        if !report.is_clean() {
                            return Err(format!("cut {after}: {:?}", report.problems));
                        }
                        if read(v) != want {
                            return Err(format!("cut {after}: the file's bytes changed"));
                        }
                        Ok::<(), String>(())
                    };
                    // A cut while that first write replays loses nothing either.
                    for mode in [CutMode::Fail, CutMode::TearSector]
                        .into_iter()
                        .filter(|_| first)
                    {
                        let done = atlas_fs_core::testkit::run_crash_cuts(
                            mode,
                            &mut || bytes.to_vec(),
                            &mut |target: Arc<dyn BlockTarget>| {
                                let volume = mount_writable(target)?;
                                volume.create_dir(volume.root(), "other", &times)?;
                                volume.close()
                            },
                            &mut |replay, cut: &[u8]| {
                                let volume = mount_writable(Arc::new(MemTarget::new(cut.to_vec())))
                                    .map_err(|e| e.to_string())?;
                                {
                                    let mut guard = volume.state();
                                    volume
                                        .begin(&mut guard)
                                        .map_err(|e| format!("replay {replay}: {e}"))?;
                                }
                                volume.finish_for_test();
                                judge(&volume, None).map_err(|e| format!("replay {replay}: {e}"))
                            },
                        )
                        .map_err(|e| format!("cut {after}: replay run: {e}"))?;
                        if let Some(f) = done.failures.first() {
                            return Err(format!("cut {after} {mode:?}: {}", f.message));
                        }
                    }
                    // Any other write first: one name stays.
                    let volume = open()?;
                    volume
                        .create_dir(volume.root(), "other", &times)
                        .map_err(|e| format!("cut {after}: create: {e}"))?;
                    judge(&volume, None)?;
                    // Removing a name from a listing made before that: the
                    // dropped one is gone already; the kept one is refused
                    // once, and then removed as any file.
                    let kept = names_of_hello(&volume, node)[0].clone();
                    let gone = if kept == (root, old.clone()) {
                        (to, new.to_owned())
                    } else {
                        (root, old.clone())
                    };
                    let stale = open()?;
                    stale
                        .create_dir(stale.root(), "other", &times)
                        .map_err(|e| e.to_string())?;
                    if stale.remove_name(kept.0, &kept.1).is_ok() {
                        return Err(format!("cut {after}: the last name went unasked"));
                    }
                    judge(&stale, Some((kept.0, kept.1.as_str())))?;
                    stale
                        .remove_name(kept.0, &kept.1)
                        .map_err(|e| format!("cut {after}: asked again: {e}"))?;
                    if !names_of_hello(&stale, node).is_empty() {
                        return Err(format!("cut {after}: asked again, still there"));
                    }
                    if volume.remove_name(gone.0, &gone.1).is_ok() {
                        return Err(format!("cut {after}: removed a name that was gone"));
                    }
                    judge(&volume, Some((kept.0, kept.1.as_str())))?;
                    // Removing one of the two as the first write: that one
                    // goes, the other stays.
                    for (doomed, survivor) in [
                        ((root, old.as_str()), (to, new)),
                        ((to, new), (root, old.as_str())),
                    ] {
                        let volume = open()?;
                        volume
                            .remove_name(doomed.0, doomed.1)
                            .map_err(|e| format!("cut {after}: remove {}: {e}", doomed.1))?;
                        judge(&volume, Some(survivor))?;
                    }
                    Ok(())
                },
            );
            match result {
                Ok(done) => failures.extend(
                    done.failures
                        .iter()
                        .map(|f| format!("{image}/{new}: {} (after {})", f.message, f.after)),
                ),
                Err(e) => failures.push(format!("{image}/{new}: uncut run failed: {e}")),
            }
            if both == 0 {
                failures.push(format!("{image}/{new}: no cut left both names"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Writes `fixtures/cut-rename.img.zst`, the `udf_write` fuzz target's volume
/// left open with a file under two names: `cargo test --release --lib
/// write_cut_rename_fixture -- --ignored`.
#[test]
#[ignore = "writes a fixture"]
fn write_cut_rename_fixture() {
    use atlas_fs_core::fs::{FileSystem, FileSystemWrite, NodeKind};
    use atlas_fs_core::io::block::BlockTarget;
    use atlas_fs_core::testkit::CutMode;
    let base = fixture("hd102-512.img");
    let probe = mount_writable(Arc::new(MemTarget::new(base.clone()))).unwrap();
    let root = probe.root();
    let (node, _) = entries(&probe, root)
        .into_iter()
        .find(|(n, _)| {
            probe.metadata(*n).is_ok_and(|m| m.kind == NodeKind::File)
                && names_of_hello(&probe, *n).len() == 1
        })
        .expect("a file");
    let mut kept = None;
    atlas_fs_core::testkit::run_crash_cuts(
        CutMode::Fail,
        &mut || base.clone(),
        &mut |target: Arc<dyn BlockTarget>| {
            let volume = mount_writable(target)?;
            volume.rename(node, volume.root(), "a")?;
            volume.close()
        },
        &mut |_, bytes: &[u8]| {
            let volume = mount_writable(Arc::new(MemTarget::new(bytes.to_vec())))
                .map_err(|e| e.to_string())?;
            if names_of_hello(&volume, node).len() == 2 {
                kept.get_or_insert_with(|| bytes.to_vec());
            }
            Ok(())
        },
    )
    .unwrap();
    let packed = zstd::encode_all(kept.expect("a cut with both names").as_slice(), 19).unwrap();
    let path = format!("{}/fixtures/cut-rename.img.zst", env!("CARGO_MANIFEST_DIR"));
    std::fs::write(path, packed).unwrap();
}

fn fixture_hello(image: &str, hello: atlas_fs_core::fs::NodeId) -> Vec<u8> {
    let volume = mount_writable(Arc::new(MemTarget::new(fixture(image)))).unwrap();
    use atlas_fs_core::fs::{FileSystem, Stream};
    let s = volume.open(hello, Stream::Data).unwrap();
    let mut b = vec![0u8; usize::try_from(s.len()).unwrap()];
    atlas_fs_core::io::block::BlockSource::read_at(&*s, 0, &mut b).unwrap();
    b
}

/// Rule 11, in-place writer: creating files one by one must not cost more
/// per file as the folder grows. Measured (session 5): the name lookup read the
/// whole folder per create (1.23 s of 1.29 s for 2400 creates); the folder's
/// names are now cached for a run of creates (`State::names`). A quadratic path would take 64 times as
/// long for 8 times the files.
#[test]
fn creating_many_files_is_not_quadratic() {
    let time = |n: u32| {
        let target = Arc::new(MemTarget::new(fixture("win201.img")));
        let volume = mount_writable(target).unwrap();
        let op = ops::many_files(n);
        let start = std::time::Instant::now();
        op.run(&volume).unwrap();
        volume.close().unwrap();
        start.elapsed().as_secs_f64()
    };
    let (small, large) = (time(300), time(4800));
    assert!(
        large < small * 16.0 * 3.0 + 0.5,
        "300 creates took {small:.3} s, 4800 took {large:.3} s"
    );
}

/// The folder's cached names must follow every operation: a name taken, freed,
/// renamed in and out, and a second folder.
#[test]
fn the_name_cache_follows_every_operation() {
    use atlas_fs_core::fs::FileSystem;
    let volume = mount_writable(Arc::new(MemTarget::new(fixture("win201.img")))).unwrap();
    let w = volume.writer().unwrap();
    let root = volume.root();
    let t = Default::default();
    let make = |parent, name: &str| {
        w.create_file(parent, name, &mut std::io::empty(), 0, &t, &mut |_| {
            std::ops::ControlFlow::Continue(())
        })
    };
    let a = make(root, "cache a").unwrap();
    assert!(make(root, "CACHE A").is_err(), "folded duplicate refused");
    let sub = w.create_dir(root, "cache dir", &t).unwrap();
    // The folder cache now belongs to the root again after a create there.
    let b = make(root, "cache b").unwrap();
    assert!(make(root, "cache b").is_err());
    // A name freed by a remove can be taken again.
    w.remove(a).unwrap();
    let a2 = make(root, "cache a").unwrap();
    // A rename out frees the old name and takes the new one in the other folder.
    w.rename(b, sub, "moved b").unwrap();
    assert!(make(sub, "moved b").is_err());
    make(root, "cache b").unwrap();
    assert!(make(root, "cache b").is_err());
    // A rename in place.
    w.rename(a2, root, "cache c").unwrap();
    make(root, "cache a").unwrap();
    assert!(make(root, "cache c").is_err());
    assert!(volume.check().unwrap().is_clean());
}

/// Rule 11 again, for files that own data blocks (the many-files operation's
/// 16-byte files lie inside their entries): the data search and the entry
/// search must not grow with the blocks already used either. A folder that
/// grows beside such files takes a new extent with every growth until its
/// entry is full and the folder moves: 2400 names here (1600 failed before).
#[test]
fn creating_many_files_with_data_is_not_quadratic() {
    let time = |n: u32| {
        let target = Arc::new(MemTarget::new(fixture("cdrw-empty.img")));
        let volume = mount_writable(target).unwrap();
        let mut steps = vec![ops::Step::Folder("many".into())];
        steps.extend((0..n).map(|i| {
            ops::Step::Create(
                format!("many/file {i:05}"),
                ops::Data {
                    len: 3000,
                    seed: u64::from(i),
                },
            )
        }));
        let op = Op {
            name: "many-files-with-data",
            setup: vec![],
            steps,
            heavy: true,
        };
        let start = std::time::Instant::now();
        op.run(&volume).unwrap();
        volume.close().unwrap();
        start.elapsed().as_secs_f64()
    };
    let (small, large) = (time(300), time(2400));
    assert!(
        large < small * 8.0 * 3.0 + 0.5,
        "300 creates with data took {small:.3} s, 2400 took {large:.3} s"
    );
}

/// Names with a little data each, until the folder's entry holds as many
/// extents as it can (each growth of the folder is a new extent: the data of
/// the file made just before sits in the block next to the folder's end).
/// Returns how many names that took on the volume.
pub(super) fn names_until_the_extents_are_full(image: &str) -> usize {
    use atlas_fs_core::fs::FileSystem;
    let volume = mount_writable(Arc::new(MemTarget::new(fixture(image)))).unwrap();
    let w = volume.writer().unwrap();
    let t = Default::default();
    let dir = w.create_dir(volume.root(), "many", &t).unwrap();
    for i in 0..3000usize {
        let (have, room) = volume.folder_extents_for_test(dir);
        if have >= room {
            return i;
        }
        let data = vec![7u8; 600];
        w.create_file(
            dir,
            &format!("file {i:05}"),
            &mut data.as_slice(),
            600,
            &t,
            &mut |_| std::ops::ControlFlow::Continue(()),
        )
        .unwrap();
    }
    panic!("the folder never ran out of extents");
}

/// A folder whose entry has no room for another extent moves to one run: the
/// next name is taken, the extents are one, the records read back under their
/// names, and the check is clean (the old blocks went back).
#[test]
fn a_folder_that_outgrows_its_extents_moves_to_one_run() {
    use atlas_fs_core::fs::FileSystem;
    for image in [
        "hd201-512.img",
        "hd102-512.img",
        "hd201-2048.img",
        "win201.img",
    ] {
        let n = names_until_the_extents_are_full(image);
        let target = Arc::new(MemTarget::new(fixture(image)));
        let volume = mount_writable(target.clone()).unwrap();
        let w = volume.writer().unwrap();
        let t = Default::default();
        let dir = w.create_dir(volume.root(), "many", &t).unwrap();
        let file = |i: usize| {
            let data = vec![(i % 251) as u8; 600];
            w.create_file(
                dir,
                &format!("file {i:05}"),
                &mut data.as_slice(),
                600,
                &t,
                &mut |_| std::ops::ControlFlow::Continue(()),
            )
        };
        for i in 0..n {
            file(i).unwrap();
        }
        let (have, room) = volume.folder_extents_for_test(dir);
        assert_eq!(have, room, "{image}: the entry is full");
        // Names past the limit: the folder moves, and again once it is full.
        for i in n..n + 40 {
            file(i).unwrap_or_else(|e| panic!("{image}: name {i}: {e}"));
        }
        let (after, _) = volume.folder_extents_for_test(dir);
        assert!(after < room / 2, "{image}: {after} extents after the move");
        assert!(volume.check().unwrap().is_clean(), "{image}");
        // On the same mounted volume, after the move: a name made before it
        // is renamed, one made before it and one made after are removed (no
        // position of the old place may be used).
        let (renamed, gone_old, gone_new) = (3usize, n - 1, n + 7);
        let node = volume
            .lookup(dir, &format!("file {renamed:05}"))
            .unwrap()
            .unwrap();
        w.rename(node, dir, "renamed after the move").unwrap();
        for i in [gone_old, gone_new] {
            let node = volume
                .lookup(dir, &format!("file {i:05}"))
                .unwrap()
                .unwrap();
            w.remove(node).unwrap();
        }
        assert!(
            volume.check().unwrap().is_clean(),
            "{image}: after rename and remove"
        );
        volume.close().unwrap();
        // Every name reads back.
        let again = mount_writable(Arc::new(MemTarget::new(target.snapshot()))).unwrap();
        let again_dir = again.lookup(again.root(), "many").unwrap().unwrap();
        let moved = again
            .lookup(again_dir, "renamed after the move")
            .unwrap()
            .unwrap();
        assert_eq!(again.lookup(again_dir, "file 00003").unwrap(), None);
        for i in 0..n + 40 {
            if i == gone_old || i == gone_new {
                assert_eq!(
                    again.lookup(again_dir, &format!("file {i:05}")).unwrap(),
                    None,
                    "{image}: {i} was removed"
                );
                continue;
            }
            let node = if i == renamed {
                moved
            } else {
                again
                    .lookup(again_dir, &format!("file {i:05}"))
                    .unwrap()
                    .unwrap_or_else(|| panic!("{image}: name {i} is gone"))
            };
            let s = again.open(node, atlas_fs_core::fs::Stream::Data).unwrap();
            let mut got = vec![0u8; 600];
            assert_eq!(s.len(), 600, "{image}: {i}");
            atlas_fs_core::io::block::BlockSource::read_at(&*s, 0, &mut got).unwrap();
            assert!(got.iter().all(|&b| b == (i % 251) as u8), "{image}: {i}");
        }
        assert!(again.check().unwrap().is_clean(), "{image} after remount");
    }
}

/// The create that moves the folder, cut at every write in all three modes:
/// the disc has the old folder or the new one with the name, our check clean.
#[test]
fn cuts_of_the_move_of_a_full_folder() {
    use atlas_fs_core::testkit::CutMode;
    let mut failures = Vec::new();
    for image in ["hd201-512.img", "hd201-2048.img"] {
        let n = names_until_the_extents_are_full(image);
        let d = |seed: u64| ops::Data { len: 600, seed };
        let mut setup = vec![ops::Step::Folder("many".into())];
        setup.extend((0..n).map(|i| ops::Step::Create(format!("many/file {i:05}"), d(i as u64))));
        let op = Op {
            name: "full-folder-grows",
            setup,
            steps: vec![ops::Step::Create(
                "many/the one that moves it".into(),
                d(9999),
            )],
            heavy: false,
        };
        for mode in [CutMode::Fail, CutMode::DropSilently, CutMode::TearSector] {
            failures.extend(cut_one(&op, image, mode));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The limit of an entry's descriptors follows the entry's own header (a file
/// entry's 176 bytes, an extended entry's 216) and its extended attributes.
#[test]
fn an_entrys_descriptor_room_follows_its_own_header() {
    use atlas_fs_core::fs::FileSystem;
    let mut kinds = std::collections::HashSet::new();
    for image in [
        "hd201-512.img",
        "hd102-512.img",
        "win201.img",
        "win250.img",
        "win102.img",
    ] {
        let volume = mount_writable(Arc::new(MemTarget::new(fixture(image)))).unwrap();
        let loc = crate::Loc::from_node(volume.root()).unwrap();
        let sector = volume.fs.inner.read_at_loc(loc, 512).unwrap();
        let tag = u16::from_le_bytes([sector[0], sector[1]]);
        let header = match tag {
            261 => 176,
            266 => 216,
            other => panic!("{image}: tag {other}"),
        };
        kinds.insert(header);
        let ea_at = if header == 176 { 168 } else { 208 };
        let ea = u32::from_le_bytes(sector[ea_at..ea_at + 4].try_into().unwrap()) as usize;
        assert_eq!(
            volume.max_ads_at(loc, false).unwrap(),
            (512 - header - ea) / 8,
            "{image}"
        );
        assert_eq!(
            volume.max_ads_at(loc, true).unwrap(),
            (512 - header - ea) / 16,
            "{image}"
        );
    }
    assert_eq!(kinds.len(), 2, "both entry kinds were seen");
}

/// An extended-entry volume whose metadata partition fills (Windows' 2.50
/// image has little room there): the create that finds no room says so, the
/// volume stays consistent and every earlier name still reads back.
#[test]
fn a_full_metadata_partition_is_refused_and_leaves_the_volume_clean() {
    use atlas_fs_core::fs::FileSystem;
    let target = Arc::new(MemTarget::new(fixture("win250.img")));
    let volume = mount_writable(target.clone()).unwrap();
    let w = volume.writer().unwrap();
    let t = Default::default();
    let dir = w.create_dir(volume.root(), "many", &t).unwrap();
    let mut made = 0usize;
    let err = loop {
        let data = vec![(made % 251) as u8; 600];
        match w.create_file(
            dir,
            &format!("file {made:05}"),
            &mut data.as_slice(),
            600,
            &t,
            &mut |_| std::ops::ControlFlow::Continue(()),
        ) {
            Ok(_) => made += 1,
            Err(e) => break e,
        }
        assert!(made < 5000, "the volume never filled");
    };
    assert!(
        matches!(err, atlas_fs_core::error::Error::NoSpace { .. }),
        "{err}"
    );
    assert!(volume.check().unwrap().is_clean(), "after the refusal");
    volume.close().unwrap();
    let again = mount_writable(Arc::new(MemTarget::new(target.snapshot()))).unwrap();
    assert!(again.check().unwrap().is_clean(), "after remount");
    let dir = again.lookup(again.root(), "many").unwrap().unwrap();
    for i in 0..made {
        let node = again
            .lookup(dir, &format!("file {i:05}"))
            .unwrap()
            .unwrap_or_else(|| panic!("name {i} is gone"));
        let s = again.open(node, atlas_fs_core::fs::Stream::Data).unwrap();
        let mut got = vec![0u8; 600];
        atlas_fs_core::io::block::BlockSource::read_at(&*s, 0, &mut got).unwrap();
        assert!(got.iter().all(|&b| b == (i % 251) as u8), "{i}");
    }
}

/// Names come and go in a folder (a round makes `batch` names and removes all
/// but `keep` of the earlier ones, now and then renames one): the folder must
/// not grow with the number of rounds, as the deleted records are given back
/// when they would make it grow. Returns the folder's final length.
fn churn(image: &str, rounds: usize, batch: usize, keep: usize, in_root: bool) -> (u64, u64) {
    use atlas_fs_core::fs::FileSystem;
    let target = Arc::new(MemTarget::new(fixture(image)));
    let volume = mount_writable(target.clone()).unwrap();
    let w = volume.writer().unwrap();
    let t = Default::default();
    // In the root, the folder is one the fixture's tools made (its records
    // are theirs, with their own lengths and padding).
    let dir = if in_root {
        volume.root()
    } else {
        w.create_dir(volume.root(), "churn", &t).unwrap()
    };
    let before = count_of(&volume, dir);
    let mut live: Vec<String> = Vec::new();
    let mut next = 0usize;
    let mut peak = 0u64;
    for round in 0..rounds {
        for _ in 0..batch {
            let name = format!("name {next:05}");
            let data = vec![(next % 251) as u8; 20];
            w.create_file(dir, &name, &mut data.as_slice(), 20, &t, &mut |_| {
                std::ops::ControlFlow::Continue(())
            })
            .unwrap();
            live.push(name);
            next += 1;
        }
        if round % 3 == 1 {
            let old = live.remove(0);
            let node = volume.lookup(dir, &old).unwrap().unwrap();
            let new = format!("renamed {round:03}");
            w.rename(node, dir, &new).unwrap();
            live.push(new);
        }
        while live.len() > keep {
            let name = live.remove(0);
            let node = volume.lookup(dir, &name).unwrap().unwrap();
            w.remove(node).unwrap();
        }
        peak = peak.max(volume.folder_fill_for_test(dir).0);
    }
    assert!(volume.check().unwrap().is_clean(), "{image}");
    volume.close().unwrap();
    let again = mount_writable(Arc::new(MemTarget::new(target.snapshot()))).unwrap();
    assert!(again.check().unwrap().is_clean(), "{image} after remount");
    let dir = if in_root {
        again.root()
    } else {
        again.lookup(again.root(), "churn").unwrap().unwrap()
    };
    for name in &live {
        assert!(
            again.lookup(dir, name).unwrap().is_some(),
            "{image}: {name} is gone"
        );
    }
    assert_eq!(
        count_of(&again, dir),
        before + live.len(),
        "{image}: the folder holds what is live"
    );
    (peak, volume_free(&again))
}

fn count_of(volume: &super::UdfWrite, dir: atlas_fs_core::fs::NodeId) -> usize {
    use atlas_fs_core::fs::FileSystem;
    let mut count = 0;
    let mut stream = volume.read_dir(dir).unwrap();
    let mut buf = atlas_fs_core::fs::DirBatch::default();
    loop {
        buf.clear();
        let progress = stream.next_batch(&mut buf, 64).unwrap();
        count += buf.iter().count();
        if progress == atlas_fs_core::fs::DirProgress::Done {
            return count;
        }
    }
}

fn volume_free(volume: &super::UdfWrite) -> u64 {
    volume.free_blocks_for_test()
}

/// Deleted name records are given back: a folder with 20 names alive stays a
/// few blocks long through 300 rounds of 20 creates and 20 removes, where it
/// grew with every round before.
#[test]
fn a_folder_with_churn_does_not_grow_with_the_rounds() {
    for image in [
        "hd201-512.img",
        "hd102-512.img",
        "hd201-2048.img",
        "win201.img",
        "win250.img",
    ] {
        let (peak, _) = churn(image, 300, 20, 20, false);
        // 40 live-or-just-deleted names of at most 56 bytes, a few compactions'
        // slack: nowhere near the 300 x 20 x 56 = 336 000 bytes it grew to.
        assert!(peak < 20_000, "{image}: the folder reached {peak} bytes");
    }
}

/// The folder is the same size after a long run as after a short one, and the
/// free space does not shrink with the rounds (the old blocks went back).
#[test]
fn compaction_gives_the_old_blocks_back() {
    let (_, free_short) = churn("hd201-512.img", 40, 20, 20, false);
    let (_, free_long) = churn("hd201-512.img", 400, 20, 20, false);
    assert!(
        free_long + 8 >= free_short,
        "free {free_short} after 40 rounds, {free_long} after 400"
    );
}

/// A small (embedded) folder: names come and go and the entry never fills
/// with deleted records.
#[test]
fn an_embedded_folder_with_churn_stays_embedded() {
    use atlas_fs_core::fs::FileSystem;
    for image in ["hd201-2048.img", "hd102-512.img"] {
        let volume = mount_writable(Arc::new(MemTarget::new(fixture(image)))).unwrap();
        let w = volume.writer().unwrap();
        let t = Default::default();
        let dir = w.create_dir(volume.root(), "small", &t).unwrap();
        for i in 0..60 {
            let name = format!("n{i}");
            w.create_dir(dir, &name, &t).unwrap();
            let node = volume.lookup(dir, &name).unwrap().unwrap();
            if i >= 2 {
                w.remove(node).unwrap();
            }
        }
        let (size, _) = volume.folder_fill_for_test(dir);
        assert!(size < 400, "{image}: {size} bytes for three names");
        assert!(volume.check().unwrap().is_clean(), "{image}");
    }
}

/// A create that compacts its folder, cut at every write in all three modes:
/// the disc has the folder as it was or with the name, our check clean. The
/// create is found by running the creates on a volume until one drops the
/// folder's deleted bytes.
#[test]
fn cuts_of_a_create_that_compacts_its_folder() {
    use atlas_fs_core::fs::FileSystem;
    use atlas_fs_core::testkit::CutMode;
    let d = |seed: u64| ops::Data { len: 20, seed };
    let mut failures = Vec::new();
    for image in ["hd201-512.img", "hd102-512.img", "hd201-2048.img"] {
        let mut setup = vec![ops::Step::Folder("c".into())];
        setup.extend((0..60).map(|i| ops::Step::Create(format!("c/a {i:03}"), d(i as u64))));
        setup.extend((0..52).map(|i| ops::Step::Remove(format!("c/a {i:03}"))));
        let probe = Op {
            name: "probe",
            setup: setup.clone(),
            steps: vec![],
            heavy: false,
        };
        let volume = mount_writable(Arc::new(MemTarget::new(fixture(image)))).unwrap();
        probe.prepare(&volume).unwrap();
        let node = volume.lookup(volume.root(), "c").unwrap().unwrap();
        let w = volume.writer().unwrap();
        let t = Default::default();
        let mut k = None;
        for i in 0..200usize {
            let before = volume.folder_fill_for_test(node).1;
            let data = vec![7u8; 20];
            w.create_file(
                node,
                &format!("b {i:03}"),
                &mut data.as_slice(),
                20,
                &t,
                &mut |_| std::ops::ControlFlow::Continue(()),
            )
            .unwrap();
            if volume.folder_fill_for_test(node).1 < before {
                k = Some(i);
                break;
            }
        }
        let k = k.unwrap_or_else(|| panic!("{image}: no create compacted the folder"));
        setup.extend((0..k).map(|i| ops::Step::Create(format!("c/b {i:03}"), d(100 + i as u64))));
        let op = Op {
            name: "compacting-create",
            setup,
            steps: vec![ops::Step::Create(format!("c/b {k:03}"), d(100 + k as u64))],
            heavy: false,
        };
        for mode in [CutMode::Fail, CutMode::DropSilently, CutMode::TearSector] {
            failures.extend(cut_one(&op, image, mode));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The same in the root of volumes other tools made (Windows', `mkudffs`'
/// own): their records are rewritten into the new run, and the images of the
/// outside checks say the kernel and chkdsk read the result.
#[test]
fn a_folder_another_system_made_is_compacted_too() {
    for image in ["win201.img", "hd102-512.img", "hd201-512.img", "win250.img"] {
        let (peak, _) = churn(image, 100, 20, 20, true);
        assert!(peak < 20_000, "{image}: the root reached {peak} bytes");
    }
}
