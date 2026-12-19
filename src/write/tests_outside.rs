// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Images for the outside checkers: Windows' `chkdsk` (through the check
//! queue), `udfinfo` and the Linux kernel's UDF driver.

use std::sync::Arc;

use atlas_fs_core::fs::{FileSystem, FileSystemWrite, NodeKind};
use atlas_fs_core::io::block::MemTarget;
use atlas_fs_core::testkit::ops::{self, Data, Op, Step};

use super::mount_writable;
use super::tests_ops::fixture;

/// Writes, for every packed volume, a copy changed by every operation kind
/// (`<name>.img`, `<name>.expect.json`) and an untouched copy
/// (`<name>-control.img`) into `ATLAS_UDF_OUTSIDE_DIR`. The changed copy gets
/// a tree under `atlas/` and, in what the volume already held, one file
/// overwritten, one removed and one file added inside a folder.
/// Run: `cargo test --release --lib outside_images -- --ignored`.
#[test]
#[ignore = "writes images for the outside checkers"]
fn outside_images() {
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_UDF_OUTSIDE_DIR").unwrap());
    let only = std::env::var("ATLAS_UDF_OUTSIDE_ONLY").ok();
    for image in super::tests::IMAGES
        .iter()
        .copied()
        .chain(["cdrw-empty.img", "dvdrw-empty.img"])
    {
        if only.as_deref().is_some_and(|o| !image.contains(o)) {
            continue;
        }
        let name = image.trim_end_matches(".img");
        let d = |len: u64, seed: u64| Data { len, seed };
        // The Windows volumes are packed without their tail (the last
        // anchors): the outside checkers get the whole partition when it is
        // given in `ATLAS_UDF_OUTSIDE_BASE`.
        let whole = std::env::var("ATLAS_UDF_OUTSIDE_BASE")
            .ok()
            .and_then(|base| std::fs::read(format!("{base}/{image}")).ok());
        let target = Arc::new(MemTarget::new(whole.unwrap_or_else(|| fixture(image))));
        let bytes = target.snapshot();
        ops::dump(
            &dir,
            &format!("x4-{name}-control"),
            "udf",
            &bytes,
            &ops::Tree::default(),
            &[],
        )
        .unwrap();
        let volume = mount_writable(target.clone()).unwrap();
        let mut steps = vec![
            Step::Folder("atlas".into()),
            Step::Folder("atlas/docs".into()),
            Step::Folder("atlas/docs/deep".into()),
            Step::Create("atlas/Hello World.txt".into(), d(100, 1)),
            Step::Create("atlas/UPPER.TXT".into(), d(0, 2)),
            Step::Create("atlas/lower.txt".into(), d(1, 3)),
            Step::Create("atlas/MiXed.Txt".into(), d(4097, 4)),
            Step::Create(
                "atlas/\u{dc}n\u{ef}code name \u{2713}.txt".into(),
                d(70_000, 5),
            ),
            Step::Create("atlas/a b.txt".into(), d(513, 6)),
            Step::Create("atlas/docs/deep/big.bin".into(), d(3 << 20, 9)),
            Step::Folder("atlas/many".into()),
        ];
        for i in 0..200 {
            steps.push(Step::Create(
                format!("atlas/many/file {i:05}"),
                d(16, 100 + i),
            ));
        }
        steps.extend([
            Step::Overwrite("atlas/lower.txt".into(), d(200_000, 30)),
            Step::Overwrite("atlas/docs/deep/big.bin".into(), d(5, 31)),
            Step::Remove("atlas/UPPER.TXT".into()),
        ]);
        // What the volume held before.
        let mut absent = vec!["atlas/UPPER.TXT".to_owned()];
        let mut files = Vec::new();
        let mut folder = None;
        for name in ops::top_names(&volume).unwrap() {
            let node = volume.lookup(volume.root(), &name).unwrap().unwrap();
            match volume.metadata(node).unwrap().kind {
                NodeKind::File if name != "hello.txt" => files.push(name),
                NodeKind::Directory if folder.is_none() && name != "atlas" => folder = Some(name),
                _ => {}
            }
        }
        if let Some(first) = files.first() {
            steps.push(Step::Overwrite(first.clone(), d(200_001, 40)));
        }
        if let Some(second) = files.get(1) {
            steps.push(Step::Remove(second.clone()));
            absent.push(second.clone());
        }
        if let Some(folder) = &folder {
            steps.push(Step::Create(format!("{folder}/added.bin"), d(5000, 41)));
        }
        let op = Op {
            name: "outside",
            setup: vec![],
            steps,
            heavy: false,
        };
        op.run(&volume).unwrap();
        let report = volume.check().unwrap();
        assert!(report.is_clean(), "{image}: {:?}", report.problems);
        volume.close().unwrap();
        ops::dump(
            &dir,
            &format!("x4-{name}"),
            "udf",
            &target.snapshot(),
            &op.after(),
            &absent,
        )
        .unwrap();
    }
}

