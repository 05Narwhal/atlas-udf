// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A UDF (ECMA-167, OSTA UDF 1.02 to 2.60) reader and writer for DVDs,
//! Blu-ray discs and disc images.
//!
//! [`mount`] reads a volume. [`mount_writable`] changes one on rewritable
//! media, [`mount_append`] appends to a write-once disc and [`new_volume`]
//! formats a blank one. The guide below covers each topic.
//!
//! The path from the start: the anchor volume descriptor pointer (sector 256,
//! or near the end of the volume) names the volume descriptor sequence; its
//! partition descriptors and logical volume descriptor give the partition
//! maps (physical, and the metadata partition of UDF 2.50 and later); the file
//! set descriptor names the root folder's file entry. Folders are runs of
//! file identifier descriptors; a file's content is short or long allocation
//! descriptors, or bytes embedded in its file entry.
//!
//! Write-once discs (a virtual partition) are read through their virtual
//! allocation table (the UDF 1.50 form and the 2.00+ file), found by
//! searching back from the last recorded sector for the last whole one, so a
//! disc cut while being written opens at its last whole VAT
//! ([`mount_recorded`] takes the drive's last recorded sector). Sparable
//! partitions (CD-RW, DVD-RW) are read through their sparing table. Every
//! descriptor's tag (checksum, CRC and location) is verified before use.
//!
//! Node ids hold the partition reference number in the top 16 bits and the
//! logical block of the file entry in the low 48.
//!
//! ```no_run
//! use std::path::Path;
//! use std::sync::Arc;
//!
//! use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem};
//! use atlas_fs_core::io::file::FileSource;
//!
//! # fn main() -> Result<(), atlas_fs_core::error::Error> {
//! let source = Arc::new(FileSource::open(Path::new("volume.img"))?);
//! let volume = atlas_udf::mount(source)?;
//! println!("{}", volume.info().name);
//!
//! let mut stream = volume.read_dir(volume.root())?;
//! let mut batch = DirBatch::new();
//! while stream.next_batch(&mut batch, 256)? == DirProgress::More {}
//! for entry in batch.iter() {
//!     println!("{}", entry.name);
//! }
//! # Ok(())
//! # }
//! ```
#![doc = include_str!("../docs/guide.md")]
#![forbid(unsafe_code)]
// On-disk bytes are hostile. These lints make the usual ways of trusting
// them (unchecked indexing, arithmetic and casts, panicking shortcuts) fail
// the clippy gate. Unit tests and the test fixtures are exempt.
#![warn(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::unwrap_used
)]
#![cfg_attr(
    any(test, feature = "test-util"),
    allow(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]

use std::sync::Arc;

use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};
use atlas_fs_core::fs::{
    DirBatch, DirEntry, DirProgress, DirStream, EntryFlags, Extent, FileSystem, Metadata, NodeId,
    NodeKind, Owner, Stream, Timestamp, VolumeHealth, VolumeIdentity, VolumeInfo, VolumeUuid,
};
use atlas_fs_core::io::block::{BlockSource, MemSource, check_range};
use atlas_iso9660::days_from_civil;

mod health;

// Seed inputs for the fuzz targets; `volumes()` is shared with Disk Atlas, which adds the probe heads.
#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub mod fuzz_seeds;
#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
#[allow(dead_code, missing_docs)]
pub mod test_image;

const STRUCTURE: &str = "UDF structure";

/// Sector sizes tried, most likely first.
const SECTOR_SIZES: [u64; 3] = [2048, 512, 4096];
/// Most descriptors read from a volume descriptor sequence.
const MAX_DESCRIPTORS: u64 = 64;
/// Largest folder read, in bytes.
pub const MAX_DIR_BYTES: u64 = 256 * 1024 * 1024;
/// Most allocation descriptors (and so extents) one file may have.
const MAX_EXTENTS: usize = 1_000_000;
/// Most continuation extents followed for one file.
const MAX_CONTINUATIONS: usize = 4096;
/// Largest symbolic link target read.
const MAX_LINK_BYTES: u64 = 65_536;
/// Most bytes read for one descriptor.
const DESC_READ: u64 = 4096;
/// Bytes of folder read ahead while listing.
const WINDOW: u64 = 32 * 1024;

const TAG_PVD: u16 = 1;
const TAG_AVDP: u16 = 2;
const TAG_PD: u16 = 5;
const TAG_LVID: u16 = 9;
const TAG_SBD: u16 = 264;
const TAG_LVD: u16 = 6;
const TAG_TD: u16 = 8;
const TAG_FSD: u16 = 256;
const TAG_FID: u16 = 257;
const TAG_AED: u16 = 258;
const TAG_FE: u16 = 261;
const TAG_EFE: u16 = 266;

fn le16(b: &[u8], at: usize) -> Option<u16> {
    let raw = b.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes(raw.try_into().ok()?))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    let raw = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(raw.try_into().ok()?))
}

fn le64(b: &[u8], at: usize) -> Option<u64> {
    let raw = b.get(at..at.checked_add(8)?)?;
    Some(u64::from_le_bytes(raw.try_into().ok()?))
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
const CRC_TABLE: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// CRC-16/CCITT (polynomial 0x1021, start 0, no reflection) as UDF uses.
fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &byte in data {
        let index = usize::from((crc >> 8) as u8 ^ byte);
        crc = (crc << 8) ^ CRC_TABLE.get(index).copied().unwrap_or(0);
    }
    crc
}

/// Checks the tag at the start of `buf`: checksum, CRC (when the tag
/// declares one and `buf` holds it) and, when given, the location. Returns
/// the tag identifier.
fn verify_tag(buf: &[u8], location: Option<u32>) -> Option<u16> {
    let tag = buf.get(..16)?;
    let sum = tag
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 4)
        .fold(0u8, |acc, (_, b)| acc.wrapping_add(*b));
    if Some(&sum) != tag.get(4) {
        return None;
    }
    let crc_len = usize::from(le16(buf, 10)?);
    if crc_len > 0 {
        let body = buf.get(16..16usize.checked_add(crc_len)?)?;
        if crc16(body) != le16(buf, 8)? {
            return None;
        }
    }
    if let Some(want) = location
        && le32(buf, 12)? != want
    {
        return None;
    }
    le16(buf, 0)
}

fn corrupt(location: Location, kind: CorruptKind) -> Error {
    Corruption::new(STRUCTURE, location, kind).into()
}

fn bad_tag(byte: u64, expected: u16) -> Error {
    corrupt(
        Location::Byte(byte),
        CorruptKind::BadSignature {
            expected: u64::from(expected),
            found: 0,
        },
    )
}

fn out_of_range(field: &'static str, value: u64, limit_name: &'static str, limit: u64) -> Error {
    corrupt(
        Location::Unspecified,
        CorruptKind::OutOfRange {
            field,
            value,
            limit_name,
            limit,
        },
    )
}

fn not_found(node: NodeId) -> Error {
    Error::NotFound { node: node.0 }
}

