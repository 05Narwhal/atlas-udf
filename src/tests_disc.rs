// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Write-once (VAT) and sparable volumes, read (unit X7). The references are
//! `mkudffs --media-type=cdr|dvdr|bdr|cdrw|dvdrw` images (udftools 2.3);
//! `vat-*` are cut to end at their VAT, `cdr` and `dvdr` are the whole 64 MiB.

use super::*;
use atlas_fs_core::fs::DirBatch;

fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/fixtures/{name}.img.zst", env!("CARGO_MANIFEST_DIR"));
    zstd::decode_all(std::fs::read(path).unwrap().as_slice()).unwrap()
}

fn names(fs: &Udf, dir: NodeId) -> Vec<(String, NodeId, NodeKind)> {
    let mut stream = fs.read_dir(dir).unwrap();
    let mut batch = DirBatch::default();
    let mut out = Vec::new();
    loop {
        batch.clear();
        let progress = stream.next_batch(&mut batch, 64).unwrap();
        out.extend(batch.iter().map(|e| (e.name.to_owned(), e.node, e.kind)));
        if progress == DirProgress::Done {
            return out;
        }
    }
}

fn vat_of(fs: &Udf) -> Vat {
    fs.inner
        .maps
        .iter()
        .find_map(|m| match m {
            PartMap::Virtual { vat, .. } => Some(vat.clone()),
            _ => None,
        })
        .expect("a virtual partition")
}

/// Reseals the tag at `at`, keeping its identifier and CRC length.
fn reseal(image: &mut [u8], at: usize, location: u32) {
    let crc_len = usize::from(u16::from_le_bytes([image[at + 10], image[at + 11]]));
    let crc = crc16(&image[at + 16..at + 16 + crc_len]);
    image[at + 8..at + 10].copy_from_slice(&crc.to_le_bytes());
    image[at + 12..at + 16].copy_from_slice(&location.to_le_bytes());
    let sum = image[at..at + 16]
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 4)
        .fold(0u8, |a, (_, b)| a.wrapping_add(*b));
    image[at + 4] = sum;
}

const PART: usize = 257;
const BS: usize = 2048;

#[test]
fn write_once_discs_open_at_their_vat() {
    // (fixture, VAT block in the physical partition, 1.50 form)
    for (name, icb, old) in [
        ("vat-cdr-1.50", 42, true),
        ("vat-cdr-2.00", 42, false),
        ("vat-cdr", 42, false),
        ("vat-dvdr", 15, false),
        ("vat-bdr", 31, false),
        ("vat-bdr-2.60", 31, false),
        // The whole 64 MiB: the VAT is found below the unrecorded tail.
        ("cdr", 42, false),
        ("dvdr", 15, false),
    ] {
        let fs = mount(Arc::new(MemSource::new(fixture(name))))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let vat = vat_of(&fs);
        assert_eq!((vat.icb, vat.old), (icb, old), "{name}");
        assert_eq!(vat.table, vec![0, 1], "{name}");
        assert!(names(&fs, fs.root()).is_empty(), "{name}");
        assert_eq!(fs.metadata(fs.root()).unwrap().kind, NodeKind::Directory);
    }
}

#[test]
fn the_last_recorded_sector_is_where_the_search_starts() {
    let mut image = fixture("vat-cdr");
    image.resize(image.len() + 100 * BS, 0);
    let source: Arc<dyn BlockSource> = Arc::new(MemSource::new(image));
    assert_eq!(
        vat_of(&mount_recorded(source.clone(), 299).unwrap()).icb,
        42
    );
    assert_eq!(vat_of(&mount(source).unwrap()).icb, 42);
}

