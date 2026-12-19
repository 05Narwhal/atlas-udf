// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The check of a write-once volume (`check_append`): clean on every
//! write-once image (the foreign ones are the control: a rule that rejects
//! a disc another system made is wrong), clean after the append writer and
//! after every crash cut of it, and failing on hand-made damage.

use std::sync::Arc;

use atlas_fs_core::fs::NewTimes;
use atlas_fs_core::io::block::{BlockTarget, MemSource, MemTarget};
use atlas_fs_core::testkit::ops::{Data, Op, Step};
use atlas_fs_core::testkit::{CutMode, ops};

use super::tests_vat::{DataSource, IMAGES, disc};
use super::{check_append, mount_append, tag};
use crate::mount_recorded;

fn d(len: u64, seed: u64) -> Data {
    Data { len, seed }
}

fn messages(bytes: &[u8], last: u64) -> Vec<String> {
    let report = check_append(Arc::new(MemSource::new(bytes.to_vec())), last).unwrap();
    report
        .problems
        .iter()
        .map(|p| format!("{:?}: {}", p.kind, p.message))
        .collect()
}

/// One change list: a folder with files in it, files in the root.
fn change(target: &Arc<MemTarget>, last: u64, end: u64) -> super::AppendPlan {
    let mut a = mount_append(target.clone(), last, last + 1, end).unwrap();
    let root = a.volume().root();
    let times = NewTimes::default();
    let sub = a.create_dir(root, "atlas", &times).unwrap();
    for (parent, name, data) in [
        (sub, "one.txt", d(3000, 1)),
        (sub, "mid.bin", d(300_000, 2)),
        (root, "tiny", d(100, 3)),
        (root, "empty", d(0, 4)),
    ] {
        a.create_file(parent, name, Arc::new(DataSource(data)), data.len, &times)
            .unwrap();
    }
    a.plan().unwrap()
}

fn steps() -> Vec<Step> {
    vec![
        Step::Folder("atlas".into()),
        Step::Create("atlas/one.txt".into(), d(3000, 1)),
        Step::Create("atlas/mid.bin".into(), d(300_000, 2)),
        Step::Create("tiny".into(), d(100, 3)),
        Step::Create("empty".into(), d(0, 4)),
    ]
}

/// The control: every write-once image the kernel and `mkudffs` made is
/// clean, as is each after one and after two change lists of ours.
#[test]
fn foreign_write_once_images_and_ours_are_clean() {
    for image in IMAGES {
        let (bytes, last) = disc(image);
        let found = messages(&bytes, last);
        assert!(found.is_empty(), "{image}: {found:?}");
        let end = bytes.len() as u64 / 2048;
        let target = Arc::new(MemTarget::new(bytes));
        let plan = change(&target, last, end);
        plan.write_to(&*target).unwrap();
        let found = messages(&target.snapshot(), plan.end_sector - 1);
        assert!(found.is_empty(), "{image} after one: {found:?}");
        let mut a =
            mount_append(target.clone(), plan.end_sector - 1, plan.end_sector, end).unwrap();
        let root = a.volume().root();
        let atlas = a.volume().lookup(root, "atlas").unwrap().unwrap();
        let times = NewTimes::default();
        a.create_file(atlas, "two", Arc::new(DataSource(d(9000, 9))), 9000, &times)
            .unwrap();
        a.create_dir(root, "later", &times).unwrap();
        let plan2 = a.plan().unwrap();
        plan2.write_to(&*target).unwrap();
        let found = messages(&target.snapshot(), plan2.end_sector - 1);
        assert!(found.is_empty(), "{image} after two: {found:?}");
    }
}

use atlas_fs_core::fs::FileSystem;

/// The VAT's table in the entry at `sector`, for hand-made damage: calls `f`
/// with the table's bytes and reseals the entry.
fn patch_vat(bytes: &mut [u8], sector: u64, _part_start: u64, f: impl FnOnce(&mut [u8])) {
    let at = usize::try_from(sector * 2048).unwrap();
    let entry = &mut bytes[at..at + 2048];
    let ident = u16::from_le_bytes([entry[0], entry[1]]);
    let (head, ea_at, l_ad_at) = if ident == 266 {
        (216usize, 208usize, 212usize)
    } else {
        (176, 168, 172)
    };
    let ea = u32::from_le_bytes(entry[ea_at..ea_at + 4].try_into().unwrap()) as usize;
    let l_ad = u32::from_le_bytes(entry[l_ad_at..l_ad_at + 4].try_into().unwrap()) as usize;
    let start = head + ea;
    f(&mut entry[start..start + l_ad]);
    let location = u32::from_le_bytes(entry[12..16].try_into().unwrap());
    tag::seal(&mut entry[..start + l_ad], location);
}

