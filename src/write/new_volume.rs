// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A new UDF volume for a blank write-once disc (CD-R, DVD-R and DVD+R, BD-R).
//!
//! The layout is what `mkudffs --media-type=cdr|dvdr|bdr` lays down, measured
//! field by field on its images (X7 session 7): the volume recognition
//! sequence at sector 16, the main descriptor sequence at 96, the integrity
//! descriptor at 128, the reserve sequence at 240 (224 on a BD), the anchor
//! at 256 (the disc is not closed, so there is no second one), then the
//! partition from the next write unit: the file set descriptor, the root
//! folder and, as the last sector of the first unit, the first VAT. The plan
//! is one run from sector 0 with every gap written as zeros, as a write-once
//! disc is written in order.
//!
//! Only the partition's length and the free space the integrity descriptor
//! counts depend on the disc's size (measured on images of a CD, a DVD and a
//! BD at their real size).
//!
//! A cut before the first VAT leaves a disc that opens as unfinished
//! ([`crate::is_unfinished_disc`]); the VAT's sector is the commit.

// This builds descriptors from the caller's parameters (a label, sector counts it
// checks first) and reads no disc byte, so the hostile-input lints for
// arithmetic and casts do not apply: every offset below is a constant of the
// layout and every size is bounded by `MAX_LAYOUT`.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::sync::Arc;

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::fs::Timestamp;
use atlas_fs_core::io::block::MemSource;

use super::mount::{timestamp_now, timestamp_of};
use super::plan::{AppendPlan, PlanItem};
use super::tag;
use super::vat::{UdfAppend, mount_append};
use crate::{TAG_EFE, TAG_FID};

const SECTOR: usize = 2048;
const IMPL_ID: &[u8] = b"*Disk Atlas";
/// The most sectors a new volume's own layout may take (a `min_end` beyond
/// this is refused: the zeros would be written for nothing).
const MAX_LAYOUT: u64 = 1 << 16;

/// The kind of blank disc a new volume is laid out for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlankMedia {
    /// CD-R: written a sector at a time, UDF 2.01.
    CdR,
    /// DVD-R and DVD+R: 16-sector ECC blocks, UDF 2.01.
    DvdR,
    /// BD-R: 32-sector clusters, UDF 2.50.
    BdR,
}

impl BlankMedia {
    /// Sectors of the medium's write unit (what `mkudffs` aligns the
    /// partition and the first VAT to).
    pub fn write_unit(self) -> u32 {
        match self {
            Self::CdR => 1,
            Self::DvdR => 16,
            Self::BdR => 32,
        }
    }

    /// Sectors of the smallest first track: a CD track is at least 4 seconds,
    /// 300 sectors (`mkudffs` puts the VAT at 299); the DVD and BD ones are
    /// the write unit.
    pub fn min_track(self) -> u64 {
        match self {
            Self::CdR => 300,
            Self::DvdR | Self::BdR => 0,
        }
    }

    /// The UDF revision `mkudffs` writes for the medium by default.
    fn revision(self) -> u16 {
        match self {
            Self::CdR | Self::DvdR => 0x0201,
            Self::BdR => 0x0250,
        }
    }

    /// Where the reserve descriptor sequence starts (16 sectors long).
    fn reserve_sequence(self) -> u32 {
        match self {
            Self::BdR => 224,
            Self::CdR | Self::DvdR => 240,
        }
    }
}

/// What to lay out.
#[derive(Clone, Debug)]
pub struct NewVolume {
    /// The kind of blank disc.
    pub media: BlankMedia,
    /// The volume's name: the label of the logical volume, the file set and
    /// the VAT (at most 30 characters are kept for the 32-byte fields).
    pub label: String,
    /// Usable sectors of the disc: where the track ends. The partition runs
    /// to here.
    pub sectors: u64,
    /// Sectors of the write unit; `None` is the medium's. An image uses 1.
    pub write_unit: Option<u32>,
    /// The first VAT is at or after this sector (more than the medium's own
    /// smallest first track, [`BlankMedia::min_track`], when given).
    pub min_end: u64,
    /// The recording time; `None` is now.
    pub time: Option<Timestamp>,
    /// The 16 hexadecimal digits that start the volume set identifier,
    /// from the time when `None`.
    pub set_id: Option<u64>,
}