/// A newer VAT after the first wins; a torn one after it is passed over, so a
/// cut write opens at the last whole VAT.
#[test]
fn a_cut_after_a_vat_opens_at_the_last_whole_one() {
    let mut image = fixture("vat-cdr");
    let vat = 299 * BS;
    let copy = image[vat..vat + BS].to_vec();
    // A second VAT at sector 300 (block 43), then a torn one at 301.
    image.extend_from_slice(&copy);
    reseal(&mut image, 300 * BS, 43);
    image.extend_from_slice(&copy);
    reseal(&mut image, 301 * BS, 44);
    image[301 * BS + 300] ^= 0xFF;
    // And data that is no descriptor at all.
    image.extend(std::iter::repeat_n(0xA5u8, 3 * BS));
    let fs = mount(Arc::new(MemSource::new(image))).unwrap();
    assert_eq!(vat_of(&fs).icb, 43);
    assert!(names(&fs, fs.root()).is_empty());
}

#[test]
fn hostile_vats_fail_cleanly() {
    let base = fixture("vat-cdr");
    let vat = 299 * BS;
    // The EFE's embedded data starts at 216; the header length is its first
    // two bytes, the entries follow the 152-byte header.
    let data = vat + 216;
    let cases: [(&str, usize, &[u8]); 4] = [
        (
            "header length beyond the data",
            data,
            &0xFFFFu16.to_le_bytes(),
        ),
        ("header length too short", data, &8u16.to_le_bytes()),
        (
            "entry beyond the partition",
            data + 152 + 4,
            &0x7FFF_FFF0u32.to_le_bytes(),
        ),
        (
            "file set descriptor unmapped",
            data + 152,
            &u32::MAX.to_le_bytes(),
        ),
    ];
    for (what, at, bytes) in cases {
        let mut image = base.clone();
        image[at..at + bytes.len()].copy_from_slice(bytes);
        reseal(&mut image, vat, 42);
        let fs = mount(Arc::new(MemSource::new(image)));
        assert!(fs.is_err(), "{what}: mounted");
    }
    // A VAT whose tag lies about its place is not a VAT.
    let mut image = base.clone();
    reseal(&mut image, vat, 41);
    assert!(mount(Arc::new(MemSource::new(image))).is_err());
    // Nothing recorded after the partition's start.
    let cut = base[..(PART + 1) * BS].to_vec();
    assert!(mount(Arc::new(MemSource::new(cut))).is_err());
}

