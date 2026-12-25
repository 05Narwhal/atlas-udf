# atlas-udf

[![crates.io](https://img.shields.io/crates/v/atlas-udf.svg)](https://crates.io/crates/atlas-udf) [![docs](https://img.shields.io/badge/docs-disk--atlas.julianloy.com-blue)](https://disk-atlas.julianloy.com/docs) [![CI](https://github.com/05Narwhal/atlas-udf/actions/workflows/ci.yml/badge.svg)](https://github.com/05Narwhal/atlas-udf/actions/workflows/ci.yml) ![License](https://img.shields.io/crates/l/atlas-udf.svg)

**A UDF reader and writer for DVDs, Blu-ray discs and disc images.**

UDF (ECMA-167, OSTA UDF 1.02 to 2.60) is the filesystem of DVD-Video, Blu-ray and many data discs. `atlas-udf` mounts such a disc or image from any `BlockSource` and implements `atlas_fs_core::fs::FileSystem`.

## Features

- Anchor volume descriptor pointer and volume descriptor sequences; sector sizes of **512, 2048 and 4096** bytes.
- **Physical, metadata, sparable and virtual partitions**: write-once discs (CD-R, DVD±R, BD-R) are read through their virtual allocation table (UDF 1.50 and 2.00+ forms), opened at the last whole one; CD-RW and DVD-RW through their sparing table.
- **Volume identity and state**: `identity()` (a key for a saved search index), `volume_uuid()`, `link_count()`, `health()` (whether a write mount would accept the volume as it stands: write-protect flags, partition access types, an unclosed integrity descriptor) and `capabilities()`.
- **File entries and extended file entries**, short and long allocation descriptors, data embedded in the entry, and sparse files.
- Symbolic links, Unicode (dstring) names and timestamps.

## What it has been tried on

- **Read:** volumes formatted by Windows (UDF 1.02 to 2.50) and by `mkudffs`, discs mastered by Windows' IMAPI2 (1.02 to 2.50, plain and ISO 9660 bridge) and by `genisoimage -udf` (plain and bridge; with `-J` it stores names cut at 64 characters, and they read as the Linux kernel reads them), symbolic links and sparse files written by the Linux kernel. No disc written by macOS has been tried.
- **Write:** in place on UDF 1.02 and 2.01 (`mkudffs`) and 1.02 to 2.50 (Windows format), on CD-RW and DVD-RW sparable volumes, and appending to VAT volumes (1.50 to 2.60). 2.60 is accepted in place but no rewritable 2.60 volume has been made to try it.
- **Real discs and burners** have not been tried.

## Quick start

```rust,no_run
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem};
use atlas_fs_core::io::file::FileSource;

fn list(image: &Path) -> atlas_fs_core::error::Result<()> {
    let source = Arc::new(FileSource::open(image)?);
    let volume = atlas_udf::mount(source)?;
    println!("{}", volume.info().name);

    let mut stream = volume.read_dir(volume.root())?;
    let mut batch = DirBatch::new();
    while stream.next_batch(&mut batch, 256)? == DirProgress::More {}
    for entry in batch.iter() {
        println!("{}", entry.name);
    }
    Ok(())
}
```

## Dependencies

Uses `atlas-iso9660` for its date arithmetic and `atlas-fs-core` for the shared types.

## Safety and robustness

- **No `unsafe`.** The crate is `#![forbid(unsafe_code)]`.
- **On-disk bytes are hostile.** Every length, offset and count read from a disk is validated before use. Damage is returned as an error, never a panic, an unchecked index or an unbounded loop.
- **Lints enforce it.** Clippy's `indexing_slicing`, `arithmetic_side_effects`, `unwrap_used`, `expect_used` and `panic` lints are on for the library code.
- **Writing is explicit.** The reader never writes. A volume another system left open, or one that is damaged or not consistent, is refused for writing (`Error::ReadOnly`), and nothing is written to it. The writer (`mount_writable`) changes rewritable and sparable (CD-RW) volumes in place; `mount_append` plans an append to a write-once (VAT, UDF 1.50 and 2.00+ forms) volume as a stream of sectors, written only when the caller writes the plan. On a write-once volume a change list may create, overwrite, rename, move and remove: each is an append (a file's entry is written again under the same virtual block; a removed name is dropped from its rewritten folder), and the new VAT is the commit. `new_volume` lays out a new volume for a blank CD-R, DVD-R or BD-R (the `mkudffs` layout, the first VAT on the last sector of a write unit) and `AppendPlan::then` joins it to the first change list, so a first burn is one stream from sector 0; a cut before the first VAT opens as an unfinished disc (`is_unfinished_disc`), not as damage. `set_write_unit` pads every plan so it ends on the medium's write unit. Not yet: other UDF revisions for new volumes (one per medium, the `mkudffs` default).
- **Fuzzed.** `cargo-fuzz` targets in `fuzz/` run the reader, the in-place writer and the write-once appender on arbitrary bytes.

## Feature flags

- `test-util`: exposes the synthetic test image builders and fuzz seed inputs this crate's own tests use, for tests of crates built on it. It is not part of the stable API.

## Install

```toml
[dependencies]
atlas-udf = "26.2.0-a"
```

Versions follow `26.MAJOR.MINOR-STAGE`: the year, the major and minor version, and a stage letter (`a` alpha, `b` beta, `s` stable). Cargo treats a stage suffix as a pre-release, so name the version exactly as above.

Minimum supported Rust version: 1.88 (edition 2024).

## Documentation

Guides and reference live at [disk-atlas.julianloy.com/docs](https://disk-atlas.julianloy.com/docs).

## Licence

MPL-2.0 (see [LICENSE](LICENSE)). Releases before 26.1.1-a were published under MIT OR Apache-2.0 and stay under it.

<!-- atlas-family -->
## The atlas family

`atlas-udf` is one of the `atlas-*` crates: safe-Rust readers, and for many formats writers, for disks and disk images, built for [Disk Atlas](https://github.com/05Narwhal/DiskAtlas), a fast cross-platform file explorer that reads disks the host OS cannot. Most share the traits in [`atlas-fs-core`](https://github.com/05Narwhal/atlas-fs-core).

| Crate | What it does |
|---|---|
| [`atlas-fs-core`](https://github.com/05Narwhal/atlas-fs-core) | Core traits and types for reading filesystems and disk images: BlockSource, FileSystem, DirStream and one error type |
| [`atlas-affs`](https://github.com/05Narwhal/atlas-affs) | Read and write Amiga OFS and FFS volumes (ADF floppies and HDF hard disk images): hash-table folders, extension blocks, bitmaps, international mode and long names |
| [`atlas-apfs`](https://github.com/05Narwhal/atlas-apfs) | Read and write APFS containers: checkpoints, object maps, volumes, snapshots, sealed volumes, extended attributes and decmpfs compression |
| [`atlas-archive`](https://github.com/05Narwhal/atlas-archive) | Read-only parsers for cpio, ar, CAB, LHA and StuffIt archives, with their decompressors, in safe Rust |
| [`atlas-bitlocker`](https://github.com/05Narwhal/atlas-bitlocker) | Read and write BitLocker encrypted volumes: FVE metadata, password and recovery-password unlock, AES-XTS and AES-CBC sector decryption |
| [`atlas-btrfs`](https://github.com/05Narwhal/atlas-btrfs) | Read and write Btrfs volumes: copy-on-write transactions, subvolumes, inline, regular and sparse extents, zlib, LZO and zstd read and written, four checksum kinds |
| [`atlas-casefold`](https://github.com/05Narwhal/atlas-casefold) | The case-insensitive name fold of Linux casefold folders (ext4 and F2FS, Unicode 12.1): canonical decomposition, full case folding, default ignorables removed |
| [`atlas-corestorage`](https://github.com/05Narwhal/atlas-corestorage) | Read and write Apple Core Storage volumes: FileVault 2 and Mac OS Extended (Journaled, Encrypted) unlock by passphrase or recovery key, the logical-to-physical map, and a decrypting block source for the HFS+ volume inside |
| [`atlas-cramfs`](https://github.com/05Narwhal/atlas-cramfs) | Read cramfs images (both byte orders, any block size, explicit holes, the padded boot-sector form) and rebuild one with changes |
| [`atlas-dc42`](https://github.com/05Narwhal/atlas-dc42) | Read DiskCopy 4.2 floppy disk images |
| [`atlas-dmg`](https://github.com/05Narwhal/atlas-dmg) | Read and write Apple disk images (UDIF .dmg): zlib, bzip2, LZFSE, LZMA and ADC chunks, plus a bounded property list parser |
| [`atlas-dsstore`](https://github.com/05Narwhal/atlas-dsstore) | Read and write the macOS Finder .DS_Store file: its buddy allocator and B-tree, every record kept, and the Trash put-back records |
| [`atlas-erofs`](https://github.com/05Narwhal/atlas-erofs) | Read EROFS images (Android and container read-only filesystem): uncompressed, chunked, LZ4, LZMA, DEFLATE and Zstandard compressed files, xattrs |
| [`atlas-exfat`](https://github.com/05Narwhal/atlas-exfat) | Read and write exFAT volumes: boot sector, allocation bitmap, entry sets, contiguous and chained files |
| [`atlas-ext`](https://github.com/05Narwhal/atlas-ext) | Read and write ext2, ext3 and ext4 volumes: extents and block maps, htree and casefold folders, inline data, extended attributes, metadata checksums and journal replay |
| [`atlas-f2fs`](https://github.com/05Narwhal/atlas-f2fs) | Read and write F2FS volumes straight on the volume (checkpoints, roll-forward recovery, POSIX ACLs, compressed clusters) without a driver or a mount |
| [`atlas-fat`](https://github.com/05Narwhal/atlas-fat) | Read and write FAT12, FAT16 and FAT32 volumes: boot sector, cluster chains, 8.3 and long names |
| [`atlas-hfs`](https://github.com/05Narwhal/atlas-hfs) | Read and write classic HFS (Mac OS Standard) volumes: master directory block, catalog and extents B-trees, forks, Mac text encodings |
| [`atlas-hfsplus`](https://github.com/05Narwhal/atlas-hfsplus) | Read and write HFS+ and HFSX volumes: catalog and extents B-trees, hard links, decmpfs compression, extended attributes and journal replay |
| [`atlas-hop`](https://github.com/05Narwhal/atlas-hop) | Hop: encrypted, resumable peer-to-peer file transfer over QUIC. Pinned mutual TLS, chunk hashes, a resume journal, hardened manifest and name parsing |
| [`atlas-iso9660`](https://github.com/05Narwhal/atlas-iso9660) | Read ISO 9660 (ECMA-119) discs with Joliet and Rock Ridge extensions |
| [`atlas-ldm`](https://github.com/05Narwhal/atlas-ldm) | Windows Dynamic Disks (LDM): read the database, build simple, spanned, striped, mirrored and RAID-5 volumes, write through to the first three |
| [`atlas-littlefs`](https://github.com/05Narwhal/atlas-littlefs) | Read and write littlefs 2.0 and 2.1 images: metadata pairs with their commit logs, CTZ skip-lists, inline files and user attributes |
| [`atlas-luks`](https://github.com/05Narwhal/atlas-luks) | Read and write LUKS1 and LUKS2 encrypted volumes: keyslot unlock with PBKDF2 or Argon2, AES-XTS and AES-CBC sector decryption and encryption |
| [`atlas-lvm`](https://github.com/05Narwhal/atlas-lvm) | Read LVM2 physical volumes and volume groups: labels, metadata areas, the text metadata, linear, striped and mirrored logical volumes; write through linear and striped ones |
| [`atlas-ntfs`](https://github.com/05Narwhal/atlas-ntfs) | Read and write NTFS volumes: MFT records, attribute lists, $I30 indexes, LZNT1 compression, alternate data streams and reparse points |
| [`atlas-optical`](https://github.com/05Narwhal/atlas-optical) | Talk to CD, DVD and Blu-ray drives with MMC commands over SCSI pass-through (Windows, Linux): drive and media discovery, reading, sequential and random writing, closing; with an emulated drive for tests |
| [`atlas-partition`](https://github.com/05Narwhal/atlas-partition) | Read GPT, MBR and Apple Partition Map partition tables, with damage reported instead of hidden |
| [`atlas-picker`](https://github.com/05Narwhal/atlas-picker) | Show Disk Atlas as your app's open, save and folder dialog on Windows, macOS and Linux, with the system dialog as the fallback |
| [`atlas-qcow2`](https://github.com/05Narwhal/atlas-qcow2) | Read and write QEMU qcow2 disk images (versions 2 and 3): backing files, compressed and zero clusters, internal snapshots, allocate-on-write with crash-safe ordering |
| [`atlas-raid`](https://github.com/05Narwhal/atlas-raid) | Read and write Linux MD RAID (mdadm) arrays: superblocks 0.90 and 1.x, RAID 0, 1, 4, 5, 6 and 10 read, degraded too, RAID 0, 1 and 10 written through |
| [`atlas-simg`](https://github.com/05Narwhal/atlas-simg) | Read Android sparse images (simg) as a plain BlockSource: raw, fill and don't-care chunks |
| [`atlas-spaces`](https://github.com/05Narwhal/atlas-spaces) | Windows Storage Spaces: read the pool database and the simple, mirrored, single and dual parity, tiered and thin spaces on its member disks |
| [`atlas-sparsebundle`](https://github.com/05Narwhal/atlas-sparsebundle) | Read and write Apple sparse bundle and sparse image disk images |
| [`atlas-squashfs`](https://github.com/05Narwhal/atlas-squashfs) | Read SquashFS 4 images (gzip, lzma, lzo, xz, lz4, zstd; fragments, xattrs, export table) and rebuild one with changes |
| [`atlas-udf`](https://github.com/05Narwhal/atlas-udf) | Read and write UDF (ECMA-167, OSTA UDF 1.02 to 2.60) discs and images: in-place writing, write-once appending, formatting blank discs |
| [`atlas-vdi`](https://github.com/05Narwhal/atlas-vdi) | Read VirtualBox VDI virtual disks: dynamic and fixed images |
| [`atlas-veracrypt`](https://github.com/05Narwhal/atlas-veracrypt) | Read and write VeraCrypt and TrueCrypt volumes: header unlock (password, PIM, keyfiles), every PRF, cipher and cascade in XTS mode, hidden volumes, and a decrypting block device for the file system inside |
| [`atlas-vhd`](https://github.com/05Narwhal/atlas-vhd) | Read Microsoft VHD and VHDX virtual disks (fixed, dynamic and differencing) and write fixed VHDs |
| [`atlas-vmdk`](https://github.com/05Narwhal/atlas-vmdk) | Read VMware VMDK virtual disks: monolithic sparse, stream-optimized and descriptor-based images |
| [`atlas-wim`](https://github.com/05Narwhal/atlas-wim) | Read Windows Imaging (WIM) files: images, file trees and the XPRESS and LZX decompressors, in safe Rust |
| [`atlas-xfs`](https://github.com/05Narwhal/atlas-xfs) | Read XFS volumes, versions 4 and 5, and write version 5 through its own log: no driver, no mount |
| [`atlas-zfs`](https://github.com/05Narwhal/atlas-zfs) | Find ZFS pools: the vdev labels, the uberblock ring and the vdev tree, with each pool's layout and the devices that are missing. Datasets are not read |

Made by Julian A. Loy · [julianloy.com](https://julianloy.com) · [Documentation](https://disk-atlas.julianloy.com/docs)
## Capabilities

<!-- capabilities:udf -->
**UDF** (filesystem)

| Feature | Read | Write |
|---|---|---|
| Browse | real images (`release:UDF (in place)`, `test:discs_other_tools_wrote`): volumes Windows formatted (1.02 to 2.50) and mkudffs made, discs mastered by Windows' IMAPI2 (1.02 to 2.50, plain and ISO bridge) and by genisoimage -udf; no disc macOS wrote has been tried | - |
| Read data | real images (`release:UDF (in place)`, `test:discs_other_tools_wrote`) | - |
| Sparse files | real images (`test:links_and_holes_the_kernel_wrote`) | - |
| Symbolic links | real images (`test:links_and_holes_the_kernel_wrote`) | - |
| Write-once media (VAT) | generated images (`release:UDF VAT and sparable`): UDF 1.50 to 2.60 | - |
| Sparable media | generated images (`release:UDF VAT and sparable`): CD-RW and DVD-RW | - |
| Journal | n/a | n/a |
| Compression | n/a | n/a |
| Create | - | real images (`release:UDF (in place)`): kernel mount, udfinfo and Windows chkdsk; rewritable media and images, written in place on UDF 1.02 and 2.01 (mkudffs) and 1.02 to 2.50 (Windows format, 2.50 with its metadata partition), and CD-RW and DVD-RW sparable volumes; 2.60 is accepted but no rewritable 2.60 volume has been made to try it; the mount for writing refuses, writing nothing: a write-protected volume (mastered discs), a write-once or read-only partition, ICB strategy 4096, a revision above 2.60, and a volume another system left open, damaged (two files on one block included) or not consistent |
| Rename and move | - | real images (`release:UDF (in place)`, `test:a_cut_file_rename_loses_one_name_and_never_the_file`): a power cut during a rename or move can leave both names until the next write, whose replay keeps one |
| Remove | - | real images (`release:UDF (in place)`) |
| Overwrite | - | real images (`release:UDF (in place)`) |
| Append to write-once media | - | generated images (`release:UDF VAT and sparable`): VAT forms 1.50 and 2.00+; new volumes are UDF 2.01 on CD-R and DVD-R and 2.50 on BD-R; on an emulated drive; no real burner has been tried |
| Check | - | real images (`release:UDF (in place)`) |
| Crash safety | - | real images (`release:UDF (in place)`, `release:UDF VAT and sparable`): a volume Disk Atlas left open is replayed by the next write; until then a read shows what the cut left |
| Verify after write | - | implemented (`test:a_copy_that_reads_back_wrong_stops_and_names_the_file`): every file copied in is read back after the commit and compared with the source (done by Disk Atlas, not by this crate); a difference stops the job and names the file; on by default except NTFS on Windows |
| Repair inside a write | - | not supported: nothing is repaired: a damaged or inconsistent volume is refused for writing until the disk check of the system that wrote it has run; only a volume Disk Atlas itself left open is replayed |

Limits and unsupported features:

- In-place writing is for rewritable media and images; mastered (write-protected) discs, write-once volumes, strategy 4096, a revision above 2.60 and a volume that is damaged or that another system left open are read-only for it.
- A power cut during a rename or move can leave a file or folder under both names, with no data lost, until the next write on the volume, whose replay keeps one: the name the file had or the one it was getting. Removing one of a file's two names as that write removes exactly that one.
- The volume UUID is the first 16 characters of the volume set identifier when they are hexadecimal digits (a 64-bit number), as UDF asks; a volume whose identifier starts otherwise has none.
- The search-index marker (`identity`) comes from the integrity descriptor's recording time, next unique ID and counts (and a write-once disc's VAT length): a system that changes a disc without recording it there is not noticed. A volume without a readable integrity descriptor has no identity.
- The health verdict reads the logical volume descriptor's write-protect flags, each partition's access type and the integrity descriptor (left open by another system: refused as unfinished; by Disk Atlas: allowed after its replay). A write-once volume has no verdict. Damage in the tree is found by `write_check`, which the first write repeats.
<!-- /capabilities:udf -->
