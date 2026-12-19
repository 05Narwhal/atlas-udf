// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The volume's own account of itself (`health`, `identity`, `volume_uuid`, `link_count`) against
//! what the write mount then does: a verdict that says refused must be a refusal, and one that
//! says allowed must mount.

use std::sync::Arc;

use atlas_fs_core::error::Error;
use atlas_fs_core::fs::{
    FileSystem, FileSystemWrite, HealthFlag, NewTimes, VolumeHealth, VolumeUuid, WriteVerdict,
};
use atlas_fs_core::io::block::{MemSource, MemTarget};

use super::mount_writable;
use super::tests::{IMAGES, fixture, leave_damaged, refused};
use crate::test_image::{Entry, Opts, build};

fn read_mount(image: &[u8]) -> crate::Udf {
    crate::mount(Arc::new(MemSource::new(image.to_vec()))).expect("mount")
}

/// Rewrites every descriptor of kind `id` (the main and the reserve sequence both hold one) with
/// `change` and seals it again.
fn patch(image: &mut [u8], id: u16, change: impl Fn(&mut [u8])) -> usize {
    let mut found = 0;
    let mut at = 0usize;
    while at + 512 <= image.len().min(4 << 20) {
        let head = &image[at..at + 16];
        if u16::from_le_bytes([head[0], head[1]]) == id && crate::tag_checksum_ok(head) {
            let crc_len = usize::from(u16::from_le_bytes([image[at + 10], image[at + 11]]));
            let location = u32::from_le_bytes(image[at + 12..at + 16].try_into().unwrap());
            if at + 16 + crc_len <= image.len() && crc_len > 200 {
                change(&mut image[at..at + 16 + crc_len]);
                super::tag::seal_with(&mut image[at..at + 16 + crc_len], location, crc_len);
                found += 1;
            }
        }
        at += 512;
    }
    assert!(found > 0, "no descriptor {id}");
    found
}

fn write_mount(image: Vec<u8>) -> Result<super::UdfWrite, Error> {
    mount_writable(Arc::new(MemTarget::new(image)))
}

#[test]
fn a_clean_volume_is_allowed_and_mounts() {
    for name in IMAGES {
        let image = fixture(name);
        assert_eq!(read_mount(&image).health(), VolumeHealth::clean(), "{name}");
        let volume = write_mount(image).unwrap();
        assert_eq!(volume.health(), VolumeHealth::clean(), "{name}");
        assert!(!volume.write_check().unwrap(), "{name}");
    }
}

#[test]
fn a_volume_left_open_by_another_system_is_refused_as_unfinished() {
    for name in IMAGES {
        let (target, _) = leave_damaged(name, false);
        let health = read_mount(&target.snapshot()).health();
        assert_eq!(
            health.write,
            WriteVerdict::Refused(HealthFlag::Unfinished),
            "{name}: {health:?}"
        );
        assert_eq!(
            write_mount(target.snapshot()).unwrap().health(),
            health,
            "{name}: the write mount says the same"
        );
        // The write mount does what health said: `write_check` and a write are `ReadOnly`.
        refused(&target, name, "not closed properly");
    }
}

#[test]
fn a_volume_left_open_by_disk_atlas_is_allowed_after_its_replay() {
    for name in IMAGES {
        let (target, _) = leave_damaged(name, true);
        let health = read_mount(&target.snapshot()).health();
        assert_eq!(
            health,
            VolumeHealth::new(
                vec![HealthFlag::Unfinished],
                WriteVerdict::AllowedAfterReplay
            ),
            "{name}"
        );
        let volume = write_mount(target.snapshot()).unwrap();
        assert_eq!(volume.health(), health, "{name}");
        assert!(
            volume.write_check().unwrap(),
            "{name}: announces the repair"
        );
        volume
            .create_dir(volume.root(), "after", &NewTimes::default())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            volume.health(),
            VolumeHealth::clean(),
            "{name}: opened by this session"
        );
    }
}

