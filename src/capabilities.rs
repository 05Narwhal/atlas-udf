// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.
//! What this crate can do, as data (Y5 A1). The README table is generated from it;
//! `tests/capabilities.rs` fails when the two drift apart.

use atlas_fs_core::capability::{Capabilities, Cell, Feature as F, Kind, Level as L};

const UDF_READ: &[Cell] = &[
    Cell::new(F::Browse, L::RealImages)
        .proof("release:UDF (in place); test:discs_other_tools_wrote")
        .note("volumes Windows formatted (1.02 to 2.50) and mkudffs made, discs mastered by Windows' IMAPI2 (1.02 to 2.50, plain and ISO bridge) and by genisoimage -udf; no disc macOS wrote has been tried"),
    Cell::new(F::ReadData, L::RealImages)
        .proof("release:UDF (in place); test:discs_other_tools_wrote"),
    Cell::new(F::SparseFiles, L::RealImages)
        .proof("test:links_and_holes_the_kernel_wrote"),
    Cell::new(F::SymLinks, L::RealImages).proof("test:links_and_holes_the_kernel_wrote"),
    Cell::new(F::Other("Write-once media (VAT)"), L::GeneratedImages)
        .proof("release:UDF VAT and sparable")
        .note("UDF 1.50 to 2.60"),
    Cell::new(F::Other("Sparable media"), L::GeneratedImages)
        .proof("release:UDF VAT and sparable")
        .note("CD-RW and DVD-RW"),
    Cell::new(F::Journal, L::NotApplicable),
    Cell::new(F::Compression, L::NotApplicable),
];

const UDF_WRITE: &[Cell] = &[
    Cell::new(F::Create, L::RealImages)
        .proof("release:UDF (in place)")
        .note("kernel mount, udfinfo and Windows chkdsk; rewritable media and images, written in place on UDF 1.02 and 2.01 (mkudffs) and 1.02 to 2.50 (Windows format, 2.50 with its metadata partition), and CD-RW and DVD-RW sparable volumes; 2.60 is accepted but no rewritable 2.60 volume has been made to try it; the mount for writing refuses, writing nothing: a write-protected volume (mastered discs), a write-once or read-only partition, ICB strategy 4096, a revision above 2.60, and a volume another system left open, damaged (two files on one block included) or not consistent"),
    Cell::new(F::Rename, L::RealImages)
        .proof("release:UDF (in place); test:a_cut_file_rename_loses_one_name_and_never_the_file")
        .note("a power cut during a rename or move can leave both names until the next write, whose replay keeps one"),
    Cell::new(F::Remove, L::RealImages).proof("release:UDF (in place)"),
    Cell::new(F::Overwrite, L::RealImages).proof("release:UDF (in place)"),
    Cell::new(F::Other("Append to write-once media"), L::GeneratedImages)
        .proof("release:UDF VAT and sparable")
        .note("VAT forms 1.50 and 2.00+; new volumes are UDF 2.01 on CD-R and DVD-R and 2.50 on BD-R; on an emulated drive; no real burner has been tried"),
    Cell::new(F::Check, L::RealImages).proof("release:UDF (in place)"),
    Cell::new(F::CrashSafety, L::RealImages)
        .proof("release:UDF (in place); release:UDF VAT and sparable")
        .note("a volume Disk Atlas left open is replayed by the next write; until then a read shows what the cut left"),
    Cell::new(F::VerifyAfterWrite, L::Implemented).proof("test:a_copy_that_reads_back_wrong_stops_and_names_the_file").note("every file copied in is read back after the commit and compared with the source (done by Disk Atlas, not by this crate); a difference stops the job and names the file; on by default except NTFS on Windows"),
    Cell::new(F::RepairInWrite, L::NotSupported).note("nothing is repaired: a damaged or inconsistent volume is refused for writing until the disk check of the system that wrote it has run; only a volume Disk Atlas itself left open is replayed"),
];

/// What this crate reads and writes, per feature, and how each is known.
pub const CAPABILITIES: &[Capabilities] = &[
    Capabilities::new("udf", "UDF", Kind::Filesystem, UDF_READ, UDF_WRITE)
        .crate_name("atlas-udf")
        .limits(&[
        "In-place writing is for rewritable media and images; mastered (write-protected) discs, write-once volumes, strategy 4096, a revision above 2.60 and a volume that is damaged or that another system left open are read-only for it.",
        "A power cut during a rename or move can leave a file or folder under both names, with no data lost, until the next write on the volume, whose replay keeps one: the name the file had or the one it was getting. Removing one of a file's two names as that write removes exactly that one.",
        "The volume UUID is the first 16 characters of the volume set identifier when they are hexadecimal digits (a 64-bit number), as UDF asks; a volume whose identifier starts otherwise has none.",
        "The search-index marker (`identity`) comes from the integrity descriptor's recording time, next unique ID and counts (and a write-once disc's VAT length): a system that changes a disc without recording it there is not noticed. A volume without a readable integrity descriptor has no identity.",
        "The health verdict reads the logical volume descriptor's write-protect flags, each partition's access type and the integrity descriptor (left open by another system: refused as unfinished; by Disk Atlas: allowed after its replay). A write-once volume has no verdict. Damage in the tree is found by `write_check`, which the first write repeats.",
        ]),
];
