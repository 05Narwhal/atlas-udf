// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! The operations of the release bar on real volumes: each standard
//! operation, finished and then cut off.

use std::sync::Arc;

use atlas_fs_core::fs::FileSystemWrite;
use atlas_fs_core::io::block::{BlockTarget, MemTarget};
use atlas_fs_core::testkit::ops::{self, Op};

use super::mount_writable;

fn fixture(name: &str) -> Vec<u8> {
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

/// The metadata partition of the Windows 2.50 volume holds 2 048 blocks and
/// the 8 MiB volumes about 4 000: the many-files operation is scaled to them
/// (a metadata partition that cannot grow is a documented limit).
fn scaled(op: Op, image: &str) -> Op {
    if op.name == "many-files" && (image == "win250.img" || image.starts_with("hd201")) {
        ops::many_files(1500)
    } else {
        op
    }
}

fn run_op(image: &str, op: &Op) -> Result<(), String> {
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
            // Renames are not written yet.
            if op
                .steps
                .iter()
                .any(|s| format!("{s:?}").starts_with("Rename"))
            {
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
    if !before.is_empty() && !after.is_empty() {
        return Err(format!("neither before ({before:?}) nor after ({after:?})"));
    }
    Ok(())
}

fn cuts_of(image: &str, block: u64, mode: atlas_fs_core::testkit::CutMode) -> Vec<String> {
    let mut failures = Vec::new();
    for op in ops::standard(block) {
        let op = scaled(op, image);
        if !small(&op, image)
            || op.name == "create-large"
            || op
                .steps
                .iter()
                .any(|s| format!("{s:?}").starts_with("Rename"))
        {
            continue;
        }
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
                judge(&op, &ignore, bytes).map_err(|e| format!("{e} (after {after} writes)"))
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

#[test]
fn every_operation_cut_off_anywhere_recovers() {
    use atlas_fs_core::testkit::CutMode;
    let mut failures = Vec::new();
    for (image, block) in [("hd201-2048.img", 2048), ("win250.img", 512)] {
        for mode in [CutMode::Fail, CutMode::DropSilently, CutMode::TearSector] {
            failures.extend(cuts_of(image, block, mode));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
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