impl NewVolume {
    /// A volume for `media` named `label` on a disc of `sectors` usable
    /// sectors, the medium's write unit, now.
    pub fn new(media: BlankMedia, label: &str, sectors: u64) -> Self {
        Self {
            media,
            label: label.to_owned(),
            sectors,
            write_unit: None,
            min_end: 0,
            time: None,
            set_id: None,
        }
    }
}

/// A new volume laid out and not yet written.
pub struct BlankVolume {
    /// Sector 0 up to and including the first VAT, ready to stream or to
    /// write to an image.
    pub plan: AppendPlan,
    /// The write unit in sectors that the volume was laid out for: set it
    /// again on appends (it is taken over by [`BlankVolume::open`]).
    pub write_unit: u32,
    /// Sector of the partition's first block.
    pub partition_start: u64,
    /// The disc's usable sectors.
    pub sectors: u64,
    bytes: Arc<[u8]>,
}

impl BlankVolume {
    /// The new volume opened for appending as if the plan was on the disc:
    /// create files and folders on it, then
    /// `blank.plan.clone().then(appended.plan()?)` is the whole first burn.
    pub fn open(&self) -> Result<UdfAppend> {
        let end = self.plan.end_sector;
        Ok(mount_append(
            Arc::new(MemSource::new(Arc::clone(&self.bytes))),
            end.saturating_sub(1),
            end,
            self.sectors,
        )?
        .with_write_unit(self.write_unit))
    }
}

fn put(buf: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(dest) = buf.get_mut(at..at.saturating_add(bytes.len())) {
        dest.copy_from_slice(bytes);
    }
}

/// A name as CS0 (compression 8 when every character fits).
fn cs0(text: &str) -> Vec<u8> {
    super::UdfWrite::cs0(text)
}

/// A dstring of `field` bytes: the CS0 text, zeros, the length last. Text
/// that does not fit is cut at a character.
fn dstring(text: &str, field: usize) -> Vec<u8> {
    // No field holds more than 128 characters: cut first so a long label costs nothing.
    let mut text: String = text.chars().take(128).collect();
    while cs0(&text).len() > field.saturating_sub(1) {
        text.pop();
    }
    let body = if text.is_empty() {
        Vec::new()
    } else {
        cs0(&text)
    };
    let mut out = vec![0u8; field];
    put(&mut out, 0, &body);
    if let Some(last) = out.last_mut() {
        *last = u8::try_from(body.len()).unwrap_or(0);
    }
    out
}

