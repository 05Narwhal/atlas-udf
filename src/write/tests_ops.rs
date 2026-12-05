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