/// Images a crash cut left, after the documented replay (the first write
/// repairs and closes), for the outside checkers: per volume and operation
/// kind a few cut points in each cut mode, written as
/// `x4c-<volume>-<operation>-<mode>-<after>.img` with an `expect.json` of
/// what the replayed volume holds (before or after; only what our own reader
/// shows after we asserted it is one of those).
/// `create-large` is cut in `Fail` mode on the Windows 2.50 volume only.
/// Run: `cargo test --release --lib outside_cut_images -- --ignored`.
#[test]
#[ignore = "writes images for the outside checkers"]
fn outside_cut_images() {
    use atlas_fs_core::io::block::BlockTarget;
    use atlas_fs_core::testkit::CutMode;
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_UDF_OUTSIDE_DIR").unwrap());
    let mut problems = Vec::new();
    for (image, block, whole_partition) in [
        ("hd102-512.img", 512u64, false),
        ("hd201-2048.img", 2048, false),
        ("win250.img", 512, true),
        ("win102.img", 2048, true),
        // Sparable (packet-written) volumes, 64 MiB each: run them with
        // `ATLAS_UDF_OUTSIDE_ONLY=<operation>` so the output stays small.
        ("cdrw-empty.img", 2048, false),
        ("dvdrw-empty.img", 2048, false),
    ] {
        // `ATLAS_UDF_OUTSIDE_IMAGE=<part of the name>` runs just those images.
        if std::env::var("ATLAS_UDF_OUTSIDE_IMAGE").is_ok_and(|only| !image.contains(&only)) {
            continue;
        }
        let sparable = image.ends_with("rw-empty.img");
        let name = image.trim_end_matches(".img");
        let base_bytes = || {
            let whole = whole_partition
                .then(|| std::env::var("ATLAS_UDF_OUTSIDE_BASE").ok())
                .flatten()
                .and_then(|base| std::fs::read(format!("{base}/{image}")).ok());
            whole.unwrap_or_else(|| fixture(image))
        };
        for op in ops::standard(block)
            .into_iter()
            .chain(super::tests_ops::extra_ops())
        {
            // `ATLAS_UDF_OUTSIDE_ONLY=<operation>` runs just that one.
            if std::env::var("ATLAS_UDF_OUTSIDE_ONLY").is_ok_and(|only| only != op.name) {
                continue;
            }
            let large = op.name == "create-large";
            if large && image != "win250.img" {
                continue;
            }
            if !large && !super::tests_ops::small_for_outside(&op, image) {
                continue;
            }
            let op = super::tests_ops::scaled_for_outside(op, image);
            let fresh = Arc::new(MemTarget::new(base_bytes()));
            let ignore = ops::top_names(&mount_writable(fresh.clone()).unwrap()).unwrap();
            {
                let volume = mount_writable(fresh.clone()).unwrap();
                op.prepare(&volume).unwrap();
                volume.close().unwrap();
            }
            let base = fresh.snapshot();
            let modes: &[CutMode] = if large {
                &[CutMode::Fail]
            } else {
                &[CutMode::TearSector, CutMode::DropSilently]
            };
            for &mode in modes {
                let mut seen = 0usize;
                // Cuts that left a file under two names before the replay: all
                // of them are written, marked `-both`.
                let mut doubles = 0usize;
                let mut wanted = std::collections::BTreeSet::new();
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
                        seen += 1;
                        let cut = mount_writable(Arc::new(MemTarget::new(bytes.to_vec())))
                            .map_err(|e| e.to_string())?;
                        let found = cut.check().map_err(|e| e.to_string())?;
                        let both =
                            format!("{:?}", found.problems).contains("says 1 names, 2 found");
                        // And the first four, then every 7th, up to six per mode.
                        if both {
                            doubles += 1;
                        } else if !(seen <= 4 || seen.is_multiple_of(7))
                            || wanted.len() >= if sparable { 3 } else { 6 }
                        {
                            return Ok(());
                        } else {
                            wanted.insert(after);
                        }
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
                        let expect = if op.name == "many-files" {
                            ops::Tree::default()
                        } else {
                            [op.before(), op.after()]
                                .into_iter()
                                .find(|t| ops::verify(&volume, t, true, &ignore).is_empty())
                                .ok_or_else(|| "neither before nor after".to_owned())?
                        };
                        let tag = format!("{mode:?}").to_lowercase();
                        let op_name = op.name.replace(|c: char| !c.is_ascii_alphanumeric(), "-");
                        ops::dump(
                            &dir,
                            &format!(
                                "x4c-{name}-{op_name}-{tag}-{after}{}",
                                if both { "-both" } else { "" }
                            ),
                            "udf",
                            &target.snapshot(),
                            &expect,
                            &[],
                        )
                        .map_err(|e| e.to_string())
                    },
                );
                if doubles == 0 && matches!(op.name, "rename-in-place" | "move-across-folders") {
                    problems.push(format!(
                        "{image} / {} / {mode:?}: no cut left both names",
                        op.name
                    ));
                }
                match result {
                    Ok(done) => problems.extend(
                        done.failures
                            .iter()
                            .map(|f| format!("{image} / {} / {mode:?}: {}", op.name, f.message)),
                    ),
                    Err(e) => {
                        problems.push(format!("{image} / {}: uncut run failed: {e}", op.name))
                    }
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Images whose folder moved to one new run (its entry had no room for
/// another extent), then a rename and a remove on the same mount, for the
/// outside checkers: `x7-fullfolder-<volume>.img` with an `expect.json`.
/// Run: `cargo test --release --lib outside_images_after_a_folder_move -- --ignored`.
#[test]
#[ignore = "writes images for the outside checkers"]
fn outside_images_after_a_folder_move() {
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_UDF_OUTSIDE_DIR").unwrap());
    for image in [
        "hd201-512.img",
        "hd201-2048.img",
        "hd102-512.img",
        "win201.img",
    ] {
        let n = super::tests_ops::names_until_the_extents_are_full(image);
        let d = |seed: u64| Data { len: 600, seed };
        let mut steps: Vec<Step> = (n..n + 40)
            .map(|i| Step::Create(format!("many/file {i:05}"), d(i as u64)))
            .collect();
        steps.push(Step::Rename(
            "many/file 00003".into(),
            "many/renamed after the move".into(),
        ));
        steps.push(Step::Remove(format!("many/file {:05}", n - 1)));
        steps.push(Step::Remove(format!("many/file {:05}", n + 7)));
        let mut setup = vec![Step::Folder("many".into())];
        setup.extend((0..n).map(|i| Step::Create(format!("many/file {i:05}"), d(i as u64))));
        let op = Op {
            name: "full-folder",
            setup,
            steps,
            heavy: false,
        };
        let target = Arc::new(MemTarget::new(fixture(image)));
        let volume = mount_writable(target.clone()).unwrap();
        op.prepare(&volume).unwrap();
        let whole = op.after();
        op.run(&volume).unwrap();
        assert!(volume.check().unwrap().is_clean(), "{image}");
        volume.close().unwrap();
        let name = image.trim_end_matches(".img");
        ops::dump(
            &dir,
            &format!("x7-fullfolder-{name}"),
            "udf",
            &target.snapshot(),
            &whole,
            &[],
        )
        .unwrap();
    }
}

/// Images after names came and went in one folder until it was rewritten
/// without its deleted records (several times), for the outside checkers:
/// `x7-churn-<volume>.img` with an `expect.json`.
/// Run: `cargo test --release --lib outside_images_after_churn -- --ignored`.
#[test]
#[ignore = "writes images for the outside checkers"]
fn outside_images_after_churn() {
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_UDF_OUTSIDE_DIR").unwrap());
    // In a folder of its own, and in the root of the volumes other tools made.
    for (image, root) in [
        ("hd201-512.img", false),
        ("hd201-2048.img", false),
        ("hd102-512.img", false),
        ("win201.img", false),
        ("hd102-512.img", true),
        ("win201.img", true),
        ("win250.img", true),
    ] {
        let at = if root { "" } else { "churn/" };
        let d = |seed: u64| Data { len: 20, seed };
        let mut steps = Vec::new();
        let mut next = 0usize;
        for round in 0..60usize {
            for _ in 0..20 {
                steps.push(Step::Create(format!("{at}name {next:05}"), d(next as u64)));
                next += 1;
            }
            if round >= 1 {
                for old in (next - 40)..(next - 20) {
                    steps.push(Step::Remove(format!("{at}name {old:05}")));
                }
            }
        }
        steps.push(Step::Rename(
            format!("{at}name {:05}", next - 1),
            format!("{at}renamed"),
        ));
        let op = Op {
            name: "churn",
            setup: if root {
                vec![]
            } else {
                vec![Step::Folder("churn".into())]
            },
            steps,
            heavy: false,
        };
        let target = Arc::new(MemTarget::new(fixture(image)));
        let volume = mount_writable(target.clone()).unwrap();
        op.prepare(&volume).unwrap();
        op.run(&volume).unwrap();
        assert!(volume.check().unwrap().is_clean(), "{image}");
        volume.close().unwrap();
        let name = image.trim_end_matches(".img");
        ops::dump(
            &dir,
            &format!("x7-churn{}-{name}", if root { "root" } else { "" }),
            "udf",
            &target.snapshot(),
            &op.after(),
            &[],
        )
        .unwrap();
    }
}