/// OSTA compressed Unicode: the first byte says how many bits a character has.
pub(crate) fn osta(bytes: &[u8]) -> String {
    let Some((&mode, rest)) = bytes.split_first() else {
        return String::new();
    };
    match mode {
        8 | 254 => rest.iter().map(|&b| char::from(b)).collect(),
        16 | 255 => {
            let units: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// A fixed-size string field whose last byte holds the used length.
fn dstring(field: &[u8]) -> String {
    let Some((&used, body)) = field.split_last() else {
        return String::new();
    };
    let n = usize::from(used).min(body.len());
    osta(body.get(..n).unwrap_or(&[]))
        .trim_end_matches('\0')
        .to_owned()
}

/// A 12-byte UDF timestamp as UTC.
fn timestamp(b: &[u8]) -> Option<Timestamp> {
    let word = le16(b, 0)?;
    let kind = word >> 12;
    let mut minutes = i64::from(word & 0x0FFF);
    if minutes & 0x800 != 0 {
        minutes = minutes.saturating_sub(0x1000);
    }
    // Type 1 carries a zone (-2047 means unspecified); type 0 is UTC.
    let offset = if kind == 1 && (-1440..=1440).contains(&minutes) {
        minutes
    } else {
        0
    };
    let year = i64::from(le16(b, 2)?.cast_signed());
    let month = i64::from(*b.get(4)?);
    let day = i64::from(*b.get(5)?);
    let hour = i64::from(*b.get(6)?);
    let minute = i64::from(*b.get(7)?);
    let second = i64::from(*b.get(8)?);
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let nanos = u32::from(*b.get(9)?)
        .saturating_mul(10_000_000)
        .saturating_add(u32::from(*b.get(10)?).saturating_mul(100_000))
        .saturating_add(u32::from(*b.get(11)?).saturating_mul(1000));
    let seconds = days_from_civil(year, month, day)
        .saturating_mul(86_400)
        .saturating_add(hour.saturating_mul(3600))
        .saturating_add(minute.saturating_mul(60))
        .saturating_add(second)
        .saturating_sub(offset.saturating_mul(60));
    Some(Timestamp::from_unix(seconds, nanos.min(999_999_999)))
}

/// A block of a partition, by partition reference number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Loc {
    part: u16,
    block: u32,
}

impl Loc {
    fn node(self) -> NodeId {
        NodeId((u64::from(self.part) << 48) | u64::from(self.block))
    }

    fn from_node(node: NodeId) -> Option<Self> {
        Some(Self {
            part: u16::try_from(node.0 >> 48).ok()?,
            block: u32::try_from(node.0 & 0xFFFF_FFFF_FFFF).ok()?,
        })
    }

    /// A long allocation descriptor's block and partition (bytes 4 to 10).
    fn long(b: &[u8], at: usize) -> Option<Self> {
        Some(Self {
            block: le32(b, at.checked_add(4)?)?,
            part: le16(b, at.checked_add(8)?)?,
        })
    }
}

/// One run of the metadata file, in the bytes of the volume.
#[derive(Debug, Clone, Copy)]
struct MetaRun {
    /// Offset of the run in the metadata file.
    start: u64,
    /// Offset of the run in the volume.
    disk: u64,
    len: u64,
}

/// What a partition reference number stands for.
enum PartMap {
    Physical {
        /// Volume offset of the partition's first byte.
        start: u64,
        len: u64,
    },
    Metadata {
        /// The physical partition that holds the metadata file, and the
        /// home of file content.
        under: u16,
        runs: Vec<MetaRun>,
    },
    /// A physical partition whose packets may be remapped.
    Sparable {
        start: u64,
        len: u64,
        /// Packet length in blocks.
        packet: u64,
        /// (original sector, mapped sector) of every remapped packet.
        remap: Vec<(u32, u32)>,
    },
    /// A virtual partition: block `n` is block `vat.table[n]` of `under`.
    Virtual {
        under: u16,
        vat: Vat,
    },
    Unsupported(&'static str),
}

/// A virtual allocation table, as read from the last recorded sectors.
#[derive(Debug, Clone)]
struct Vat {
    /// Virtual block to block of the physical partition (`u32::MAX`: none).
    table: Vec<u32>,
    /// The block of the VAT's file entry in the physical partition.
    icb: u32,
    /// UDF 1.50 form (entries, then an identifier and the previous VAT).
    #[allow(dead_code)]
    old: bool,
    /// The 2.00+ header as recorded (counts, revisions, previous VAT); in
    /// the 1.50 form the 32-byte identifier that follows the entries.
    #[allow(dead_code)]
    header: Vec<u8>,
}

/// The most blocks below the last recorded one searched for a whole VAT.
const MAX_VAT_SCAN: u64 = 1 << 19;

/// The reason of the `Error::Unsupported` a write-once disc opens with when its
/// volume structures are whole and no VAT was written yet: a first burn that
/// was cut before its VAT, not damage. [`is_unfinished_disc`] tells it.
pub const UNFINISHED_DISC: &str = "an unfinished UDF disc: the volume is laid out but its first virtual allocation table was not written";

/// Whether `error` is the unfinished-disc answer of a write-once mount.
pub fn is_unfinished_disc(error: &Error) -> bool {
    matches!(error, Error::Unsupported(why) if why == UNFINISHED_DISC)
}

/// The reason of the corruption a mount reports when no anchor volume descriptor pointer
/// was found: blocks written and no UDF volume (a first burn cut before its anchor, or another
/// format). [`is_no_anchor`] tells it.
pub const NO_ANCHOR: &str = "no UDF anchor volume descriptor pointer";

/// Whether `error` is the no-anchor answer of a mount.
pub fn is_no_anchor(error: &Error) -> bool {
    matches!(error, Error::Corrupt(c) if matches!(c.kind, CorruptKind::Other(why) if why == NO_ANCHOR))
}
/// The largest VAT read (4 bytes per virtual block).
const MAX_VAT_BYTES: u64 = 64 * 1024 * 1024;
/// The 2.00+ VAT header without implementation use.
const VAT_HEADER: usize = 152;

/// A piece of a file's content: `len` bytes at file offset `start`.
#[derive(Debug, Clone, Copy)]
struct Seg {
    start: u64,
    len: u64,
    /// Volume offset, or `None` for a hole that reads as zeros.
    disk: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdForm {
    Short,
    Long,
    Embedded,
}

/// A file entry, read.
struct Entry {
    loc: Loc,
    kind: NodeKind,
    size: u64,
    perm: u32,
    uid: u32,
    gid: u32,
    modified: Option<Timestamp>,
    accessed: Option<Timestamp>,
    created: Option<Timestamp>,
    form: AdForm,
    /// The allocation descriptors, or the embedded data.
    area: Vec<u8>,
    /// The ICB tag's file type byte (the writer's operations read it).
    #[allow(dead_code)]
    file_type: u8,
    /// The ICB strategy type (4 and 4096 exist).
    strategy: u16,
    /// The link count, the unique ID and the length of the extended attributes
    /// (the writer's check counts and keeps them).
    links: u16,
    unique: u64,
    ea_len: u32,
    /// Whether the entry points at an extended attribute or a stream
    /// directory ICB of its own (space the writer does not account for).
    side_icb: bool,
    /// Whether this was an extended file entry.
    extended: bool,
}

struct Inner {
    source: Arc<dyn BlockSource>,
    /// Logical block size.
    bs: u64,
    maps: Vec<PartMap>,
}

impl Inner {
    /// The pieces of the volume that hold `len` bytes from `block` of
    /// partition `part`.
    fn resolve(&self, part: u16, block: u32, len: u64) -> Result<Vec<(u64, u64)>> {
        let map = self.maps.get(usize::from(part)).ok_or_else(|| {
            out_of_range(
                "partition reference",
                u64::from(part),
                "partition maps",
                self.maps.len() as u64,
            )
        })?;
        let offset = u64::from(block)
            .checked_mul(self.bs)
            .ok_or_else(|| corrupt(Location::Block(u64::from(block)), overflow("block offset")))?;
        let end = offset
            .checked_add(len)
            .ok_or_else(|| corrupt(Location::Block(u64::from(block)), overflow("extent end")))?;
        let size = self.source.len();
        match map {
            PartMap::Virtual { under, vat } => {
                if !matches!(
                    self.maps.get(usize::from(*under)),
                    Some(PartMap::Physical { .. })
                ) {
                    return Err(Error::Unsupported(
                        "UDF virtual partition over a partition that is not physical".into(),
                    ));
                }
                let mut pieces: Vec<(u64, u64)> = Vec::new();
                let mut virt = block;
                let mut left = len;
                while left > 0 {
                    let phys = usize::try_from(virt)
                        .ok()
                        .and_then(|i| vat.table.get(i).copied())
                        .filter(|&p| p != u32::MAX)
                        .ok_or_else(|| {
                            out_of_range(
                                "virtual block",
                                u64::from(virt),
                                "VAT entries",
                                vat.table.len() as u64,
                            )
                        })?;
                    let take = left.min(self.bs);
                    for (disk, piece) in self.resolve(*under, phys, take)? {
                        match pieces.last_mut() {
                            Some(last) if last.0.saturating_add(last.1) == disk => {
                                last.1 = last.1.saturating_add(piece);
                            }
                            _ => pieces.push((disk, piece)),
                        }
                    }
                    left = left.saturating_sub(take);
                    if left > 0 {
                        virt = virt
                            .checked_add(1)
                            .ok_or_else(|| overflow_err("virtual block"))?;
                    }
                }
                Ok(pieces)
            }
            PartMap::Sparable {
                start,
                len: plen,
                packet,
                remap,
            } => {
                if end > *plen {
                    return Err(out_of_range("extent end", end, "partition length", *plen));
                }
                let disk = start.checked_add(offset).ok_or_else(|| {
                    corrupt(Location::Block(u64::from(block)), overflow("extent start"))
                })?;
                if len == 0 {
                    return Ok(Vec::new());
                }
                if disk >= size {
                    return Err(out_of_range("extent start", disk, "volume size", size));
                }
                let mut left = len.min(size.saturating_sub(disk));
                if remap.is_empty() {
                    return Ok(vec![(disk, left)]);
                }
                // An original location is the packet's first block in the
                // partition, packets counted from the partition's start; a
                // mapped location is a sector of the medium (both measured:
                // the kernel reads a remapped packet only so, X7).
                let unit = packet.saturating_mul(self.bs).max(self.bs);
                let mut pos = offset;
                let mut pieces = Vec::new();
                while left > 0 {
                    let packet_at = pos.saturating_sub(pos.checked_rem(unit).unwrap_or(0));
                    let take = left.min(packet_at.saturating_add(unit).saturating_sub(pos));
                    let original = packet_at.checked_div(self.bs).unwrap_or(0);
                    let at = remap
                        .iter()
                        .find(|(o, _)| u64::from(*o) == original)
                        .map_or(start.saturating_add(pos), |(_, mapped)| {
                            u64::from(*mapped)
                                .saturating_mul(self.bs)
                                .saturating_add(pos.saturating_sub(packet_at))
                        });
                    pieces.push((at, take));
                    pos = pos.saturating_add(take);
                    left = left.saturating_sub(take);
                }
                Ok(pieces)
            }
            PartMap::Physical { start, len: plen } => {
                if end > *plen {
                    return Err(out_of_range("extent end", end, "partition length", *plen));
                }
                let disk = start.checked_add(offset).ok_or_else(|| {
                    corrupt(Location::Block(u64::from(block)), overflow("extent start"))
                })?;
                if len == 0 {
                    return Ok(Vec::new());
                }
                if disk >= size {
                    return Err(out_of_range("extent start", disk, "volume size", size));
                }
                Ok(vec![(disk, len.min(size.saturating_sub(disk)))])
            }
            PartMap::Metadata { runs, .. } => {
                let mut pieces = Vec::new();
                let mut pos = offset;
                let mut left = len;
                for run in runs {
                    if left == 0 {
                        break;
                    }
                    let run_end = run.start.saturating_add(run.len);
                    if pos >= run_end {
                        continue;
                    }
                    if pos < run.start {
                        break;
                    }
                    let take = left.min(run_end.saturating_sub(pos));
                    let disk = run.disk.saturating_add(pos.saturating_sub(run.start));
                    pieces.push((disk, take));
                    pos = pos.saturating_add(take);
                    left = left.saturating_sub(take);
                }
                if left > 0 {
                    return Err(out_of_range(
                        "metadata partition extent",
                        end,
                        "metadata file",
                        runs.last().map_or(0, |r| r.start.saturating_add(r.len)),
                    ));
                }
                Ok(pieces)
            }
            PartMap::Unsupported(what) => Err(Error::Unsupported((*what).into())),
        }
    }

    /// `len` bytes from `loc`.
    fn read_at_loc(&self, loc: Loc, len: u64) -> Result<Vec<u8>> {
        let mut out = vec![0u8; usize::try_from(len).map_err(|_| overflow_err("read length"))?];
        let mut at = 0usize;
        for (disk, piece) in self.resolve(loc.part, loc.block, len)? {
            let piece = usize::try_from(piece).map_err(|_| overflow_err("read length"))?;
            let end = at.checked_add(piece).ok_or_else(|| overflow_err("read"))?;
            let dest = out.get_mut(at..end).ok_or_else(|| overflow_err("read"))?;
            self.source.read_at(disk, dest)?;
            at = end;
        }
        Ok(out)
    }

    /// The file entry at `loc`.
    fn entry(&self, loc: Loc) -> Result<Entry> {
        // A file entry is one block; the last block of a trimmed image may
        // be short, so read what the volume has.
        let want = self.bs;
        let pieces = self.resolve(loc.part, loc.block, want)?;
        let mut buf = Vec::new();
        for (disk, piece) in pieces {
            let mut chunk = vec![0u8; usize::try_from(piece).map_err(|_| overflow_err("entry"))?];
            self.source.read_at(disk, &mut chunk)?;
            buf.extend_from_slice(&chunk);
        }
        let at = Location::Block(u64::from(loc.block));
        let id = verify_tag(&buf, Some(loc.block)).ok_or_else(|| {
            corrupt(
                at,
                CorruptKind::BadSignature {
                    expected: u64::from(TAG_FE),
                    found: u64::from(le16(&buf, 0).unwrap_or(0)),
                },
            )
        })?;
        let (header, size_at, atime, mtime, ctime, ea_at, uid_at) = match id {
            TAG_FE => (176usize, 56usize, 72usize, 84usize, None, 168usize, 36usize),
            TAG_EFE => (216, 56, 80, 92, Some(104usize), 208, 36),
            other => {
                return Err(corrupt(
                    at,
                    CorruptKind::BadSignature {
                        expected: u64::from(TAG_FE),
                        found: u64::from(other),
                    },
                ));
            }
        };
        let truncated = || {
            corrupt(
                at,
                CorruptKind::Truncated {
                    needed: header as u64,
                    available: buf.len() as u64,
                },
            )
        };
        let ea_len = le32(&buf, ea_at).ok_or_else(truncated)?;
        let ad_len = le32(&buf, ea_at.saturating_add(4)).ok_or_else(truncated)?;
        let area_at = header
            .checked_add(usize::try_from(ea_len).map_err(|_| overflow_err("extended attributes"))?)
            .ok_or_else(|| overflow_err("extended attributes"))?;
        let area_end = area_at
            .checked_add(usize::try_from(ad_len).map_err(|_| overflow_err("descriptors"))?)
            .ok_or_else(|| overflow_err("descriptors"))?;
        let area = buf
            .get(area_at..area_end)
            .ok_or_else(|| {
                corrupt(
                    at,
                    CorruptKind::OutOfRange {
                        field: "allocation descriptors",
                        value: area_end as u64,
                        limit_name: "block size",
                        limit: buf.len() as u64,
                    },
                )
            })?
            .to_vec();
        let file_type = buf.get(27).copied().unwrap_or(0);
        let flags = le16(&buf, 34).unwrap_or(0);
        let form = match flags & 7 {
            0 => AdForm::Short,
            1 => AdForm::Long,
            3 => AdForm::Embedded,
            _ => {
                return Err(Error::Unsupported(
                    "UDF extended allocation descriptors".into(),
                ));
            }
        };
        let kind = match file_type {
            4 => NodeKind::Directory,
            0 | 5 => NodeKind::File,
            12 => NodeKind::Symlink,
            _ => NodeKind::Other,
        };
        let time = |off: usize| buf.get(off..off.saturating_add(12)).and_then(timestamp);
        let icb_len = |off: usize| le32(&buf, off).unwrap_or(0);
        let (unique_at, side_icb) = if id == TAG_EFE {
            (200usize, icb_len(136) != 0 || icb_len(152) != 0)
        } else {
            (160, icb_len(112) != 0)
        };
        Ok(Entry {
            loc,
            kind,
            size: le64(&buf, size_at).ok_or_else(truncated)?,
            perm: le32(&buf, uid_at.saturating_add(8)).unwrap_or(0),
            uid: le32(&buf, uid_at).unwrap_or(u32::MAX),
            gid: le32(&buf, uid_at.saturating_add(4)).unwrap_or(u32::MAX),
            modified: time(mtime),
            accessed: time(atime),
            created: ctime.and_then(time),
            form,
            area,
            file_type,
            strategy: le16(&buf, 20).unwrap_or(0),
            links: le16(&buf, 48).unwrap_or(0),
            unique: le64(&buf, unique_at).unwrap_or(0),
            ea_len,
            side_icb,
            extended: id == TAG_EFE,
        })
    }

    /// The partition a short allocation descriptor of `entry` refers to: the
    /// one the entry sits in, except that a file recorded in a metadata
    /// partition keeps its content in the partition below it (a metadata
    /// partition holds no file content). Unconfirmed against real discs.
    fn short_ad_part(&self, entry: &Entry) -> u16 {
        match self.maps.get(usize::from(entry.loc.part)) {
            Some(PartMap::Metadata { under, .. }) if entry.kind == NodeKind::File => *under,
            _ => entry.loc.part,
        }
    }

    /// The extents of a file entry, in file order, continuation extents
    /// followed.
    fn segments(&self, entry: &Entry) -> Result<Vec<Seg>> {
        let mut segs: Vec<Seg> = Vec::new();
        let mut at = 0u64;
        let mut area = entry.area.clone();
        let mut continuations = 0usize;
        loop {
            let step = if entry.form == AdForm::Long { 16 } else { 8 };
            let mut next: Option<(Loc, u64)> = None;
            for ad in area.chunks_exact(step) {
                let raw = le32(ad, 0).unwrap_or(0);
                let kind = raw >> 30;
                let len = u64::from(raw & 0x3FFF_FFFF);
                let loc = if entry.form == AdForm::Long {
                    Loc::long(ad, 0)
                } else {
                    le32(ad, 4).map(|block| Loc {
                        part: self.short_ad_part(entry),
                        block,
                    })
                }
                .ok_or_else(|| overflow_err("allocation descriptor"))?;
                if kind == 3 {
                    next = Some((loc, len));
                    break;
                }
                if len == 0 {
                    continue;
                }
                if kind == 0 {
                    for (disk, piece) in self.resolve(loc.part, loc.block, len)? {
                        segs.push(Seg {
                            start: at,
                            len: piece,
                            disk: Some(disk),
                        });
                        at = at.saturating_add(piece);
                    }
                } else {
                    segs.push(Seg {
                        start: at,
                        len,
                        disk: None,
                    });
                    at = at.saturating_add(len);
                }
                if segs.len() > MAX_EXTENTS {
                    return Err(corrupt(
                        Location::Block(u64::from(entry.loc.block)),
                        CorruptKind::LimitExceeded {
                            what: "file extents",
                            limit: MAX_EXTENTS as u64,
                        },
                    ));
                }
            }
            let Some((loc, len)) = next else {
                return Ok(segs);
            };
            continuations = continuations.saturating_add(1);
            if continuations > MAX_CONTINUATIONS {
                return Err(corrupt(
                    Location::Block(u64::from(entry.loc.block)),
                    CorruptKind::LimitExceeded {
                        what: "continuation extents",
                        limit: MAX_CONTINUATIONS as u64,
                    },
                ));
            }
            let want = len.clamp(24, 1 << 20);
            let buf = self.read_at_loc(loc, want)?;
            if verify_tag(&buf, Some(loc.block)) != Some(TAG_AED) {
                return Err(bad_tag(u64::from(loc.block), TAG_AED));
            }
            let l_ad = usize::try_from(le32(&buf, 20).unwrap_or(0)).unwrap_or(usize::MAX);
            area = buf
                .get(24..24usize.saturating_add(l_ad))
                .ok_or_else(|| {
                    out_of_range("allocation extent length", l_ad as u64, "extent", len)
                })?
                .to_vec();
        }
    }

    /// The content of a file entry as a readable source.
    fn content(&self, entry: &Entry) -> Result<Arc<dyn BlockSource>> {
        if entry.form == AdForm::Embedded {
            let n = usize::try_from(entry.size)
                .unwrap_or(usize::MAX)
                .min(entry.area.len());
            let bytes = entry.area.get(..n).unwrap_or(&[]).to_vec();
            return Ok(Arc::new(MemSource::new(bytes)));
        }
        Ok(Arc::new(UdfSource {
            source: Arc::clone(&self.source),
            segs: self.segments(entry)?,
            size: entry.size,
        }))
    }
}

fn overflow(field: &'static str) -> CorruptKind {
    CorruptKind::Overflow { field }
}

fn overflow_err(field: &'static str) -> Error {
    corrupt(Location::Unspecified, overflow(field))
}

/// The bytes of a file: its extents, with holes reading as zeros.
struct UdfSource {
    source: Arc<dyn BlockSource>,
    segs: Vec<Seg>,
    size: u64,
}

impl BlockSource for UdfSource {
    fn len(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        512
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_range(offset, buf.len(), self.size)?;
        let mut done = 0usize;
        let mut pos = offset;
        let mut idx = self
            .segs
            .partition_point(|s| s.start.saturating_add(s.len) <= pos);
        while done < buf.len() {
            let left = buf.len().saturating_sub(done);
            let (take, disk) = match self.segs.get(idx) {
                None => (left, None),
                Some(seg) if pos < seg.start => {
                    let gap = usize::try_from(seg.start.saturating_sub(pos)).unwrap_or(left);
                    (gap.min(left), None)
                }
                Some(seg) => {
                    let into = pos.saturating_sub(seg.start);
                    let avail = usize::try_from(seg.len.saturating_sub(into)).unwrap_or(left);
                    idx = idx.saturating_add(1);
                    (avail.min(left), seg.disk.map(|d| d.saturating_add(into)))
                }
            };
            let dest = buf
                .get_mut(done..done.saturating_add(take))
                .ok_or_else(|| overflow_err("read"))?;
            match disk {
                Some(at) => self.source.read_at(at, dest)?,
                None => dest.fill(0),
            }
            done = done.saturating_add(take);
            pos = pos.saturating_add(take as u64);
        }
        Ok(())
    }
}

/// A folder entry, read.
struct Fid {
    name: String,
    dir: bool,
    hidden: bool,
    loc: Loc,
}

/// Walks the file identifier descriptors of one folder.
struct Walker {
    src: Arc<dyn BlockSource>,
    size: u64,
    pos: u64,
    window: Vec<u8>,
    window_at: u64,
}

impl Walker {
    fn new(src: Arc<dyn BlockSource>) -> Self {
        let size = src.len();
        Self {
            src,
            size,
            pos: 0,
            window: Vec::new(),
            window_at: 0,
        }
    }

    fn bytes(&mut self, at: u64, len: u64) -> Result<&[u8]> {
        let end = at.saturating_add(len);
        let have = self.window_at.saturating_add(self.window.len() as u64);
        if at < self.window_at || end > have {
            let want = len.max(WINDOW).min(self.size.saturating_sub(at));
            let mut buf = vec![0u8; usize::try_from(want).map_err(|_| overflow_err("window"))?];
            self.src.read_at(at, &mut buf)?;
            self.window = buf;
            self.window_at = at;
        }
        let from = usize::try_from(at.saturating_sub(self.window_at))
            .map_err(|_| overflow_err("window"))?;
        let to = from.saturating_add(usize::try_from(len).map_err(|_| overflow_err("window"))?);
        self.window
            .get(from..to)
            .ok_or_else(|| overflow_err("folder read"))
    }

    fn next_fid(&mut self) -> Result<Option<Fid>> {
        loop {
            let left = self.size.saturating_sub(self.pos);
            if left < 38 {
                return Ok(None);
            }
            let pos = self.pos;
            let head = self.bytes(pos, 38)?;
            let l_fi = u64::from(head.get(19).copied().unwrap_or(0));
            let l_iu = u64::from(le16(head, 36).unwrap_or(0));
            let total = 38u64
                .saturating_add(l_iu)
                .saturating_add(l_fi)
                .saturating_add(3)
                & !3;
            if total > left {
                return Err(corrupt(
                    Location::Byte(pos),
                    CorruptKind::Truncated {
                        needed: total,
                        available: left,
                    },
                ));
            }
            let rec = self.bytes(pos, total)?.to_vec();
            if verify_tag(&rec, None) != Some(TAG_FID) {
                return Err(bad_tag(pos, TAG_FID));
            }
            self.pos = pos.saturating_add(total);
            let flags = rec.get(18).copied().unwrap_or(0);
            if flags & 0x0C != 0 {
                continue; // deleted or the parent entry
            }
            let name_at = 38usize.saturating_add(usize::try_from(l_iu).unwrap_or(0));
            let name_end = name_at.saturating_add(usize::try_from(l_fi).unwrap_or(0));
            let name = osta(rec.get(name_at..name_end).unwrap_or(&[])).replace(['/', ' '], "_");
            let Some(loc) = Loc::long(&rec, 20) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            return Ok(Some(Fid {
                name,
                dir: flags & 0x02 != 0,
                hidden: flags & 0x01 != 0,
                loc,
            }));
        }
    }
}

/// A mounted UDF volume.
pub struct Udf {
    inner: Arc<Inner>,
    root: Loc,
    info: VolumeInfo,
    /// What the descriptors said about writing, read at mount.
    health: VolumeHealth,
    /// The volume set identifier and the logical volume identifier, as stored (128 bytes each).
    names: [Vec<u8>; 2],
    /// What the integrity descriptor said at mount, for the change marker.
    mark: Option<Mark>,
}

/// What the volume's change marker is made of: the integrity descriptor's recording time, the
/// next unique ID and the counts of files and folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mark {
    pub(crate) time: [u8; 12],
    pub(crate) unique: u64,
    pub(crate) files: u32,
    pub(crate) folders: u32,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Udf>();
};

struct Anchor {
    sector: u64,
    main: (u32, u32),
    reserve: (u32, u32),
}

/// Finds the anchor volume descriptor pointer and the sector size.
fn find_anchor(source: &dyn BlockSource) -> Result<Anchor> {
    let size = source.len();
    for ss in SECTOR_SIZES {
        let last = size.checked_div(ss).unwrap_or(0);
        if last == 0 {
            continue;
        }
        let candidates = [Some(256u64), last.checked_sub(257), last.checked_sub(1)];
        for sector in candidates.into_iter().flatten() {
            let Some(at) = sector.checked_mul(ss) else {
                continue;
            };
            if at.saturating_add(512) > size {
                continue;
            }
            let mut buf = [0u8; 512];
            if source.read_at(at, &mut buf).is_err() {
                continue;
            }
            let Ok(location) = u32::try_from(sector) else {
                continue;
            };
            if verify_tag(&buf, Some(location)) == Some(TAG_AVDP) {
                let pair = |at| Some((le32(&buf, at)?, le32(&buf, at.saturating_add(4))?));
                if let (Some(main), Some(reserve)) = (pair(16), pair(24)) {
                    return Ok(Anchor {
                        sector: ss,
                        main,
                        reserve,
                    });
                }
            }
        }
    }
    Err(corrupt(
        Location::Unspecified,
        CorruptKind::Other(NO_ANCHOR),
    ))
}

#[derive(Default)]
struct Vds {
    /// Partition descriptors: (sequence, number, start sector, sectors).
    parts: Vec<(u32, u16, u32, u32)>,
    /// The logical volume descriptor and its sequence number.
    lvd: Option<(u32, Vec<u8>)>,
    label: Option<String>,
    /// The volume set identifier of the primary volume descriptor, as stored (128 bytes).
    set_id: Option<Vec<u8>>,
    /// The partition descriptors as read: (sequence, bytes).
    raw_parts: Vec<(u32, Vec<u8>)>,
}

/// Reads one volume descriptor sequence.
fn read_vds(source: &dyn BlockSource, ss: u64, extent: (u32, u32)) -> Vds {
    let mut vds = Vds::default();
    let (len, loc) = (u64::from(extent.0), u64::from(extent.1));
    let count = len.checked_div(ss).unwrap_or(0).min(MAX_DESCRIPTORS);
    let size = source.len();
    for i in 0..count {
        let sector = loc.saturating_add(i);
        let Some(at) = sector.checked_mul(ss) else {
            break;
        };
        if at >= size {
            break;
        }
        let want = ss.max(DESC_READ.min(2048)).min(size.saturating_sub(at));
        let mut buf = vec![0u8; usize::try_from(want).unwrap_or(0)];
        if source.read_at(at, &mut buf).is_err() {
            continue;
        }
        let Ok(location) = u32::try_from(sector) else {
            continue;
        };
        let Some(id) = verify_tag(&buf, Some(location)) else {
            continue;
        };
        let seq = le32(&buf, 16).unwrap_or(0);
        match id {
            TAG_PVD => {
                if vds.label.is_none() {
                    vds.label = Some(dstring(buf.get(24..56).unwrap_or(&[])));
                    vds.set_id = buf.get(72..200).map(<[u8]>::to_vec);
                }
            }
            TAG_PD => {
                if let (Some(number), Some(start), Some(plen)) =
                    (le16(&buf, 22), le32(&buf, 188), le32(&buf, 192))
                {
                    let newer = vds
                        .raw_parts
                        .iter()
                        .find(|(_, old)| le16(old, 22) == Some(number))
                        .is_none_or(|(old, _)| *old < seq);
                    if newer {
                        vds.raw_parts
                            .retain(|(_, old)| le16(old, 22) != Some(number));
                        vds.raw_parts.push((seq, buf.clone()));
                    }
                    match vds.parts.iter_mut().find(|p| p.1 == number) {
                        Some(old) if old.0 < seq => *old = (seq, number, start, plen),
                        Some(_) => {}
                        None => vds.parts.push((seq, number, start, plen)),
                    }
                }
            }
            TAG_LVD => {
                if vds.lvd.as_ref().is_none_or(|(old, _)| *old < seq) {
                    vds.lvd = Some((seq, buf));
                }
            }
            TAG_TD => break,
            _ => {}
        }
    }
    vds
}

/// A partition map as the logical volume descriptor lists it.
enum RawMap {
    Physical(u16),
    Metadata {
        part: u16,
        main: u32,
        mirror: u32,
    },
    /// A virtual partition (write-once media): its blocks are found through
    /// the VAT, recorded in the physical partition `part`.
    Virtual {
        part: u16,
    },
    /// A sparable partition (CD-RW, DVD-RW): physical, with packets that
    /// may be remapped through the sparing tables.
    Sparable {
        part: u16,
        packet: u16,
        table_bytes: u32,
        tables: Vec<u32>,
    },
    Unsupported(&'static str),
}

fn parse_maps(lvd: &[u8]) -> Result<Vec<RawMap>> {
    let count = le32(lvd, 268).unwrap_or(0);
    let table = usize::try_from(le32(lvd, 264).unwrap_or(0)).unwrap_or(0);
    let end = 440usize.saturating_add(table).min(lvd.len());
    if count > 64 {
        return Err(out_of_range(
            "partition map count",
            u64::from(count),
            "limit",
            64,
        ));
    }
    let mut maps = Vec::new();
    let mut at = 440usize;
    for _ in 0..count {
        let kind = lvd.get(at).copied().unwrap_or(0);
        let len = usize::from(lvd.get(at.saturating_add(1)).copied().unwrap_or(0));
        if len == 0 || at.saturating_add(len) > end {
            return Err(out_of_range(
                "partition map",
                at as u64,
                "map table",
                end as u64,
            ));
        }
        let map = match kind {
            1 => RawMap::Physical(le16(lvd, at.saturating_add(4)).unwrap_or(0)),
            2 => {
                let id = lvd
                    .get(at.saturating_add(5)..at.saturating_add(28))
                    .unwrap_or(&[]);
                if id.starts_with(b"*UDF Metadata Partition") {
                    RawMap::Metadata {
                        part: le16(lvd, at.saturating_add(38)).unwrap_or(0),
                        main: le32(lvd, at.saturating_add(40)).unwrap_or(u32::MAX),
                        mirror: le32(lvd, at.saturating_add(44)).unwrap_or(u32::MAX),
                    }
                } else if id.starts_with(b"*UDF Virtual Partition") {
                    RawMap::Virtual {
                        part: le16(lvd, at.saturating_add(38)).unwrap_or(0),
                    }
                } else if id.starts_with(b"*UDF Sparable Partition") {
                    // Packet length at 40, the number of tables at 42, the
                    // bytes of each at 44, their sectors from 48 (measured on
                    // mkudffs cdrw and dvdrw images).
                    let count = usize::from(lvd.get(at.saturating_add(42)).copied().unwrap_or(0));
                    if count == 0
                        || count > 4
                        || 48usize.saturating_add(count.saturating_mul(4)) > len
                    {
                        return Err(out_of_range(
                            "sparing table count",
                            count as u64,
                            "partition map",
                            len as u64,
                        ));
                    }
                    let tables = (0..count)
                        .filter_map(|i| {
                            le32(
                                lvd,
                                at.saturating_add(48).saturating_add(i.saturating_mul(4)),
                            )
                        })
                        .collect();
                    RawMap::Sparable {
                        part: le16(lvd, at.saturating_add(38)).unwrap_or(0),
                        packet: le16(lvd, at.saturating_add(40)).unwrap_or(0),
                        table_bytes: le32(lvd, at.saturating_add(44)).unwrap_or(0),
                        tables,
                    }
                } else {
                    RawMap::Unsupported("UDF partition map of an unknown type")
                }
            }
            _ => RawMap::Unsupported("UDF partition map of an unknown type"),
        };
        maps.push(map);
        at = at.saturating_add(len);
    }
    Ok(maps)
}

/// What the writer needs of the descriptors `mount` read.
struct Facts {
    /// Sector size.
    ss: u64,
    /// The logical volume descriptor.
    lvd: Vec<u8>,
    /// The partition descriptors, as read.
    pds: Vec<Vec<u8>>,
}

/// Mounts a UDF volume.
pub fn mount(source: Arc<dyn BlockSource>) -> Result<Udf> {
    mount_with(source, None).map(|(udf, _)| udf)
}

/// Mounts a UDF volume on a disc whose last recorded sector (in sectors of
/// `source`'s UDF sector size, from the drive's track information) is
/// `last_recorded`: a write-once disc's VAT is searched for from there, not
/// from the end of `source`.
pub fn mount_recorded(source: Arc<dyn BlockSource>, last_recorded: u64) -> Result<Udf> {
    mount_with(source, Some(last_recorded)).map(|(udf, _)| udf)
}

/// The sparing table at sector `at`, if it is whole: the remapped packets.
fn read_sparing(source: &dyn BlockSource, ss: u64, at: u32, bytes: u32) -> Option<Vec<(u32, u32)>> {
    let pos = u64::from(at).checked_mul(ss)?;
    let want = u64::from(bytes)
        .clamp(56, 65_536)
        .min(source.len().saturating_sub(pos));
    let mut buf = vec![0u8; usize::try_from(want).ok()?];
    source.read_at(pos, &mut buf).ok()?;
    if verify_tag(&buf, Some(at)) != Some(0) || !buf.get(17..)?.starts_with(b"*UDF Sparing Table") {
        return None;
    }
    let count = usize::from(le16(&buf, 48)?);
    let end = 56usize.checked_add(count.checked_mul(8)?)?;
    let entries = buf.get(56..end)?;
    let mut remap = Vec::new();
    for e in entries.as_chunks::<8>().0 {
        let (original, mapped) = (le32(e, 0)?, le32(e, 4)?);
        // 0xFFFFFFF0 and up: available or defective, not a remap.
        if original < 0xFFFF_FFF0 {
            if u64::from(mapped).checked_mul(ss)? >= source.len() {
                return None;
            }
            remap.push((original, mapped));
        }
    }
    Some(remap)
}

/// The VAT whose file entry is block `block` of partition `under`, if that
/// block holds one whole.
fn try_vat(inner: &Inner, under: u16, block: u32) -> Option<Vat> {
    let entry = inner.entry(Loc { part: under, block }).ok()?;
    // A VAT is never larger than the volume it maps (nor 64 MiB): checked
    // before anything is allocated for it.
    if entry.size > MAX_VAT_BYTES || entry.size > inner.source.len() {
        return None;
    }
    let mut bytes = vec![0u8; usize::try_from(entry.size).ok()?];
    inner.content(&entry).ok()?.read_at(0, &mut bytes).ok()?;
    let words = |b: &[u8]| -> Option<Vec<u32>> {
        if !b.len().is_multiple_of(4) {
            return None;
        }
        Some(
            b.as_chunks::<4>()
                .0
                .iter()
                .map(|w| u32::from_le_bytes(*w))
                .collect(),
        )
    };
    if entry.file_type == 248 {
        // 2.00 and later: header (length at 0 counts the implementation use).
        let header_len = usize::from(le16(&bytes, 0)?);
        if header_len < VAT_HEADER || header_len > bytes.len() {
            return None;
        }
        return Some(Vat {
            table: words(bytes.get(header_len..)?)?,
            icb: block,
            old: false,
            header: bytes.get(..header_len)?.to_vec(),
        });
    }
    if entry.file_type == 0 && !entry.extended {
        // 1.50: entries, a 32-byte identifier, the previous VAT's block.
        let tail = bytes.len().checked_sub(36)?;
        if !bytes
            .get(tail.checked_add(1)?..)?
            .starts_with(b"*UDF Virtual Alloc Tbl")
        {
            return None;
        }
        return Some(Vat {
            table: words(bytes.get(..tail)?)?,
            icb: block,
            old: true,
            // The 32-byte identifier as recorded (the writer copies it).
            header: bytes.get(tail..tail.checked_add(32)?)?.to_vec(),
        });
    }
    None
}

/// Whether the 16-byte tag's checksum (byte 4) is the sum of the others.
fn tag_checksum_ok(tag: &[u8]) -> bool {
    let sum = tag
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 4)
        .fold(0u8, |a, (_, b)| a.wrapping_add(*b));
    tag.get(4) == Some(&sum)
}

/// The last whole VAT at or below byte `end` of the physical partition that
/// starts at byte `start` (partition `under`): a cut write leaves sectors
/// after the last VAT, so the search goes back from the end, read in runs,
/// the 16-byte tag first.
fn find_vat(inner: &Inner, under: u16, start: u64, end: u64) -> Result<Vat> {
    let bs = inner.bs;
    let top = end.saturating_sub(start).checked_div(bs).unwrap_or(0);
    let lowest = top.saturating_sub(MAX_VAT_SCAN);
    let run = 64u64;
    let mut vat_like = false;
    let mut hi = top;
    while hi > lowest {
        let lo = hi.saturating_sub(run).max(lowest);
        let bytes = hi.saturating_sub(lo).saturating_mul(bs);
        let mut buf = vec![0u8; usize::try_from(bytes).map_err(|_| overflow_err("VAT search"))?];
        // A run a drive cannot read in one piece (sectors past what is
        // recorded) is read a tag at a time; unreadable blocks are skipped.
        let whole = inner
            .source
            .read_at(start.saturating_add(lo.saturating_mul(bs)), &mut buf)
            .is_ok();
        for block in (lo..hi).rev() {
            let off =
                usize::try_from(block.saturating_sub(lo).saturating_mul(bs)).unwrap_or(usize::MAX);
            let readable = whole || {
                let at = start.saturating_add(block.saturating_mul(bs));
                buf.get_mut(off..off.saturating_add(16))
                    .is_some_and(|tag| inner.source.read_at(at, tag).is_ok())
            };
            if !readable {
                continue;
            }
            // The sector where the VAT's ICB must be (the last one recorded): one that says
            // "VAT file entry" in its file type (248) and carries its own block number as its
            // tag location is a VAT whose tag checksum or identifier was damaged, not a sector
            // that was never written. (A zero sector, padding, a directory or file data has
            // neither.)
            if block.saturating_add(1) == top
                && buf.get(off.saturating_add(27)) == Some(&248)
                && u32::try_from(block)
                    .ok()
                    .is_some_and(|b| le32(&buf, off.saturating_add(12)) == Some(b))
            {
                vat_like = true;
            }
            let id = le16(&buf, off);
            if id != Some(TAG_FE) && id != Some(TAG_EFE) {
                continue;
            }
            // A file entry of type 248 (2.00 and later), or a plain one of type
            // 0 (1.50), whose tag is sound and that is not a whole VAT: a VAT
            // that was damaged, not a disc waiting for its first one.
            if let Some(tag) = buf.get(off..off.saturating_add(16))
                && matches!(buf.get(off.saturating_add(27)), Some(&248) | Some(&0))
                && tag_checksum_ok(tag)
            {
                vat_like = true;
            }
            if let Some(vat) = u32::try_from(block)
                .ok()
                .and_then(|b| try_vat(inner, under, b))
            {
                return Ok(vat);
            }
        }
        hi = lo;
    }
    if vat_like {
        return Err(corrupt(
            Location::Unspecified,
            CorruptKind::Other(
                "no whole UDF virtual allocation table near the last recorded sector",
            ),
        ));
    }
    // The volume structures are whole and nothing in the search range is a
    // VAT: a first burn that was cut before its VAT, not damage.
    Err(Error::unsupported(UNFINISHED_DISC))
}

fn mount_with(source: Arc<dyn BlockSource>, last_recorded: Option<u64>) -> Result<(Udf, Facts)> {
    let anchor = find_anchor(&*source)?;
    let ss = anchor.sector;
    let mut vds = read_vds(&*source, ss, anchor.main);
    if vds.lvd.is_none() || vds.parts.is_empty() {
        let reserve = read_vds(&*source, ss, anchor.reserve);
        if reserve.lvd.is_some() && !reserve.parts.is_empty() {
            vds = reserve;
        }
    }
    let Some((_, lvd)) = vds.lvd.take() else {
        return Err(corrupt(
            Location::Unspecified,
            CorruptKind::Other("no UDF logical volume descriptor"),
        ));
    };
    let bs = u64::from(le32(&lvd, 212).unwrap_or(0));
    if !(512..=65_536).contains(&bs) || !bs.is_power_of_two() {
        return Err(corrupt(
            Location::Unspecified,
            CorruptKind::InvalidValue {
                field: "logical block size",
                value: bs,
            },
        ));
    }
    let raw = parse_maps(&lvd)?;
    let size = source.len();
    let physical = |number: u16| -> Result<PartMap> {
        let (_, _, start, len) = vds
            .parts
            .iter()
            .find(|p| p.1 == number)
            .copied()
            .ok_or_else(|| {
                corrupt(
                    Location::Unspecified,
                    CorruptKind::InvalidValue {
                        field: "partition number",
                        value: u64::from(number),
                    },
                )
            })?;
        let start = u64::from(start).saturating_mul(ss);
        if start >= size {
            // A write-once disc cut after its volume structures and before anything of its
            // partition was recorded: a first burn that did not get as far as its first VAT.
            if last_recorded.is_some() {
                return Err(Error::unsupported(UNFINISHED_DISC));
            }
            return Err(out_of_range("partition start", start, "volume size", size));
        }
        Ok(PartMap::Physical {
            start,
            len: u64::from(len).saturating_mul(ss),
        })
    };
    // First the physical partitions, so a metadata file can be read from one.
    let mut maps = Vec::with_capacity(raw.len());
    for map in &raw {
        maps.push(match map {
            RawMap::Physical(number) => physical(*number)?,
            RawMap::Sparable {
                part,
                packet,
                table_bytes,
                tables,
            } => {
                let PartMap::Physical { start, len } = physical(*part)? else {
                    return Err(overflow_err("sparable partition"));
                };
                if *packet == 0 {
                    return Err(corrupt(
                        Location::Unspecified,
                        CorruptKind::InvalidValue {
                            field: "sparable packet length",
                            value: 0,
                        },
                    ));
                }
                let remap = tables
                    .iter()
                    .find_map(|&at| read_sparing(&*source, ss, at, *table_bytes))
                    .ok_or_else(|| {
                        corrupt(
                            Location::Unspecified,
                            CorruptKind::Other("no whole UDF sparing table"),
                        )
                    })?;
                PartMap::Sparable {
                    start,
                    len,
                    packet: u64::from(*packet),
                    remap,
                }
            }
            RawMap::Virtual { .. } => PartMap::Unsupported("UDF virtual partition"),
            RawMap::Metadata { .. } => PartMap::Unsupported("UDF metadata partition"),
            RawMap::Unsupported(what) => PartMap::Unsupported(what),
        });
    }
    for map in &raw {
        if let RawMap::Unsupported(what) = map {
            return Err(Error::Unsupported((*what).into()));
        }
    }
    let mut inner = Inner {
        source: Arc::clone(&source),
        bs,
        maps,
    };
    for (index, map) in raw.iter().enumerate() {
        let RawMap::Virtual { part } = map else {
            continue;
        };
        let under = raw
            .iter()
            .position(|m| matches!(m, RawMap::Physical(n) if n == part))
            .and_then(|p| u16::try_from(p).ok())
            .ok_or_else(|| {
                corrupt(
                    Location::Unspecified,
                    CorruptKind::InvalidValue {
                        field: "virtual partition's partition number",
                        value: u64::from(*part),
                    },
                )
            })?;
        let Some(&PartMap::Physical { start, len }) = inner.maps.get(usize::from(under)) else {
            return Err(overflow_err("virtual partition"));
        };
        let end = last_recorded
            .and_then(|s| s.checked_add(1)?.checked_mul(ss))
            .unwrap_or(size)
            .min(size)
            .min(start.saturating_add(len));
        let vat = find_vat(&inner, under, start, end)?;
        if let Some(slot) = inner.maps.get_mut(index) {
            *slot = PartMap::Virtual { under, vat };
        }
    }
    for (index, map) in raw.iter().enumerate() {
        let RawMap::Metadata { part, main, mirror } = map else {
            continue;
        };
        let under = raw
            .iter()
            .position(|m| matches!(m, RawMap::Physical(n) if n == part))
            .and_then(|p| u16::try_from(p).ok())
            .ok_or_else(|| {
                corrupt(
                    Location::Unspecified,
                    CorruptKind::InvalidValue {
                        field: "metadata partition's partition number",
                        value: u64::from(*part),
                    },
                )
            })?;
        let runs = [*main, *mirror]
            .into_iter()
            .filter(|&b| b != u32::MAX)
            .find_map(|block| {
                let loc = Loc { part: under, block };
                let entry = inner.entry(loc).ok()?;
                let segs = inner.segments(&entry).ok()?;
                let runs: Vec<MetaRun> = segs
                    .iter()
                    .filter_map(|s| {
                        Some(MetaRun {
                            start: s.start,
                            disk: s.disk?,
                            len: s.len,
                        })
                    })
                    .collect();
                (!runs.is_empty()).then_some(runs)
            })
            .ok_or_else(|| {
                corrupt(
                    Location::Unspecified,
                    CorruptKind::Other("UDF metadata file unreadable"),
                )
            })?;
        if let Some(slot) = inner.maps.get_mut(index) {
            *slot = PartMap::Metadata { under, runs };
        }
    }
    let inner = Arc::new(inner);
    let fsd_loc = Loc::long(&lvd, 248).ok_or_else(|| overflow_err("file set descriptor"))?;
    let fsd = inner.read_at_loc(fsd_loc, bs)?;
    if verify_tag(&fsd, Some(fsd_loc.block)) != Some(TAG_FSD) {
        return Err(bad_tag(u64::from(fsd_loc.block), TAG_FSD));
    }
    let root = Loc::long(&fsd, 400).ok_or_else(|| overflow_err("root directory"))?;
    let root_entry = inner.entry(root)?;
    if root_entry.kind != NodeKind::Directory {
        return Err(corrupt(
            Location::Block(u64::from(root.block)),
            CorruptKind::InvalidValue {
                field: "root file type",
                value: 0,
            },
        ));
    }
    let name = dstring(lvd.get(84..212).unwrap_or(&[]));
    let name = if name.is_empty() {
        vds.label.clone().unwrap_or_default()
    } else {
        name
    };
    let mut info = VolumeInfo::new(if name.is_empty() {
        "UDF volume".to_owned()
    } else {
        name
    });
    info.format = Some("UDF");
    info.total_bytes = inner.maps.iter().find_map(|m| match m {
        PartMap::Physical { len, .. } | PartMap::Sparable { len, .. } => Some(*len),
        _ => None,
    });
    info.local_times = false;
    let pds: Vec<Vec<u8>> = vds.raw_parts.into_iter().map(|(_, pd)| pd).collect();
    // A descriptor that cannot be read does not stop the volume being read: it is damaged.
    let lvid = write::Lvid::peek(&*source, &lvd, ss).unwrap_or(write::LvidState::Damaged);
    let unbuilt = raw.iter().any(|m| matches!(m, RawMap::Virtual { .. }))
        || health::unsupported(&lvd, &pds, &raw, root_entry.strategy).is_some();
    let health = health::health(health::descriptor_refusal(&lvd, &pds, &raw), &lvid, unbuilt);
    let mark = match &lvid {
        write::LvidState::Found(found) => Some(found.mark()),
        _ => None,
    };
    let names = [
        vds.set_id.unwrap_or_default(),
        lvd.get(84..212).unwrap_or(&[]).to_vec(),
    ];
    let facts = Facts { ss, lvd, pds };
    Ok((
        Udf {
            inner,
            root,
            info,
            health,
            names,
            mark,
        },
        facts,
    ))
}

impl Udf {
    /// The volume's identity with `mark` as its change marker (the write mount's own, live): `id`
    /// from the volume set identifier, the logical volume identifier and the block size, which
    /// last as long as the volume; `change` from the integrity descriptor's recording time, next
    /// unique ID and counts (and, on a write-once disc, the virtual allocation table's length and where its entry is).
    /// Best effort: a writer that changes the disc without recording that in its integrity
    /// descriptor is not seen. `None` for a volume with no readable integrity descriptor.
    pub(crate) fn identity_with(&self, mark: Option<Mark>) -> Option<VolumeIdentity> {
        let mark = mark?;
        let mut id = health::Mix::new();
        for name in &self.names {
            id.write(name);
        }
        id.write(&self.inner.bs.to_le_bytes());
        let mut change = health::Mix::new();
        change.write(&mark.time);
        change.write(&mark.unique.to_le_bytes());
        change.write(&mark.files.to_le_bytes());
        change.write(&mark.folders.to_le_bytes());
        for map in &self.inner.maps {
            if let PartMap::Virtual { vat, .. } = map {
                // Every append writes the VAT again, in a new place.
                change.write(&u64::try_from(vat.table.len()).unwrap_or(0).to_le_bytes());
                change.write(&vat.icb.to_le_bytes());
            }
        }
        Some(VolumeIdentity {
            id: id.finish(),
            change: change.finish(),
        })
    }

    /// The volume set identifier's first 16 characters when they are hexadecimal digits, as UDF
    /// asks (they are where Linux's `blkid` takes the UUID from), as a 64-bit number.
    fn set_serial(&self) -> Option<u64> {
        let text = dstring(self.names.first()?);
        let digits = text.get(..16)?;
        digits
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
            .then(|| u64::from_str_radix(digits, 16).ok())
            .flatten()
    }

    fn entry(&self, node: NodeId) -> Result<Entry> {
        let loc = Loc::from_node(node).ok_or_else(|| not_found(node))?;
        self.inner.entry(loc)
    }

    fn folder(&self, node: NodeId) -> Result<Walker> {
        let entry = self.entry(node)?;
        if entry.kind != NodeKind::Directory {
            return Err(Error::NotADirectory { node: node.0 });
        }
        if entry.size > MAX_DIR_BYTES {
            return Err(out_of_range(
                "folder size",
                entry.size,
                "folder limit",
                MAX_DIR_BYTES,
            ));
        }
        Ok(Walker::new(self.inner.content(&entry)?))
    }

    fn link_target(&self, entry: &Entry) -> Result<String> {
        if entry.size > MAX_LINK_BYTES {
            return Err(out_of_range(
                "link target size",
                entry.size,
                "limit",
                MAX_LINK_BYTES,
            ));
        }
        let source = self.inner.content(entry)?;
        let mut data = vec![0u8; usize::try_from(source.len()).unwrap_or(0)];
        source.read_at(0, &mut data)?;
        let mut parts: Vec<String> = Vec::new();
        let mut absolute = false;
        let mut at = 0usize;
        while let Some(head) = data.get(at..at.saturating_add(4)) {
            let kind = head.first().copied().unwrap_or(0);
            let len = usize::from(head.get(1).copied().unwrap_or(0));
            let name_at = at.saturating_add(4);
            let name = data
                .get(name_at..name_at.saturating_add(len))
                .unwrap_or(&[]);
            match kind {
                1 | 2 => absolute = true,
                3 => parts.push("..".to_owned()),
                4 => parts.push(".".to_owned()),
                5 => parts.push(osta(name)),
                _ => {}
            }
            at = name_at.saturating_add(len);
        }
        let joined = parts.join("/");
        Ok(if absolute {
            format!("/{joined}")
        } else {
            joined
        })
    }

    fn mode(entry: &Entry) -> u16 {
        let class = |shift: u32| ((entry.perm >> shift) & 7) as u16;
        let bits = (class(10) << 6) | (class(5) << 3) | class(0);
        let kind: u16 = match entry.kind {
            NodeKind::Directory => 0o040_000,
            NodeKind::File => 0o100_000,
            NodeKind::Symlink => 0o120_000,
            NodeKind::Other => 0,
        };
        kind | bits
    }

    fn shown_size(&self, entry: &Entry) -> Option<u64> {
        match entry.kind {
            NodeKind::Directory => None,
            NodeKind::Symlink => self
                .link_target(entry)
                .ok()
                .map(|t| u64::try_from(t.len()).unwrap_or(0)),
            _ => Some(entry.size),
        }
    }
}

struct UdfDir {
    fs: Arc<Inner>,
    walker: Walker,
    done: bool,
}

impl DirStream for UdfDir {
    fn next_batch(&mut self, out: &mut DirBatch, max: usize) -> Result<DirProgress> {
        if self.done {
            return Ok(DirProgress::Done);
        }
        let mut added = 0usize;
        while added < max {
            match self.walker.next_fid() {
                Ok(Some(fid)) => {
                    let entry = self.fs.entry(fid.loc).ok();
                    let kind = entry.as_ref().map_or(
                        if fid.dir {
                            NodeKind::Directory
                        } else {
                            NodeKind::File
                        },
                        |e| e.kind,
                    );
                    out.push(DirEntry {
                        node: fid.loc.node(),
                        name: &fid.name,
                        kind,
                        size: entry
                            .as_ref()
                            .filter(|e| matches!(e.kind, NodeKind::File | NodeKind::Other))
                            .map(|e| e.size),
                        resource_size: None,
                        modified: entry.as_ref().and_then(|e| e.modified),
                        flags: if fid.hidden {
                            EntryFlags::HIDDEN
                        } else {
                            EntryFlags::EMPTY
                        },
                    });
                    added = added.saturating_add(1);
                }
                Ok(None) => {
                    self.done = true;
                    return Ok(DirProgress::Done);
                }
                Err(e) => {
                    self.done = true;
                    return Err(e);
                }
            }
        }
        Ok(DirProgress::More)
    }
}

impl FileSystem for Udf {
    fn info(&self) -> VolumeInfo {
        self.info.clone()
    }

    fn identity(&self) -> Option<VolumeIdentity> {
        self.identity_with(self.mark)
    }

    fn volume_uuid(&self) -> Option<VolumeUuid> {
        self.set_serial().map(VolumeUuid::Serial64)
    }

    fn link_count(&self, node: NodeId) -> Result<Option<u32>> {
        Ok(Some(u32::from(self.entry(node)?.links)))
    }

    fn health(&self) -> VolumeHealth {
        self.health.clone()
    }

    fn capabilities(&self) -> Option<&'static atlas_fs_core::capability::Capabilities> {
        CAPABILITIES.first()
    }

    fn root(&self) -> NodeId {
        self.root.node()
    }

    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        let entry = self.entry(node)?;
        let link_target = if entry.kind == NodeKind::Symlink {
            self.link_target(&entry).ok()
        } else {
            None
        };
        let owner = (entry.uid != u32::MAX || entry.gid != u32::MAX).then(|| Owner {
            user: if entry.uid == u32::MAX { 0 } else { entry.uid },
            group: if entry.gid == u32::MAX { 0 } else { entry.gid },
            mode: Self::mode(&entry),
        });
        Ok(Metadata {
            node,
            kind: entry.kind,
            size: self.shown_size(&entry),
            resource_size: None,
            created: entry.created,
            modified: entry.modified,
            accessed: entry.accessed,
            flags: EntryFlags::EMPTY,
            link_target,
            finder_codes: None,
            owner,
            attributes: None,
            finder_info: None,
        })
    }

    fn lookup(&self, dir: NodeId, name: &str) -> Result<Option<NodeId>> {
        let fold = |s: &str| s.chars().flat_map(char::to_lowercase).collect::<String>();
        let want = fold(name);
        let mut walker = self.folder(dir)?;
        let mut loose = None;
        while let Some(fid) = walker.next_fid()? {
            if fid.name == name {
                return Ok(Some(fid.loc.node()));
            }
            if loose.is_none() && fold(&fid.name) == want {
                loose = Some(fid.loc.node());
            }
        }
        Ok(loose)
    }

    fn read_dir(&self, dir: NodeId) -> Result<Box<dyn DirStream>> {
        Ok(Box::new(UdfDir {
            fs: Arc::clone(&self.inner),
            walker: self.folder(dir)?,
            done: false,
        }))
    }

    fn extents(&self, node: NodeId, stream: Stream) -> Result<Vec<Extent>> {
        let entry = self.entry(node)?;
        if entry.kind == NodeKind::Directory {
            return Err(Error::IsADirectory { node: node.0 });
        }
        if stream == Stream::Resource
            || entry.kind == NodeKind::Symlink
            || entry.form == AdForm::Embedded
        {
            return Ok(Vec::new());
        }
        let mut out: Vec<Extent> = Vec::new();
        for seg in self.inner.segments(&entry)? {
            let Some(disk) = seg.disk else { continue };
            let len = seg.len.min(entry.size.saturating_sub(seg.start));
            if len == 0 {
                continue;
            }
            match out.last_mut() {
                Some(last) if last.offset.saturating_add(last.len) == disk => {
                    last.len = last.len.saturating_add(len);
                }
                _ => out.push(Extent { offset: disk, len }),
            }
        }
        Ok(out)
    }

    fn open(&self, node: NodeId, stream: Stream) -> Result<Arc<dyn BlockSource>> {
        let entry = self.entry(node)?;
        if entry.kind == NodeKind::Directory {
            return Err(Error::IsADirectory { node: node.0 });
        }
        if stream == Stream::Resource {
            return Err(Error::NoSuchStream { node: node.0 });
        }
        if entry.kind == NodeKind::Symlink {
            return Ok(Arc::new(MemSource::new(
                self.link_target(&entry)?.into_bytes(),
            )));
        }
        self.inner.content(&entry)
    }
}

mod write;
pub use write::{
    AppendPlan, BlankMedia, BlankVolume, Chunk, NewVolume, PlanItem, UdfAppend, UdfWrite,
    check_append, mount_append, mount_writable, new_volume,
};

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_compat;
#[cfg(test)]
mod tests_disc;

mod capabilities;
pub use capabilities::CAPABILITIES;
