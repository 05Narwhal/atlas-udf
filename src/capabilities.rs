// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.
//! What this crate can do, as data (Y5 A1). The README table is generated from it;
//! `tests/capabilities.rs` fails when the two drift apart.

use atlas_fs_core::capability::{Capabilities, Cell, Feature as F, Kind, Level as L};

const UDF_READ: &[Cell] = &[
    Cell::new(F::Browse, L::GeneratedImages).proof("release:UDF (in place)"),
    Cell::new(F::ReadData, L::GeneratedImages).proof("release:UDF (in place)"),
    Cell::new(F::SparseFiles, L::Implemented),
    Cell::new(F::SymLinks, L::Implemented),
    Cell::new(F::Other("Write-once media (VAT)"), L::GeneratedImages)
        .proof("release:UDF VAT and sparable"),
    Cell::new(F::Other("Sparable media"), L::GeneratedImages)
        .proof("release:UDF VAT and sparable")
        .note("CD-RW and DVD-RW"),
    Cell::new(F::Journal, L::NotApplicable),
    Cell::new(F::Compression, L::NotApplicable),
];

const UDF_WRITE: &[Cell] = &[
    Cell::new(F::Create, L::GeneratedImages)
        .proof("release:UDF (in place)")
        .note("kernel mount, udfinfo and Windows chkdsk"),
    Cell::new(F::Rename, L::Partial)
        .proof("release:UDF (in place)")
        .note("a power cut during a rename or move can leave the file under both names"),
    Cell::new(F::Remove, L::GeneratedImages).proof("release:UDF (in place)"),
    Cell::new(F::Overwrite, L::GeneratedImages).proof("release:UDF (in place)"),
    Cell::new(F::Other("Append to write-once media"), L::GeneratedImages)
        .proof("release:UDF VAT and sparable")
        .note("on an emulated drive; a real burner is a hand-check"),
    Cell::new(F::Check, L::GeneratedImages).proof("release:UDF (in place)"),
    Cell::new(F::CrashSafety, L::Partial)
        .proof("release:UDF (in place); release:UDF VAT and sparable")
        .note("replay is the documented first write; see the rename caveat"),
    Cell::new(F::VerifyAfterWrite, L::Implemented).proof("test:a_copy_that_reads_back_wrong_stops_and_names_the_file").note("every file copied in is read back after the commit and compared with the source (Y5 A2, in the app's writer); a difference stops the job and names the file; on by default except NTFS on Windows"),
    Cell::new(F::RepairInWrite, L::NotSupported).note("contract in Y5 A1, engine work later"),
];

/// What this crate reads and writes, per feature, and how each is known.
pub const CAPABILITIES: &[Capabilities] = &[
    Capabilities::new("udf", "UDF", Kind::Filesystem, UDF_READ, UDF_WRITE)
        .crate_name("atlas-udf")
        .limits(&[
        "In-place writing is for rewritable media and images; write-once volumes, strategy 4096 and a volume another system left open are read-only for it.",
        ]),
];