/// A folder of 300 names on a disc: its records fill eight virtual blocks
/// (numbers 303 to 310: the root is 1, the folder 2, the files 3 to 302), the
/// ones the damage below is done to. Returns the image, the VAT entry's
/// sector and the partition's first sector.
fn written() -> (Vec<u8>, u64, u64) {
    let (bytes, last) = disc("cdr.img");
    let end = bytes.len() as u64 / 2048;
    let target = Arc::new(MemTarget::new(bytes));
    let (plan, _) = super::tests_vat::many_plan(&target, last, end, 300);
    plan.write_to(&*target).unwrap();
    // 257: where mkudffs puts the cdr partition.
    (target.snapshot(), plan.end_sector - 1, 257)
}

/// Hand-made damage fails the check, each in the way it says.
#[test]
fn damaged_write_once_volumes_fail() {
    let (good, last, part_start) = written();
    assert!(
        messages(&good, last).is_empty(),
        "{:?}",
        messages(&good, last)
    );
    let at = |v: usize| 152 + 4 * v;
    let expect = |label: &str, bytes: &[u8], what: &str| {
        let found = messages(bytes, last);
        assert!(
            found.iter().any(|m| m.contains(what)),
            "{label}: {found:?} lacks {what:?}"
        );
    };
    // Two virtual blocks of the folder on one physical block.
    let mut twice = good.clone();
    patch_vat(&mut twice, last, part_start, |t| {
        let first = t[at(303)..at(303) + 4].to_vec();
        t[at(304)..at(304) + 4].copy_from_slice(&first);
    });
    expect("twice", &twice, "used twice");
    // A live block mapped past the VAT's own entry.
    let mut past = good.clone();
    patch_vat(&mut past, last, part_start, |t| {
        let p = u32::try_from(last - part_start + 5).unwrap();
        t[at(305)..at(305) + 4].copy_from_slice(&p.to_le_bytes());
    });
    expect("past", &past, "past the VAT's entry");
    // An entry outside the partition.
    let mut outside = good.clone();
    patch_vat(&mut outside, last, part_start, |t| {
        t[at(306)..at(306) + 4].copy_from_slice(&0x00FF_FFF0u32.to_le_bytes());
    });
    expect("outside", &outside, "outside the partition");
    // A live block unmapped.
    let mut unmapped = good.clone();
    patch_vat(&mut unmapped, last, part_start, |t| {
        t[at(307)..at(307) + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    });
    expect("unmapped", &unmapped, "in use but not mapped");
    // The header's counts.
    let mut counts = good.clone();
    patch_vat(&mut counts, last, part_start, |t| {
        let files = u32::from_le_bytes(t[136..140].try_into().unwrap()) + 1;
        t[136..140].copy_from_slice(&files.to_le_bytes());
    });
    expect("counts", &counts, "the VAT counts");
}

/// What a cut leaves: the old tree or the new one in full, our check clean
/// either way, the disc opening at the old or the new VAT.
fn judge(bytes: &[u8], first: u64, expected: &[Step], ignore: &[String]) -> Result<(), String> {
    // The last recorded sector: the last one with anything in it.
    let ss = 2048usize;
    let mut last = first - 1;
    for s in (first..(bytes.len() / ss) as u64).rev() {
        let at = usize::try_from(s).unwrap() * ss;
        if bytes[at..at + ss].iter().any(|&b| b != 0) {
            last = s;
            break;
        }
    }
    let udf = mount_recorded(Arc::new(MemSource::new(bytes.to_vec())), last)
        .map_err(|e| format!("mount: {e}"))?;
    let old = Op {
        name: "old",
        setup: vec![],
        steps: vec![],
        heavy: false,
    };
    let new = Op {
        name: "new",
        setup: vec![],
        steps: expected.to_vec(),
        heavy: false,
    };
    let is_old = ops::verify(&udf, &old.after(), true, ignore).is_empty();
    let is_new = ops::verify(&udf, &new.after(), true, ignore).is_empty();
    if !is_old && !is_new {
        return Err("the tree is neither the old nor the new one".into());
    }
    let found = messages(bytes, last);
    if !found.is_empty() {
        return Err(format!("check: {found:?}"));
    }
    if is_new && last < first {
        return Err("the new tree without the plan".into());
    }
    Ok(())
}

/// A power cut at every write of a change list, all three ways a device can
/// fail: the disc opens at the old VAT or the new one, never between, and
/// our check is clean on either.
#[test]
fn every_cut_of_a_change_list_leaves_a_whole_disc() {
    for image in [
        "cdr.img",
        "vat-dvdr.img",
        "vat-bdr-2.60.img",
        "vat-cdr-1.50.img",
    ] {
        let (bytes, last) = disc(image);
        let end = bytes.len() as u64 / 2048;
        let want = steps();
        let ignore = {
            let udf = mount_recorded(Arc::new(MemSource::new(bytes.clone())), last).unwrap();
            ops::top_names(&udf).unwrap()
        };
        for mode in [CutMode::Fail, CutMode::DropSilently, CutMode::TearSector] {
            let result = atlas_fs_core::testkit::run_crash_cuts(
                mode,
                &mut || bytes.clone(),
                &mut |target: Arc<dyn BlockTarget>| {
                    let plan = {
                        let mut a = mount_append(target.clone(), last, last + 1, end)?;
                        let root = a.volume().root();
                        let times = NewTimes::default();
                        let sub = a.create_dir(root, "atlas", &times)?;
                        for (parent, name, data) in [
                            (sub, "one.txt", d(3000, 1)),
                            (sub, "mid.bin", d(300_000, 2)),
                            (root, "tiny", d(100, 3)),
                            (root, "empty", d(0, 4)),
                        ] {
                            a.create_file(
                                parent,
                                name,
                                Arc::new(DataSource(data)),
                                data.len,
                                &times,
                            )?;
                        }
                        a.plan()?
                    };
                    plan.write_to(&*target)
                },
                &mut |after, image_bytes: &[u8]| {
                    judge(image_bytes, last + 1, &want, &ignore)
                        .map_err(|e| format!("{e} (after {after} writes)"))
                },
            )
            .unwrap();
            assert!(
                result.is_clean(),
                "{image} / {mode:?}: {result} ({} writes)",
                result.writes
            );
            assert!(result.writes > 3, "{image}: the cuts looked at nothing");
        }
    }
}

/// The judge is not vacuous: the whole plan against a list that lacks one
/// of its files is neither the old tree nor the new one, and a disc that is
/// not the old one is not "old" either.
#[test]
fn the_judge_tells_old_from_new_and_from_neither() {
    let (bytes, last) = disc("cdr.img");
    let end = bytes.len() as u64 / 2048;
    let ignore = {
        let udf = mount_recorded(Arc::new(MemSource::new(bytes.clone())), last).unwrap();
        ops::top_names(&udf).unwrap()
    };
    let target = Arc::new(MemTarget::new(bytes.clone()));
    let plan = change(&target, last, end);
    let before = bytes.clone();
    plan.write_to(&*target).unwrap();
    let whole = target.snapshot();
    let want = steps();
    judge(&before, last + 1, &want, &ignore).unwrap();
    judge(&whole, last + 1, &want, &ignore).unwrap();
    let mut short = want.clone();
    short.pop();
    assert!(judge(&whole, last + 1, &short, &ignore).is_err());
    let mut other = want;
    other.push(Step::Create("extra".into(), d(10, 99)));
    assert!(judge(&whole, last + 1, &other, &ignore).is_err());
}

/// Two files over the same data blocks (a cursor mistake in a plan) fail
/// the check.
#[test]
fn two_files_on_one_data_block_fail() {
    let (good, last, part_start) = written();
    // Files 3 and 4 (virtual 6 and 7) hold 2100 and 2800 bytes: data blocks.
    let table_at = |bytes: &[u8], v: usize| -> u64 {
        let at = usize::try_from(last * 2048).unwrap();
        let entry = &bytes[at..at + 2048];
        let head = if u16::from_le_bytes([entry[0], entry[1]]) == 266 {
            216
        } else {
            176
        };
        let i = head + 152 + 4 * v;
        u64::from(u32::from_le_bytes(entry[i..i + 4].try_into().unwrap())) + part_start
    };
    let (s6, s7) = (table_at(&good, 6), table_at(&good, 7));
    let area_of = |bytes: &[u8], sector: u64| -> [u8; 4] {
        let at = usize::try_from(sector * 2048).unwrap();
        let entry = &bytes[at..at + 2048];
        let head = if u16::from_le_bytes([entry[0], entry[1]]) == 266 {
            216
        } else {
            176
        };
        entry[head + 4..head + 8].try_into().unwrap()
    };
    let first_block = area_of(&good, s6);
    let mut bad = good.clone();
    patch_vat(&mut bad, s7, part_start, |area| {
        area[4..8].copy_from_slice(&first_block);
    });
    let found = messages(&bad, last);
    assert!(
        found.iter().any(|m| m.contains("belongs to two files")),
        "{found:?}"
    );
    // A damaged disc is not appended to: the state forbids it, not the format.
    let end = bad.len() as u64 / 2048;
    let result = mount_append(Arc::new(MemSource::new(bad)), last, last + 1, end).map(|_| ());
    let Err(atlas_fs_core::error::Error::ReadOnly { reason }) = result else {
        panic!("not refused as read-only: {result:?}");
    };
    assert!(reason.contains("damaged"), "{reason}");
}
