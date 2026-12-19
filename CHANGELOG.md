# Changelog

## Unreleased

- `FileSystem::identity` (search-index key: `id` from the volume set and logical volume identifiers and the block size; `change` from the integrity descriptor's recording time, next unique ID and counts, and a VAT's length), `volume_uuid` (the volume set identifier's first 16 characters when they are hex digits, `Serial64`), `link_count` (the file entry's link count), `health` (write-protect flags, partition access types and the integrity descriptor, from the decisions the write mount makes) and `capabilities`, on the read and the write mount (Y5 M4). The read mount reads the integrity descriptor once at mount; one that cannot be read does not stop the volume being read, it is reported by `health`.
- **Changed:** a volume that is unclosed or damaged is refused for writing with `Error::ReadOnly` (it was `Error::Unsupported`), at `write_check` and at the first write: a volume another system left open, a damaged integrity descriptor or file entry, a bitmap or free-space finding, on in-place and write-once (VAT) volumes. Nothing is written to it.
- **Fixed:** a volume where two files share a block (and the space bitmap agrees) was accepted for writing, in place and on write-once discs, though `check_append` reported it. Removing or overwriting one of the two would have freed the other's blocks. Both mounts for writing now refuse it (`Error::ReadOnly`), and `check` reports it.
- Capabilities: what the reader and writer have been tried on (Windows, `mkudffs`, IMAPI2, `genisoimage` and kernel-written images); no code change to the reader.

## 26.1.1-a

- Licence: MPL-2.0. The releases up to 26.0.x were published under MIT OR Apache-2.0 and keep that licence; the version moves to 26.1.1-a so the new licence is on crates.io.

## Unreleased (Y4: the writers)

Writing, added to the reader. Nothing below changes what the reader accepts, except where noted.

- **In-place writer** (`mount_writable`) for rewritable and random-access media and images, UDF 1.02 to 2.60: space bitmaps and tables, file entries and extended file entries, file identifiers (8- and 16-bit names), the 2.50+ metadata partition (the mirror kept equal), unique IDs, the integrity descriptor set open while the volume is changed and closed after, replay of a volume left open by this writer. Create file, create folder, overwrite, rename and move, remove, copy within the volume. Our own `check` and the kernel's read-only mount agree on every image written.
- **Sparable partitions** (CD-RW, DVD-RW): written a whole packet at a time; the sparing tables are read and kept, a remapped packet is read from its spare.
- **Write-once volumes** (`mount_append`, VAT forms 1.50 and 2.00+): a change list (create, overwrite, rename and move, remove) becomes one `AppendPlan` that an image and a drive both consume, streamed in order with file data read once. The new VAT is the commit; a cut anywhere before it leaves the disc as it was and the reader opens the last whole VAT. `check_append` checks a write-once volume.
- **`AppendPlan` and the write unit**: `with_write_unit` puts the commit and the end of a plan on the medium's write unit (CD-R 1, DVD 16, BD 32), the VAT entry being the last sector. `AppendPlan::then` joins two plans.
- **`new_volume`**: lays out a new UDF volume for a blank CD-R, DVD-R or BD-R (the `mkudffs --media-type` layout, byte for byte but for times, volume set id and implementation identifiers; UDF 2.01 on CD-R and DVD-R, 2.50 on BD-R) as a plan from sector 0, ready to have the first change list appended with `then`. `BlankMedia::min_track` is a CD-R's 300-sector first track.
- **Unfinished discs**: a write-once disc whose volume is laid out but has no VAT yet (a first burn cut before its VAT) opens with `Error::Unsupported(UNFINISHED_DISC)`; `is_unfinished_disc` tells it. A VAT that exists but is not whole is still corrupt. So is one whose tag checksum or identifier bytes are damaged, when the last recorded sector still says "VAT file entry" (file type 248) at its own block number: only a sector with none of that is an unfinished disc.
- **No anchor**: blocks written and no UDF anchor volume descriptor pointer (a first burn cut before its anchor, or another format) is `Error::Corrupt` with `NO_ANCHOR`; `is_no_anchor` tells it, so a caller does not match on the message.
- **Reader**: the VAT is searched for backwards from the last recorded sector (`mount_recorded`), so a cut write opens at its last whole VAT; the sparing table's original location is the packet's first block in the partition (the first form read it as an absolute sector and was wrong).
- Fuzz targets `udf_write` and `udf_append`; seeds from `fuzz/make_seeds.py`.

Deleted name records are given back (a folder that must grow and holds enough of them is rewritten without them, crash-safe), and a write-once volume's unused virtual blocks are the first ones new files take. A folder whose entry has no room for another extent (each growth beside files with data is a new one) moves to one new run, crash-safe; an entry's descriptor room is its own header (file entry or extended entry) and extended attributes.

Not yet: other UDF revisions for new volumes than the `mkudffs` default per medium.

## 26.0.2-a

Crate metadata: the documentation link now points to https://disk-atlas.julianloy.com/docs and the homepage field is removed. No code changes.

## 26.0.1-a

- Initial release, extracted from Disk Atlas: UDF discs, partitions, entries, sparse files and the allocation map.
