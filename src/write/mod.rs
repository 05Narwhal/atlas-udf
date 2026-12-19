// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Writing UDF 1.02 to 2.60 on rewritable and random-access media and images
//! (sparable partitions, CD-RW and DVD-RW, are written a whole packet at a
//! time; write-once VAT partitions are refused here)
//!
//! The volume is changed in place, in an order a power cut leaves recoverable:
//!
//! - Before anything else is written the logical volume integrity descriptor
//!   is set **open** and stamped with Disk Atlas's implementation identifier,
//!   and flushed. [`mount_writable`] on a volume left open with that stamp
//!   **replays**: it walks the tree, counts every reference, frees the blocks
//!   nothing refers to, puts link counts, the file and folder counts and the
//!   unique ID right, and closes the volume. A volume left open by any other
//!   implementation is refused: its writer's own check has to run first.
//! - Blocks are marked used in the space bitmap before a structure refers to
//!   them, and freed after the last reference is gone, so a cut leaves only
//!   blocks nothing refers to (a leftover the replay frees), never a reference
//!   to a free block.
//! - A descriptor is rewritten in whole sectors, one write per sector, and
//!   only where all the bytes its CRC covers lie in one sector; larger ones
//!   are switched with a single sector (see the design notes).

// The allocation, folder and file operations that use the rest of these come
// next (unit X4, later sessions).
#![allow(dead_code)]

mod bitmap;
mod mount;
mod new_volume;
mod ops;
mod packet;
mod plan;
mod scan;
mod tag;
mod vat;

pub(crate) use mount::{Lvid, LvidState, metadata_maps};

pub use mount::{UdfWrite, mount_writable};
pub use new_volume::{BlankMedia, BlankVolume, NewVolume, new_volume};
pub use plan::{AppendPlan, Chunk, PlanItem};
pub use vat::{UdfAppend, check_append, mount_append};

#[cfg(test)]
mod health_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_new_volume;
#[cfg(test)]
mod tests_ops;
#[cfg(test)]
mod tests_outside;
#[cfg(test)]
mod tests_sparable;
#[cfg(test)]
mod tests_vat;
#[cfg(test)]
mod tests_vat_check;
#[cfg(test)]
mod tests_vat_ops;