#[test]
fn a_damaged_integrity_descriptor_is_refused_as_errors_recorded() {
    for name in IMAGES {
        let mut image = fixture(name);
        let at = {
            let volume = write_mount(image.clone()).unwrap();
            let at = volume.state().lvid.offset_for_test();
            usize::try_from(at).unwrap()
        };
        image[at + 4] ^= 0xFF;
        // The volume is still read; it says it is not to be written.
        let health = read_mount(&image).health();
        assert_eq!(
            health.write,
            WriteVerdict::Refused(HealthFlag::ErrorsRecorded),
            "{name}: {health:?}"
        );
        let Err(Error::ReadOnly { reason }) = write_mount(image).map(|_| ()) else {
            panic!("{name}: not refused as read-only");
        };
        assert!(reason.contains("integrity descriptor"), "{name}: {reason}");
    }
}

#[test]
fn write_protection_and_read_only_media_are_refused_as_a_feature_not_written() {
    let base = fixture("hd201-2048.img");
    type Case<'a> = (&'a str, u16, &'a dyn Fn(&mut [u8]), &'a str);
    let cases: [Case<'_>; 3] = [
        (
            "the write-protect flag",
            6,
            &|d| d[242] = 1,
            "write-protected",
        ),
        (
            "read-only media",
            5,
            &|d| d[184..188].copy_from_slice(&1u32.to_le_bytes()),
            "read-only media",
        ),
        (
            "write-once media",
            5,
            &|d| d[184..188].copy_from_slice(&2u32.to_le_bytes()),
            "write-once media",
        ),
    ];
    for (what, id, change, why) in cases {
        let mut image = base.clone();
        patch(&mut image, id, change);
        let health = read_mount(&image).health();
        assert_eq!(
            health.write,
            WriteVerdict::Refused(HealthFlag::ReadOnlyFeature),
            "{what}: {health:?}"
        );
        let Err(Error::ReadOnly { reason }) = write_mount(image).map(|_| ()) else {
            panic!("{what}: not refused as read-only");
        };
        assert!(reason.contains(why), "{what}: {reason}");
    }
}

#[test]
fn a_write_once_volume_has_no_verdict_and_the_in_place_writer_does_not_take_it() {
    let image = fixture("vat-cdr.img");
    let fs = read_mount(&image);
    assert_eq!(fs.health(), VolumeHealth::unknown());
    // Not a state of the volume: this writer does not build it.
    let error = write_mount(image).err().expect("not mounted");
    assert!(matches!(error, Error::Unsupported(_)), "{error:?}");
    assert!(fs.identity().is_some(), "a disc has an identity too");
}

#[test]
fn the_volume_set_identifier_is_the_uuid_when_it_starts_with_sixteen_hex_digits() {
    let base = fixture("hd201-2048.img");
    let stored = read_mount(&base);
    assert!(matches!(
        stored.volume_uuid(),
        Some(VolumeUuid::Serial64(_))
    ));

    let with_set = |text: &[u8]| {
        let mut image = base.clone();
        patch(&mut image, 1, |d| {
            // A dstring: compression 8, the characters, the length in the last byte.
            d[72..200].fill(0);
            d[72] = 8;
            d[73..73 + text.len()].copy_from_slice(text);
            d[199] = u8::try_from(text.len() + 1).unwrap();
        });
        image
    };
    let image = with_set(b"00112233445566ffLinuxUDF");
    let fs = read_mount(&image);
    assert_eq!(
        fs.volume_uuid(),
        Some(VolumeUuid::Serial64(0x0011_2233_4455_66ff))
    );
    assert_eq!(fs.volume_uuid().unwrap().to_string(), "00112233445566FF");
    assert_eq!(
        read_mount(&with_set(b"not hex at all, no")).volume_uuid(),
        None
    );
    assert_eq!(
        read_mount(&with_set(b"0011")).volume_uuid(),
        None,
        "too short"
    );
    // The write mount says what the read mount does.
    assert_eq!(
        write_mount(image).unwrap().volume_uuid(),
        Some(VolumeUuid::Serial64(0x0011_2233_4455_66ff))
    );
}

#[test]
fn the_capability_description_is_the_crates() {
    let image = fixture("hd201-2048.img");
    assert_eq!(read_mount(&image).capabilities().unwrap().id, "udf");
    assert_eq!(
        write_mount(image).unwrap().capabilities().unwrap().id,
        "udf"
    );
}

