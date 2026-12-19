// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Discs other tools wrote: Windows' IMAPI2 mastering and `genisoimage -udf`
//! (the UDF/ISO bridge discs burning suites make). The images are not in the
//! repository: `ATLAS_UDF_COMPAT_DIR` holds `tree/` and `*.img` made from it.
//! Run: `cargo test --release --lib discs_other_tools_wrote -- --ignored --nocapture`.

use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem, NodeId, NodeKind, Stream};
use atlas_fs_core::io::block::{MemSource, MemTarget};

/// Compares the folder `dir` of `volume` with the host folder it was made
/// from, names and bytes; counts the files. `longest` is where the writer
/// cut names (`genisoimage -J` gives the UDF tree Joliet's 64 characters; the
/// kernel reads the same names).
fn same(volume: &dyn FileSystem, dir: NodeId, host: &Path, longest: usize, files: &mut usize) {
    let mut stream = volume.read_dir(dir).unwrap();
    let mut batch = DirBatch::default();
    let mut listed = Vec::new();
    loop {
        batch.clear();
        let progress = stream.next_batch(&mut batch, 64).unwrap();
        listed.extend(batch.iter().map(|e| (e.name.to_owned(), e.node, e.kind)));
        if progress == DirProgress::Done {
            break;
        }
    }
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    let mut expected: Vec<(String, std::path::PathBuf)> = std::fs::read_dir(host)
        .unwrap()
        .map(|e| e.unwrap())
        .map(|e| {
            let name = e.file_name().into_string().unwrap();
            (name.chars().take(longest).collect(), e.path())
        })
        .collect();
    expected.sort();
    let names: Vec<&str> = listed.iter().map(|e| e.0.as_str()).collect();
    let paths: Vec<_> = expected.iter().map(|e| e.1.clone()).collect();
    let expected: Vec<String> = expected.into_iter().map(|e| e.0).collect();
    assert_eq!(names, expected, "{}", host.display());
    for ((_, node, kind), path) in listed.into_iter().zip(paths) {
        if path.is_dir() {
            assert_eq!(kind, NodeKind::Directory, "{}", path.display());
            same(volume, node, &path, longest, files);
        } else {
            assert_eq!(kind, NodeKind::File, "{}", path.display());
            let source = volume.open(node, Stream::Data).unwrap();
            let mut got = vec![0u8; usize::try_from(source.len()).unwrap()];
            source.read_at(0, &mut got).unwrap();
            assert_eq!(got, std::fs::read(&path).unwrap(), "{}", path.display());
            *files += 1;
        }
    }
}

/// Symbolic links and a sparse file as the Linux kernel wrote them:
/// `ATLAS_UDF_KERNEL_DIR` holds `kernel.img` (a `mkudffs` volume filled
/// through a mount) and `holes.expect`, the sparse file as the kernel read it.
#[test]
#[ignore = "reads images made outside the repository"]
fn links_and_holes_the_kernel_wrote() {
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_UDF_KERNEL_DIR").unwrap());
    let image = std::fs::read(dir.join("kernel.img")).unwrap();
    let volume = super::mount(Arc::new(MemSource::new(image))).unwrap();
    let find = |parent, name| volume.lookup(parent, name).unwrap().unwrap();
    let read = |node| {
        let source = volume.open(node, Stream::Data).unwrap();
        let mut got = vec![0u8; usize::try_from(source.len()).unwrap()];
        source.read_at(0, &mut got).unwrap();
        got
    };
    let link = find(volume.root(), "link");
    assert_eq!(volume.metadata(link).unwrap().kind, NodeKind::Symlink);
    assert_eq!(read(link), b"target.txt");
    let up = find(find(volume.root(), "dir"), "up");
    assert_eq!(read(up), b"../target.txt");
    let holes = read(find(volume.root(), "holes"));
    assert!(holes == std::fs::read(dir.join("holes.expect")).unwrap());
    // What the kernel filled and unmounted is sound enough to write: the
    // writer's refusals (two files on one block among them) do not fire.
    let image = std::fs::read(dir.join("kernel.img")).unwrap();
    let writable = super::mount_writable(Arc::new(MemTarget::new(image))).unwrap();
    assert!(!writable.write_check().unwrap());
}

#[test]
#[ignore = "reads images made outside the repository"]
#[allow(clippy::print_stdout)]
fn discs_other_tools_wrote() {
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_UDF_COMPAT_DIR").unwrap());
    let mut images = 0;
    let mut failed = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("img") {
            continue;
        }
        images += 1;
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let bytes = std::fs::read(&path).unwrap();
        let longest = if name.starts_with("geniso-bridge") {
            64
        } else {
            usize::MAX
        };
        let outcome = std::panic::catch_unwind(|| {
            let volume = super::mount(Arc::new(MemSource::new(bytes.clone()))).unwrap();
            let mut files = 0;
            same(
                &volume,
                volume.root(),
                &dir.join("tree"),
                longest,
                &mut files,
            );
            files
        });
        let Ok(files) = outcome else {
            failed.push(name);
            continue;
        };
        // A mastered disc is read-only for the writer, and stays as it was.
        let target = Arc::new(MemTarget::new(bytes.clone()));
        let writing = match super::mount_writable(target.clone()) {
            Ok(volume) => format!("write_check {:?}", volume.write_check()),
            Err(error) => format!("refused: {error:?}"),
        };
        assert!(target.snapshot() == bytes, "{name} was written");
        println!("{name}: {files} files match; {writing}");
    }
    assert!(images > 0, "no images in {}", dir.display());
    assert!(failed.is_empty(), "differ: {failed:?}");
}
