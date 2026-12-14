// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Descriptor tags: sealing a descriptor's checksum, CRC and location.

use crate::crc16;

/// Starts a descriptor: the identifier and version in the tag, serial 0.
pub(super) fn begin(buf: &mut [u8], id: u16, version: u16) {
    if let Some(head) = buf.get_mut(..16) {
        head.fill(0);
        put(head, 0, &id.to_le_bytes());
        put(head, 2, &version.to_le_bytes());
    }
}

fn put(buf: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(dest) = buf.get_mut(at..at.saturating_add(bytes.len())) {
        dest.copy_from_slice(bytes);
    }
}

/// Seals the descriptor in `buf` (all of it): CRC length and CRC over
/// everything after the tag, the location, and the tag checksum.
pub(super) fn seal(buf: &mut [u8], location: u32) {
    if buf.len() < 16 {
        return;
    }
    let crc_len = u16::try_from(buf.len().saturating_sub(16)).unwrap_or(u16::MAX);
    seal_with(buf, location, usize::from(crc_len));
}

/// As [`seal`], with the CRC over `crc_len` bytes after the tag (a space
/// bitmap descriptor covers only its 8 header bytes).
pub(super) fn seal_with(buf: &mut [u8], location: u32, crc_len: usize) {
    let Some(end) = 16usize.checked_add(crc_len) else {
        return;
    };
    let Some(body) = buf.get(16..end) else {
        return;
    };
    let crc = crc16(body).to_le_bytes();
    let len = u16::try_from(crc_len).unwrap_or(u16::MAX).to_le_bytes();
    if let Some(head) = buf.get_mut(..16) {
        put(head, 8, &crc);
        put(head, 10, &len);
        put(head, 12, &location.to_le_bytes());
        put(head, 4, &[0, 0]);
        let sum = head.iter().fold(0u8, |acc, b| acc.wrapping_add(*b));
        put(head, 4, &[sum]);
    }
}