#[test]
fn sparable_discs_read() {
    // The cdrw image holds what the kernel wrote through a read-write mount.
    let fs = mount(Arc::new(MemSource::new(fixture("cdrw")))).unwrap();
    let root = names(&fs, fs.root());
    let mut top: Vec<&str> = root.iter().map(|(n, ..)| n.as_str()).collect();
    top.sort_unstable();
    assert_eq!(top, ["a.bin", "dir", "ünï-Ω.txt"]);
    let dir = root.iter().find(|(n, ..)| n == "dir").unwrap().1;
    let hello = fs.lookup(dir, "hello.txt").unwrap().unwrap();
    assert!(!fs.open(hello, Stream::Data).unwrap().is_empty());
    // A sparable volume has a capacity (UDF has no allocation map yet).
    assert!(fs.info().total_bytes.is_some_and(|b| b > 0));
    // dvdrw: every file in the root opens and reads to its end.
    let fs = mount(Arc::new(MemSource::new(fixture("dvdrw")))).unwrap();
    for (name, node, kind) in names(&fs, fs.root()) {
        if kind == NodeKind::File {
            let src = fs.open(node, Stream::Data).unwrap();
            let mut b = vec![0u8; usize::try_from(src.len()).unwrap()];
            src.read_at(0, &mut b)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }
}

/// The sparing table's entry `index` of every copy at `tables` set to
/// `original` -> `mapped` (sectors), each copy resealed.
fn remap(image: &mut [u8], tables: &[usize], index: usize, original: u32, mapped: u32) {
    for &t in tables {
        let at = t * BS + 56 + index * 8;
        image[at..at + 4].copy_from_slice(&original.to_le_bytes());
        image[at + 4..at + 8].copy_from_slice(&mapped.to_le_bytes());
        reseal(image, t * BS, u32::try_from(t).unwrap());
    }
}

/// Measured: packets of 32 sectors, tables at 160 and 32736, the first
/// spare packet at 288; the kernel reads a remapped packet only when its
/// original location is the packet's block in the partition (start 1312),
/// the mapped one a sector of the medium (`x7\\kernel-variants2.log`). A
/// remapped packet is read from its spare; the original is not read.
#[test]
fn a_remapped_packet_is_read_from_its_spare() {
    let image = fixture("cdrw");
    let fs = mount(Arc::new(MemSource::new(image.clone()))).unwrap();
    let a = fs.lookup(fs.root(), "a.bin").unwrap().unwrap();
    let want = {
        let src = fs.open(a, Stream::Data).unwrap();
        let mut b = vec![0u8; usize::try_from(src.len()).unwrap()];
        src.read_at(0, &mut b).unwrap();
        b
    };
    let first = fs.extents(a, Stream::Data).unwrap()[0].offset;
    let sector = usize::try_from(first).unwrap() / BS;
    let packet = sector - sector % 32;
    let mut moved = image.clone();
    moved.copy_within(packet * BS..(packet + 32) * BS, 288 * BS);
    moved[packet * BS..(packet + 32) * BS].fill(0);
    let read = |img: Vec<u8>| -> Option<Vec<u8>> {
        let fs = mount(Arc::new(MemSource::new(img))).ok()?;
        let a = fs.lookup(fs.root(), "a.bin").ok()??;
        let src = fs.open(a, Stream::Data).ok()?;
        let mut b = vec![0u8; usize::try_from(src.len()).ok()?];
        src.read_at(0, &mut b).ok()?;
        Some(b)
    };
    // Control: without the table entry the zeroed packet is what is read.
    assert_ne!(read(moved.clone()).as_ref(), Some(&want));
    // An absolute sector as the original is no remap (the kernel agrees).
    let mut absolute = moved.clone();
    remap(
        &mut absolute,
        &[160, 32736],
        0,
        u32::try_from(packet).unwrap(),
        288,
    );
    assert_ne!(read(absolute).as_ref(), Some(&want));
    let mut fixed = moved;
    remap(
        &mut fixed,
        &[160, 32736],
        0,
        u32::try_from(packet - 1312).unwrap(),
        288,
    );
    assert_eq!(read(fixed).as_ref(), Some(&want));
}

/// A write that touches a remapped packet goes to the packet's spare: the
/// writer's offsets are the sectors the data really lies in (the reader
/// follows the table), the whole spare packet is written, and the original
/// stays as it was. The control (no table entry) writes the original.
#[test]
fn a_write_into_a_remapped_packet_lands_in_its_spare() {
    use atlas_fs_core::fs::FileSystemWrite;
    use atlas_fs_core::io::block::MemTarget;
    let image = fixture("cdrw");
    let (entry_sector, want) = {
        let fs = mount(Arc::new(MemSource::new(image.clone()))).unwrap();
        let a = fs.lookup(fs.root(), "a.bin").unwrap().unwrap();
        let src = fs.open(a, Stream::Data).unwrap();
        let mut b = vec![0u8; usize::try_from(src.len()).unwrap()];
        src.read_at(0, &mut b).unwrap();
        (
            1312 + usize::try_from(Loc::from_node(a).unwrap().block).unwrap(),
            b,
        )
    };
    let packet = entry_sector - entry_sector % 32;
    assert_eq!(packet % 32, 0);
    let rename = |bytes: Vec<u8>| -> Vec<u8> {
        let target = Arc::new(MemTarget::new(bytes));
        let volume = write::mount_writable(target.clone()).unwrap();
        let a = volume.lookup(volume.root(), "a.bin").unwrap().unwrap();
        volume.rename(a, volume.root(), "b.bin").unwrap();
        assert!(volume.check().unwrap().is_clean());
        volume.close().unwrap();
        target.snapshot()
    };
    let span = packet * BS..(packet + 32) * BS;
    let spare = 288 * BS..(288 + 32) * BS;
    // Control: unmoved, the rename writes the packet that holds the entry.
    let plain = rename(image.clone());
    assert_ne!(
        &plain[span.clone()],
        &image[span.clone()],
        "the entry's packet"
    );
    // Moved: the packet lives at 288, the original is zeros.
    let mut moved = image.clone();
    moved.copy_within(span.clone(), spare.start);
    moved[span.clone()].fill(0);
    remap(
        &mut moved,
        &[160, 32736],
        0,
        u32::try_from(packet - 1312).unwrap(),
        288,
    );
    let after = rename(moved.clone());
    assert_ne!(
        &after[spare.clone()],
        &moved[spare.clone()],
        "the spare was written"
    );
    assert!(
        after[span.clone()].iter().all(|&b| b == 0),
        "the original is untouched"
    );
    // The same sectors the control changed (their time stamps differ when the
    // two runs fall in different seconds), in the spare.
    let changed = |now: &[u8], was: &[u8]| -> Vec<usize> {
        (0..32)
            .filter(|i| now[i * BS..(i + 1) * BS] != was[i * BS..(i + 1) * BS])
            .collect()
    };
    let expected = changed(&plain[span.clone()], &image[span.clone()]);
    assert!(!expected.is_empty());
    assert_eq!(
        changed(&after[spare.clone()], &moved[spare.clone()]),
        expected
    );
    // And it reads back through the table.
    let fs = mount(Arc::new(MemSource::new(after))).unwrap();
    assert!(fs.lookup(fs.root(), "a.bin").unwrap().is_none());
    let b = fs.lookup(fs.root(), "b.bin").unwrap().unwrap();
    let src = fs.open(b, Stream::Data).unwrap();
    let mut got = vec![0u8; usize::try_from(src.len()).unwrap()];
    src.read_at(0, &mut got).unwrap();
    assert_eq!(got, want);
}

/// The root moved: virtual block 1 is physical block 42 (sector 299), the
/// original sector zeroed, a new VAT at sector 300. `tag` is the root's
/// (and its embedded records') tag location.
fn moved_root(tag: u32) -> Vec<u8> {
    let base = fixture("vat-cdr");
    let mut img = base[..299 * BS].to_vec();
    img.extend_from_slice(&base[258 * BS..259 * BS]);
    img.extend_from_slice(&base[299 * BS..300 * BS]);
    img[258 * BS..259 * BS].fill(0);
    let root = 299 * BS;
    let le32 = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    let (lea, lad) = (le32(&img, root + 208), le32(&img, root + 212));
    let mut p = root + 216 + lea;
    while p + 38 <= root + 216 + lea + lad {
        let next = p + ((38 + usize::from(img[p + 36]) + usize::from(img[p + 19]) + 3) & !3);
        reseal(&mut img, p, tag);
        p = next;
    }
    reseal(&mut img, root, tag);
    img[300 * BS + 216 + 152 + 4..300 * BS + 216 + 152 + 8].copy_from_slice(&42u32.to_le_bytes());
    reseal(&mut img, 300 * BS, 43);
    img
}

/// Measured with the kernel (`x7\\kernel-variants.log`, read-only mount of
/// both): a descriptor in a virtual partition carries its **virtual** block
/// as its tag location; the physical block is refused.
#[test]
fn a_virtual_block_is_read_where_the_vat_points() {
    let fs = mount(Arc::new(MemSource::new(moved_root(1)))).unwrap();
    assert_eq!(vat_of(&fs).table, vec![0, 42]);
    assert!(names(&fs, fs.root()).is_empty());
    assert_eq!(fs.metadata(fs.root()).unwrap().kind, NodeKind::Directory);
    assert!(mount(Arc::new(MemSource::new(moved_root(42)))).is_err());
}

#[test]
fn hostile_sparing_tables_fail_cleanly() {
    let base = fixture("cdrw");
    // The first copy torn: the second is used.
    let mut image = base.clone();
    image[160 * BS + 60] ^= 0xFF;
    assert!(mount(Arc::new(MemSource::new(image.clone()))).is_ok());
    // Both torn: refused.
    image[32736 * BS + 60] ^= 0xFF;
    let err = mount(Arc::new(MemSource::new(image))).err().unwrap();
    assert!(err.to_string().contains("sparing table"), "{err}");
    // A mapped sector beyond the volume, and an entry count beyond the
    // table: both copies refused.
    for (at, bytes) in [
        (56 + 4, &0x7FFF_FF00u32.to_le_bytes()[..]),
        (48, &0xFFFFu16.to_le_bytes()[..]),
    ] {
        let mut image = base.clone();
        for t in [160usize, 32736] {
            image[t * BS + at..t * BS + at + bytes.len()].copy_from_slice(bytes);
            if at == 60 {
                image[t * BS + 56..t * BS + 60].copy_from_slice(&5000u32.to_le_bytes());
            }
            reseal(&mut image, t * BS, u32::try_from(t).unwrap());
        }
        assert!(mount(Arc::new(MemSource::new(image))).is_err(), "{at}");
    }
}

/// The writer of rewritable volumes leaves both kinds alone.
#[test]
fn the_in_place_writer_refuses_them() {
    use atlas_fs_core::io::block::MemTarget;
    for (name, want) in [
        ("vat-cdr", "virtual partition"),
        ("vat-cdr-1.50", "virtual partition"),
        ("cdr", "virtual partition"),
    ] {
        let image = fixture(name);
        assert!(
            mount(Arc::new(MemSource::new(image.clone()))).is_ok(),
            "{name}"
        );
        let err = mount_writable(Arc::new(MemTarget::new(image)))
            .err()
            .unwrap();
        assert!(err.to_string().contains(want), "{name}: {err}");
    }
}

/// A source whose reads fail where they touch `bad` (a drive's unrecorded
/// sectors).
struct Holey {
    inner: MemSource,
    bad: std::ops::Range<u64>,
}

impl BlockSource for Holey {
    fn len(&self) -> u64 {
        self.inner.len()
    }
    fn sector_size(&self) -> u32 {
        2048
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let end = offset + buf.len() as u64;
        if offset < self.bad.end && end > self.bad.start {
            return Err(Error::unsupported("unreadable sector"));
        }
        self.inner.read_at(offset, buf)
    }
}

#[test]
fn unreadable_sectors_after_the_vat_are_passed_over() {
    let mut image = fixture("vat-cdr");
    let recorded = image.len() as u64;
    image.resize(image.len() + 40 * BS, 0);
    let source = Holey {
        inner: MemSource::new(image),
        bad: recorded + 5 * 2048..recorded + 7 * 2048,
    };
    let fs = mount(Arc::new(source)).unwrap();
    assert_eq!(vat_of(&fs).icb, 42);
}

#[test]
fn a_1_50_vat_without_its_identifier_is_not_a_vat() {
    // The identifier is what marks a file entry of type 0 as a VAT: with it
    // damaged (and the tag put right so only the identifier is wrong) the
    // disc has no whole VAT. Control: the same image undamaged opens.
    let image = fixture("vat-cdr-1.50");
    assert!(mount(Arc::new(MemSource::new(image.clone()))).is_ok());
    let vat = (PART + 42) * BS;
    let at = image[vat..vat + BS]
        .windows(22)
        .position(|w| w == b"*UDF Virtual Alloc Tbl")
        .expect("the identifier");
    let mut damaged = image;
    damaged[vat + at + 3] ^= 0x20;
    reseal(&mut damaged, vat, 42);
    let e = mount(Arc::new(MemSource::new(damaged))).err().unwrap();
    // Damage, not a disc waiting for its first VAT.
    assert!(!crate::is_unfinished_disc(&e), "{e}");
}

/// Blocks written and no UDF structure at all (a first burn cut before its anchor, or a disc in
/// another format): the answer is the typed no-anchor one, and neither damage nor an unfinished
/// disc (F8's burn tells the person apart with these two predicates).
#[test]
fn a_disc_with_data_and_no_anchor_is_told_by_its_own_predicate() {
    let e = mount(Arc::new(MemSource::new(vec![0x5a; 300 * 2048])))
        .err()
        .unwrap();
    assert!(crate::is_no_anchor(&e), "{e}");
    assert!(!crate::is_unfinished_disc(&e), "{e}");
    // An error of another kind is neither.
    assert!(!crate::is_no_anchor(&Error::unsupported("x")));
}
