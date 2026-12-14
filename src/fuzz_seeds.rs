// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Seed inputs for the UDF fuzz target in `fuzz/`.

use super::test_image::{Entry, Opts, Piece, build};

fn tree() -> Vec<Entry> {
    vec![
        Entry::file("readme.txt", b"hello disc"),
        Entry::dir("Docs", vec![Entry::file("Report.txt", &[7u8; 3000])]),
        Entry::pieces(
            "sparse.bin",
            vec![
                Piece::Data(vec![1u8; 100]),
                Piece::Hole(3000),
                Piece::Data(vec![2u8; 50]),
            ],
        ),
        Entry::link("current", "../lib/x"),
    ]
}

/// A plain image, one with metadata partition, extended entries and long
/// allocation descriptors, and one with small sectors and embedded data.
pub fn volumes() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("udf-plain", build(&tree(), &Opts::default())),
        (
            "udf-metadata",
            build(
                &tree(),
                &Opts {
                    metadata: true,
                    extended: true,
                    long_ads: true,
                    ..Opts::default()
                },
            ),
        ),
        (
            "udf-embedded-512",
            build(
                &tree(),
                &Opts {
                    sector: 512,
                    embed: 64,
                    ..Opts::default()
                },
            ),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use atlas_fs_core::fs::FileSystem;
    use atlas_fs_core::io::block::MemSource;

    use super::volumes;

    /// The largest input the fuzz run accepts (`-max_len=1048576`).
    const MAX_SEED: usize = 1 << 20;

    /// Writes the seeds into `$ATLAS_FUZZ_SEEDS/udf_mount`. Run it with
    /// `cargo test --lib write_fuzz_seeds -- --ignored`.
    #[test]
    #[ignore = "writes files; run by the fuzz CI job"]
    fn write_fuzz_seeds() {
        let Some(root) = std::env::var_os("ATLAS_FUZZ_SEEDS") else {
            return;
        };
        let mount_dir = Path::new(&root).join("udf_mount");
        fs::create_dir_all(&mount_dir).expect("create seed directory");
        for (name, image) in volumes() {
            fs::write(mount_dir.join(name), &image).expect("write mount seed");
        }
        // The write-once references (X7), cut to end at their VAT.
        for (name, image) in disc_seeds() {
            fs::write(mount_dir.join(name), &image).expect("write mount seed");
        }
    }

    /// mkudffs VAT images (1.50 and 2.00+ forms), under the input limit.
    fn disc_seeds() -> Vec<(String, Vec<u8>)> {
        ["vat-cdr-1.50", "vat-cdr", "vat-dvdr", "vat-bdr-2.60"]
            .into_iter()
            .map(|name| {
                let path = format!("{}/fixtures/{name}.img.zst", env!("CARGO_MANIFEST_DIR"));
                let packed = fs::read(path).expect("fixture");
                (
                    format!("udf-{name}"),
                    zstd::decode_all(packed.as_slice()).expect("unpack"),
                )
            })
            .collect()
    }

    /// Every seed fits the run's input limit, mounts and lists its root.
    #[test]
    fn mount_seeds_are_valid_and_small() {
        for (name, image) in volumes() {
            assert!(image.len() <= MAX_SEED, "{name}: {} bytes", image.len());
            let volume = crate::mount(Arc::new(MemSource::new(image)))
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(volume.read_dir(volume.root()).is_ok(), "{name}");
        }
        for (name, image) in disc_seeds() {
            assert!(image.len() <= MAX_SEED, "{name}: {} bytes", image.len());
            let volume = crate::mount(Arc::new(MemSource::new(image)))
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(volume.read_dir(volume.root()).is_ok(), "{name}");
        }
    }
}