#[test]
fn a_file_entry_says_how_many_names_it_has() {
    let image = build(
        &[Entry::file("a.txt", b"hello"), Entry::dir("d", vec![])],
        &Opts::default(),
    );
    let fs = read_mount(&image);
    let file = fs.lookup(fs.root(), "a.txt").unwrap().unwrap();
    assert_eq!(fs.link_count(file).unwrap(), Some(1));
    let dir = fs.lookup(fs.root(), "d").unwrap().unwrap();
    assert!(fs.link_count(dir).unwrap().is_some());
    // A node that is not an entry is an error, not a count.
    assert!(fs.link_count(atlas_fs_core::fs::NodeId(7)).is_err());
}

#[test]
fn identity_names_the_volume_and_follows_its_content() {
    for name in IMAGES {
        let image = fixture(name);
        let first = read_mount(&image).identity().expect("an identity");
        assert_eq!(read_mount(&image).identity(), Some(first), "{name}: stable");

        // Mounting for writing and closing, with no change: nothing is written, nothing moves.
        let target = Arc::new(MemTarget::new(image.clone()));
        let volume = mount_writable(target.clone()).unwrap();
        assert_eq!(volume.identity(), Some(first), "{name}: mounted");
        volume.close().unwrap();
        assert_eq!(
            read_mount(&target.snapshot()).identity(),
            Some(first),
            "{name}: closed again"
        );

        // A change: the same volume, a different state, seen by both mounts.
        let volume = mount_writable(target.clone()).unwrap();
        volume
            .create_dir(volume.root(), "after", &NewTimes::default())
            .unwrap();
        let live = volume.identity().unwrap();
        volume.close().unwrap();
        let after = read_mount(&target.snapshot()).identity().unwrap();
        assert_eq!(live.id, first.id, "{name}");
        assert_eq!(after.id, first.id, "{name}");
        assert_ne!(live.change, first.change, "{name}: the change is seen live");
        assert_ne!(after.change, first.change, "{name}: and after the close");
    }
}

#[test]
fn another_volume_has_another_id() {
    let image = fixture("hd201-2048.img");
    let mut other = image.clone();
    patch(&mut other, 1, |d| d[100] ^= 0x55);
    assert_ne!(
        read_mount(&image).identity().unwrap().id,
        read_mount(&other).identity().unwrap().id
    );
}

#[test]
fn what_the_writer_does_not_build_has_no_verdict_and_the_mount_says_unsupported() {
    let base = fixture("hd201-2048.img");
    type Case<'a> = (&'a str, u16, &'a dyn Fn(&mut [u8]), &'a str);
    let cases: [Case<'_>; 3] = [
        (
            "a newer revision",
            6,
            &|d| d[240..242].copy_from_slice(&0x0300u16.to_le_bytes()),
            "newer than the 2.60",
        ),
        (
            "an unallocated space table",
            5,
            &|d| d[56..60].copy_from_slice(&8u32.to_le_bytes()),
            "unallocated space table",
        ),
        (
            "a freed-space structure",
            5,
            &|d| d[72..76].copy_from_slice(&8u32.to_le_bytes()),
            "freed-space",
        ),
    ];
    for (what, id, change, why) in cases {
        let mut image = base.clone();
        patch(&mut image, id, change);
        assert_eq!(
            read_mount(&image).health(),
            VolumeHealth::unknown(),
            "{what}"
        );
        let Err(Error::Unsupported(reason)) = write_mount(image).map(|_| ()) else {
            panic!("{what}: not refused as unsupported");
        };
        assert!(reason.contains(why), "{what}: {reason}");
    }
    // An integrity descriptor that wants a newer writer.
    let target = Arc::new(MemTarget::new(fixture("hd201-2048.img")));
    {
        let volume = mount_writable(target.clone()).unwrap();
        let mut state = volume.state();
        state.lvid.set_min_write_for_test(0x0300);
        state.lvid.write(&*target).unwrap();
    }
    assert_eq!(
        read_mount(&target.snapshot()).health(),
        VolumeHealth::unknown()
    );
    let Err(Error::Unsupported(reason)) = mount_writable(target).map(|_| ()) else {
        panic!("not refused as unsupported");
    };
    assert!(reason.contains("newer than the 2.60"), "{reason}");
}
