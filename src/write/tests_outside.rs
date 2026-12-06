// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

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
    for image in super::tests::IMAGES {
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