/// An entity identifier: flags 0, the identifier, the suffix.
fn regid(id: &[u8], suffix: [u8; 8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    put(&mut out, 1, id);
    put(&mut out, 24, &suffix);
    out
}

/// The suffix of the identifiers UDF defines: the revision, then the
/// operating system (undefined).
fn udf_suffix(revision: u16) -> [u8; 8] {
    let [lo, hi] = revision.to_le_bytes();
    [lo, hi, 0, 0, 0, 0, 0, 0]
}

fn charset() -> [u8; 64] {
    let mut out = [0u8; 64];
    put(&mut out, 1, b"OSTA Compressed Unicode");
    out
}

/// A descriptor of `size` bytes, tagged, sealed over `crc_len` bytes.
struct Desc {
    buf: Vec<u8>,
}

impl Desc {
    fn new(id: u16, size: usize) -> Self {
        let mut buf = vec![0u8; size];
        tag::begin(&mut buf, id, 3);
        put(&mut buf, 6, &1u16.to_le_bytes());
        Self { buf }
    }

    fn at(&mut self, at: usize, bytes: &[u8]) -> &mut Self {
        put(&mut self.buf, at, bytes);
        self
    }

    fn u16(&mut self, at: usize, v: u16) -> &mut Self {
        self.at(at, &v.to_le_bytes())
    }

    fn u32(&mut self, at: usize, v: u32) -> &mut Self {
        self.at(at, &v.to_le_bytes())
    }

    fn u64(&mut self, at: usize, v: u64) -> &mut Self {
        self.at(at, &v.to_le_bytes())
    }

    fn seal(mut self, location: u32, crc_len: usize) -> Vec<u8> {
        tag::seal_with(&mut self.buf, location, crc_len);
        self.buf
    }
}

/// A long allocation descriptor: length, block, partition reference.
fn long_ad(len: u32, block: u32, part: u16) -> [u8; 16] {
    let mut out = [0u8; 16];
    put(&mut out, 0, &len.to_le_bytes());
    put(&mut out, 4, &block.to_le_bytes());
    put(&mut out, 8, &part.to_le_bytes());
    out
}

/// An extended file entry with its data embedded.
fn efe(
    location: u32,
    file_type: u8,
    permissions: u32,
    links: u16,
    unique: u64,
    time: &[u8; 12],
    data: &[u8],
) -> Vec<u8> {
    let mut d = Desc::new(TAG_EFE, 216 + data.len());
    d.u16(20, 4) // strategy 4
        .u16(24, 1) // one entry
        .at(27, &[file_type])
        .u16(34, 3) // embedded data
        .u32(44, permissions)
        .u16(48, links)
        .u64(56, data.len() as u64)
        .u64(64, data.len() as u64)
        .at(80, time)
        .at(92, time)
        .at(104, time)
        .at(116, time)
        .u32(128, 1) // checkpoint
        .at(168, &regid(IMPL_ID, [0; 8]))
        .u64(200, unique)
        .u32(212, data.len() as u32)
        .at(216, data);
    let crc = d.buf.len().saturating_sub(16);
    d.seal(location, crc)
}

/// The parent record the root folder holds: itself.
fn root_parent_record(bs: u32) -> Vec<u8> {
    let mut d = Desc::new(TAG_FID, 40);
    d.u16(16, 1) // file version
        .at(18, &[0x0A]) // folder and parent
        .at(20, &long_ad(bs, 1, 1));
    d.seal(1, 24)
}

fn place(img: &mut [u8], sector: u64, bytes: &[u8]) {
    let at = usize::try_from(sector.saturating_mul(SECTOR as u64)).unwrap_or(usize::MAX);
    put(img, at, bytes);
}

/// Lays the volume out. See the module notes.
pub fn new_volume(p: &NewVolume) -> Result<BlankVolume> {
    let unit = u64::from(p.write_unit.unwrap_or_else(|| p.media.write_unit()).max(1));
    let revision = p.media.revision();
    let reserve = u64::from(p.media.reserve_sequence());
    let part_start = 257u64.div_ceil(unit).saturating_mul(unit);
    // The first VAT is the last sector of a unit, after the file set
    // descriptor and the root folder.
    let end = part_start
        .saturating_add(3)
        .max(p.min_end)
        .max(p.media.min_track())
        .div_ceil(unit)
        .saturating_mul(unit);
    if end > MAX_LAYOUT {
        return Err(Error::unsupported(
            "a first track of more than 65536 sectors",
        ));
    }
    if p.sectors <= end {
        return Err(Error::NoSpace {
            needed: end.saturating_sub(p.sectors).saturating_mul(SECTOR as u64),
            free: 0,
            what: "disc too small for a UDF volume",
        });
    }
    if p.sectors > u64::from(u32::MAX) {
        return Err(Error::unsupported("a disc of more than 2^32 sectors"));
    }
    let part_len = p.sectors.saturating_sub(part_start);
    let part_len32 = u32::try_from(part_len).map_err(|_| Error::unsupported("a partition size"))?;
    let time = p.time.map_or_else(timestamp_now, |t| timestamp_of(Some(t)));
    let set_id = p.set_id.unwrap_or_else(|| {
        let mut h = 0xCBF2_9CE4_8422_2325u64;
        for b in time.iter().copied().chain(p.label.bytes()) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01B3);
        }
        h
    });
    let label32 = dstring(&p.label, 32);
    let label128 = dstring(&p.label, 128);
    let set_text = format!("{set_id:016x}{}", p.label);

    let impl_regid = regid(IMPL_ID, [0; 8]);
    let mut img = vec![0u8; usize::try_from(end).unwrap_or(0) * SECTOR];

    // The volume recognition sequence.
    for (sector, id) in [(16u64, b"BEA01"), (17, b"NSR03"), (18, b"TEA01")] {
        let mut s = [0u8; 7];
        put(&mut s, 1, id);
        s[6] = 1;
        place(&mut img, sector, &s);
    }

    // Unallocated space the descriptor sequences leave (what `udfinfo`
    // reports as USPACE and the unallocated space descriptor lists).
    let mut free: Vec<(u64, u64)> = vec![(20, 76), (112, 16), (129, reserve.saturating_sub(129))];
    if reserve.saturating_add(16) < 256 {
        free.push((
            reserve.saturating_add(16),
            256u64.saturating_sub(reserve.saturating_add(16)),
        ));
    }
    if part_start > 257 {
        free.push((257, part_start.saturating_sub(257)));
    }

    // Both descriptor sequences: the main at 96, the reserve after.
    for base in [96u64, reserve] {
        let at = |n: u64| u32::try_from(base.saturating_add(n)).unwrap_or(0);
        let mut pvd = Desc::new(1, 512);
        pvd.u32(16, 1)
            .at(24, &label32)
            .u16(56, 1)
            .u16(58, 1)
            .u16(60, 2)
            .u16(62, 3)
            .u32(64, 1)
            .u32(68, 1)
            .at(72, &dstring(&set_text, 128))
            .at(200, &charset())
            .at(264, &charset())
            .at(344, &regid(IMPL_ID, [0; 8]))
            .at(376, &time)
            .at(388, &impl_regid)
            .u16(488, 1);
        place(&mut img, base, &pvd.seal(at(0), 496));

        let mut lvd = Desc::new(6, 510);
        lvd.u32(16, 2)
            .at(20, &charset())
            .at(84, &label128)
            .u32(212, SECTOR as u32)
            .at(216, &regid(b"*OSTA UDF Compliant", udf_suffix(revision)))
            .at(248, &long_ad(SECTOR as u32, 0, 1))
            .u32(264, 70)
            .u32(268, 2)
            .at(272, &impl_regid)
            .u32(432, SECTOR as u32)
            .u32(436, 128)
            // Map 0: the physical partition 0 of the type 1 form.
            .at(440, &[1, 6, 1, 0, 0, 0])
            // Map 1: the virtual partition over it.
            .at(446, &[2, 64, 0, 0])
            .at(450, &regid(b"*UDF Virtual Partition", udf_suffix(revision)))
            .u16(482, 1);
        // The map's own regid starts after the 4 header bytes (the type 2
        // form: type, length, two reserved).
        place(&mut img, base + 1, &lvd.seal(at(1), 494));

        let mut pd = Desc::new(5, 512);
        pd.u32(16, 3)
            .u16(20, 1)
            .at(24, &regid(b"+NSR03", [0; 8]))
            .u32(184, 2)
            .u32(188, u32::try_from(part_start).unwrap_or(0))
            .u32(192, part_len32)
            .at(196, &impl_regid);
        place(&mut img, base + 2, &pd.seal(at(2), 496));

        let mut usd = Desc::new(7, 24 + free.len() * 8);
        usd.u32(16, 4).u32(20, free.len() as u32);
        for (i, (from, count)) in free.iter().enumerate() {
            usd.u32(
                24 + i * 8,
                u32::try_from(count * SECTOR as u64).unwrap_or(0),
            )
            .u32(28 + i * 8, u32::try_from(*from).unwrap_or(0));
        }
        let len = usd.buf.len();
        place(&mut img, base + 3, &usd.seal(at(3), len - 16));

        let mut iuvd = Desc::new(4, 512);
        iuvd.u32(16, 5)
            .at(20, &regid(b"*UDF LV Info", udf_suffix(revision)))
            .at(52, &charset())
            .at(116, &label128)
            .at(352, &impl_regid);
        place(&mut img, base + 4, &iuvd.seal(at(4), 496));

        let td = Desc::new(8, 512);
        place(&mut img, base + 5, &td.seal(at(5), 496));
    }

    // The logical volume integrity descriptor: open, the one the volume is
    // read with (a write-once disc never rewrites it).
    let used = 3u32;
    let mut lvid = Desc::new(9, 142);
    lvid.at(16, &time)
        .u64(40, 17) // the next unique ID
        .u32(72, 2)
        .u32(76, 46)
        .u32(80, part_len32.saturating_sub(used))
        .u32(84, u32::MAX)
        .u32(88, part_len32)
        .u32(92, u32::MAX)
        .at(96, &impl_regid)
        .u32(132, 1) // one folder: the root
        .u16(136, revision)
        .u16(138, revision)
        .u16(140, revision);
    place(&mut img, 128, &lvid.seal(128, 126));

    // The anchor.
    let mut avdp = Desc::new(2, 512);
    avdp.u32(16, 16 * SECTOR as u32)
        .u32(20, 96)
        .u32(24, 16 * SECTOR as u32)
        .u32(28, u32::try_from(reserve).unwrap_or(0));
    place(&mut img, 256, &avdp.seal(256, 496));

    // The file set descriptor (virtual block 0) and the root folder (1).
    let mut fsd = Desc::new(0x100, 512);
    fsd.at(16, &time)
        .u16(28, 3)
        .u16(30, 3)
        .u32(32, 1)
        .u32(36, 1)
        .at(48, &charset())
        .at(112, &label128)
        .at(240, &charset())
        .at(304, &label32)
        .at(336, &dstring_fixed(b"Copyright", 32))
        .at(368, &dstring_fixed(b"Abstract", 32))
        .at(400, &long_ad(SECTOR as u32, 1, 1))
        .at(416, &regid(b"*OSTA UDF Compliant", udf_suffix(revision)));
    // The domain suffix carries the revision and no flags.
    place(&mut img, part_start, &fsd.seal(0, 496));
    place(
        &mut img,
        part_start + 1,
        &efe(
            1,
            4,
            0x3CA5,
            1,
            0,
            &time,
            &root_parent_record(SECTOR as u32),
        ),
    );

    // The first VAT: the header, then virtual blocks 0 and 1.
    let mut vat = vec![0u8; 152];
    put(&mut vat, 0, &152u16.to_le_bytes());
    put(&mut vat, 4, &label128);
    put(&mut vat, 132, &u32::MAX.to_le_bytes());
    put(&mut vat, 140, &1u32.to_le_bytes());
    for at in [144usize, 146, 148] {
        put(&mut vat, at, &revision.to_le_bytes());
    }
    vat.extend_from_slice(&0u32.to_le_bytes());
    vat.extend_from_slice(&1u32.to_le_bytes());
    let vat_block = u32::try_from(end - 1 - part_start).unwrap_or(0);
    place(
        &mut img,
        end - 1,
        &efe(vat_block, 248, 0x7CA5, 0, 16, &time, &vat),
    );

    let bytes: Arc<[u8]> = Arc::from(img);
    let plan = AppendPlan {
        sector_size: SECTOR as u32,
        first_sector: 0,
        end_sector: end,
        // The flush before the commit is on a unit boundary: the file set
        // descriptor and the root are part of the commit, the VAT its last sector.
        commit_sector: (end - 1) / unit * unit,
        items: vec![PlanItem::Bytes {
            sector: 0,
            data: bytes.to_vec(),
        }],
    };
    plan.validate()?;
    Ok(BlankVolume {
        plan,
        write_unit: u32::try_from(unit).unwrap_or(1),
        partition_start: part_start,
        sectors: p.sectors,
        bytes,
    })
}

/// A fixed text as a dstring of `field` bytes (compression 8).
fn dstring_fixed(text: &[u8], field: usize) -> Vec<u8> {
    let mut out = vec![0u8; field];
    put(&mut out, 0, &[8]);
    put(&mut out, 1, text);
    if let Some(last) = out.last_mut() {
        *last = u8::try_from(text.len().saturating_add(1)).unwrap_or(0);
    }
    out
}
