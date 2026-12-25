## Opening a disc or image

[`mount`] opens a UDF volume in any [`BlockSource`](atlas_fs_core::io::block::BlockSource): a disc image, a partition or a drive. It only reads.

```rust,no_run
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::fs::FileSystem;
use atlas_fs_core::io::file::FileSource;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let source = Arc::new(FileSource::open(Path::new("disc.img"))?);
let volume = atlas_udf::mount(source)?;
let info = volume.info();
println!("{}, {:?} bytes", info.name, info.total_bytes);
println!("uuid {:?}", volume.volume_uuid());
println!("writing: {:?}", volume.health());
# Ok(())
# }
```

### What opening does

- Finds the anchor volume descriptor pointer at sector 256 or near the end, trying sectors of 2048, 512 and 4096 bytes.
- Reads the volume descriptor sequence, and the reserve sequence when the main one is not usable.
- Builds the partition maps and reads the file set descriptor and the root folder.
- Verifies the tag of every descriptor (checksum, CRC and location) before using it.

### A write-once disc in a drive

On a write-once disc the newest state is found by searching back from the last recorded sector. [`mount`] takes the end of the source as that sector. For a drive, pass the last recorded sector from its track information to [`mount_recorded`].

A first burn that was cut before it was committed is not damage. The error says so, and [`is_unfinished_disc`] tells it apart. [`is_no_anchor`] tells a source with no UDF volume at all.

```rust,no_run
use std::sync::Arc;

use atlas_fs_core::io::block::BlockSource;

fn open(drive: Arc<dyn BlockSource>, last_recorded: u64) {
    match atlas_udf::mount_recorded(drive, last_recorded) {
        Ok(_volume) => println!("mounted"),
        Err(e) if atlas_udf::is_unfinished_disc(&e) => println!("an unfinished burn"),
        Err(e) if atlas_udf::is_no_anchor(&e) => println!("not UDF"),
        Err(e) => println!("{e}"),
    }
}
```

## Reading files and folders

A mounted volume implements [`FileSystem`](atlas_fs_core::fs::FileSystem). Folders are read in batches, and a file's content is a block source you read at any offset.

```rust,no_run
use atlas_fs_core::error::Result;
use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem, NodeKind, Stream};
use atlas_fs_core::io::block::BlockSource;

fn print_root(fs: &dyn FileSystem) -> Result<()> {
    let mut listing = fs.read_dir(fs.root())?;
    let mut batch = DirBatch::new();
    loop {
        batch.clear();
        let progress = listing.next_batch(&mut batch, 256)?;
        for entry in batch.iter() {
            println!("{} {:?}", entry.name, entry.size);
            if entry.kind == NodeKind::File {
                let content = fs.open(entry.node, Stream::Data)?;
                let mut head = vec![0; content.len().min(16) as usize];
                content.read_at(0, &mut head)?;
            }
        }
        if progress == DirProgress::Done {
            return Ok(());
        }
    }
}
```

| Question | Call |
|---|---|
| Find one name in a folder | `lookup` |
| Size, dates, owner, permissions, link target | `metadata` |
| Where a file's data lies | `extents` |
| Every entry of the volume, for an index | `scan` |
| How many names a file has | `link_count` |
| Volume name and size | `info`, `volume_uuid` |
| Has the disc changed since last time | `identity` |

- **Data** can sit in short or long allocation descriptors, or inside the file entry.
- **Sparse files** read as zeros in their holes.
- **Symbolic links** give their target in `metadata`.
- **Names** are decoded from OSTA compressed Unicode. A slash or NUL in a stored name shows as `_`. `lookup` takes an exact match first, then one that differs only in case.
- **Dates** are returned as UTC.
- Hidden files carry the hidden flag in listings.

Named streams and extended attributes are not read out.

### Identity

`identity` is a key for a saved search index. It comes from the integrity descriptor's recording time, next unique ID and counts, and on a write-once disc from its virtual allocation table. A system that changes a disc without recording it there is not noticed.

`volume_uuid` is the first 16 characters of the volume set identifier when they are hexadecimal digits.

## Partitions and media

UDF puts its blocks on a disc through partition maps. The reader handles all four.

| Partition | Used on | Read | Write |
|---|---|---|---|
| Physical | hard disks, images, mastered discs | yes | in place, where the access type allows |
| Metadata | UDF 2.50 and later | yes | in place |
| Sparable | CD-RW, DVD-RW | yes, through the sparing table | in place, a whole packet at a time |
| Virtual (VAT) | CD-R, DVD-R, BD-R | yes, through the virtual allocation table | appending only |

A **virtual allocation table** is read in both its forms, UDF 1.50 and 2.00 and later. The last whole table wins, so a disc cut while being written opens as it was before the cut.

A **sparing table** remaps bad packets. It is followed when reading and writing. The writer never adds a remap.

## UDF revisions

UDF has revisions 1.02 to 2.60. What works depends on what you do.

| Action | Revisions |
|---|---|
| Read | 1.02 to 2.60 |
| Write in place | 1.02 to 2.60 |
| Append to a write-once disc | volumes with a VAT: UDF 1.50 to 2.60 |
| Format a blank disc | 2.01 on CD-R and DVD-R, 2.50 on BD-R |

- In-place writing was tried on UDF 1.02 and 2.01 made by `mkudffs`, and 1.02 to 2.50 made by Windows `format`. **2.60 is accepted, but no rewritable 2.60 volume has been made to try it.**
- A volume that needs a newer revision than 2.60 is not written.
- You cannot choose the revision of a new volume. It is what `mkudffs` uses for the medium.
- There is no conversion between revisions.

## Writing in place

[`mount_writable`] takes a [`BlockTarget`](atlas_fs_core::io::block::BlockTarget) holding rewritable media or an image. It returns a [`UdfWrite`], which reads like a mounted volume and writes through [`FileSystemWrite`](atlas_fs_core::fs::FileSystemWrite). Mounting writes nothing.

```rust,no_run
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::fs::{FileSystem, FileSystemWrite, NewTimes};
use atlas_fs_core::io::file::FileTarget;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let target = Arc::new(FileTarget::open(Path::new("volume.img"))?);
let volume = atlas_udf::mount_writable(target)?;
if volume.write_check()? {
    println!("the first write will repair the volume");
}

let times = NewTimes::default();
let folder = volume.create_dir(volume.root(), "Reports", &times)?;
let text = b"Hello from atlas-udf\n";
volume.create_file(folder, "hello.txt", &mut &text[..], text.len() as u64, &times, &mut |_| {
    ControlFlow::Continue(())
})?;
volume.close()?;
# Ok(())
# }
```

### Check before you write

[`UdfWrite::write_check`] walks the whole tree and writes nothing. `Ok(false)` means the volume can be written, `Ok(true)` that the first write will repair it first, and an error says why it cannot be written. The first write runs the same check.

### When changes reach the disc

Each operation is complete when it returns: the volume is marked open, changed in an order a power cut leaves recoverable, and marked closed again. Blocks are marked used before anything refers to them, and freed after the last reference is gone.

A volume **this crate** left open, for example by a power cut, is replayed by the next write: unreferenced blocks are freed and counts are put right. Until then a read shows what the cut left. A cut during a rename or move can leave both names; the replay keeps one.

### What is refused

At mounting:

- write-once media and virtual partitions (see appending);
- read-only media and write-protected volumes, which includes mastered discs;
- ICB strategy 4096, or a revision above 2.60;
- a partition with no space bitmap, or with a free-space table;
- a metadata mirror that holds its own copy;
- a damaged integrity descriptor.

At [`UdfWrite::write_check`] and the first write:

- a volume another system left open;
- a damaged or inconsistent volume;
- a volume where any item has extended attributes or streams stored in blocks of their own.

A state of the volume is [`Error::ReadOnly`](atlas_fs_core::error::Error::ReadOnly), and the disk check of the system that wrote it puts it right. What the writer does not build is `Unsupported`. Nothing is repaired on a volume another system left open.

A volume formatted by Windows with a metadata partition has a fixed size for it. When it is full, the error says so; it is not grown.

## Changing files and folders

| Operation | In place | Appending |
|---|---|---|
| New folder | `create_dir` | [`UdfAppend::create_dir`] |
| New file | `create_file` | [`UdfAppend::create_file`] |
| Replace a file's content | `overwrite` | [`UdfAppend::overwrite`] |
| Rename and move | `rename` | [`UdfAppend::rename`] |
| Remove | `remove`, `remove_name` | [`UdfAppend::remove`] |
| Check a name first | `check_name` | |

- A folder must be empty to be removed.
- A file with several names cannot be renamed. In place, delete one of its names with `remove_name`.
- Names are at most 255 bytes as stored, with no slash and no control characters.
- In place, dates are set when a file or folder is created or overwritten. There is no call to change them later.
- Hard links, symbolic links, attributes and sparse files cannot be created.

## Appending to write-once discs

Nothing on a CD-R, DVD-R or BD-R can change in place. [`mount_append`] opens the volume for a list of changes, and [`UdfAppend::plan`] turns the list into one [`AppendPlan`]: the exact sectors to write, in order, from the disc's next writable address. Its last sectors are a new virtual allocation table. That is the commit.

```rust,no_run
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::fs::{FileSystem, NewTimes};
use atlas_fs_core::io::block::{BlockSource, MemSource};
use atlas_fs_core::io::file::{FileSource, FileTarget};

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let source = Arc::new(FileSource::open(Path::new("disc.img"))?);
let recorded = source.len() / 2048;
let capacity = 2_295_104; // usable sectors of the disc
let mut disc = atlas_udf::mount_append(source, recorded - 1, recorded, capacity)?
    .with_write_unit(16); // a DVD writes 16 sectors at a time

let root = disc.volume().root();
let data = Arc::new(MemSource::new(b"Hello\n".to_vec()));
let len = data.len();
disc.create_file(root, "hello.txt", data, len, &NewTimes::default())?;

let plan = disc.plan()?;
plan.write_image(&FileTarget::open(Path::new("disc.img"))?)?;
# Ok(())
# }
```

A file's data is read from its source once, when the plan is written. Nothing is staged.

For an image, [`AppendPlan::write_image`] writes the plan and ends the file at its new table. For a drive, [`AppendPlan::stream`] hands out the sectors in order:

```rust,no_run
use atlas_fs_core::error::Result;
use atlas_udf::AppendPlan;

fn burn(plan: &AppendPlan, mut write: impl FnMut(u64, &[u8], bool) -> Result<()>) -> Result<()> {
    plan.stream(32, &mut |chunk| {
        // Flush the drive's cache before the first chunk with `commit` set.
        write(chunk.sector, chunk.data, chunk.commit)
    })
}
```

This crate does not drive a burner. Your program writes the sectors.

Removed and replaced data stays on the disc and keeps using space. A cut before the commit leaves the disc as it was. A UDF 1.50 table on a volume with extended file entries is refused.

## Formatting a blank disc

[`new_volume`] lays out a new UDF volume for a blank write-once disc, the way `mkudffs` does. It writes nothing itself. It returns a [`BlankVolume`] with the plan, which you can extend with files so that the first burn is one stream.

| [`BlankMedia`] | UDF | Write unit |
|---|---|---|
| `CdR` | 2.01 | 1 sector |
| `DvdR` (and DVD+R) | 2.01 | 16 sectors |
| `BdR` | 2.50 | 32 sectors |

```rust,no_run
use std::path::Path;

use atlas_fs_core::fs::{FileSystem, NewTimes};
use atlas_fs_core::io::file::FileTarget;
use atlas_udf::{BlankMedia, NewVolume};

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let spec = NewVolume::new(BlankMedia::DvdR, "Photos", 2_295_104);
let blank = atlas_udf::new_volume(&spec)?;

let mut files = blank.open()?;
let root = files.volume().root();
files.create_dir(root, "2026", &NewTimes::default())?;
let plan = blank.plan.clone().then(files.plan()?)?;

// An existing, empty file.
plan.write_image(&FileTarget::open(Path::new("new-disc.img"))?)?;
# Ok(())
# }
```

A burn cut before the first table leaves a disc that opens as unfinished.

There is **no formatting of rewritable media, hard disks or plain images** for in-place writing. Format those with `mkudffs` or Windows `format`.

## Checking a volume

For rewritable media, a writable volume has a `check` call. It walks the tree and compares it with the space bitmaps and counts. It writes nothing.

```rust,no_run
use atlas_fs_core::error::Result;
use atlas_fs_core::fs::FileSystemWrite;

fn check(volume: &atlas_udf::UdfWrite) -> Result<()> {
    let report = volume.check()?;
    for problem in &report.problems {
        println!("{:?}: {}", problem.kind, problem.message);
    }
    println!("clean: {}", report.is_clean());
    Ok(())
}
```

For a write-once disc, [`check_append`] takes the source and its last recorded sector. It checks the tree, the virtual allocation table, the counts and the unique IDs.

Neither repairs anything.

## Safety and limits

- **No `unsafe`.** The crate forbids it.
- **On-disk bytes are hostile.** Every length, offset and count read from a disc is checked before use. Damage is an error, never a panic.
- **Bounds.** A folder up to 256 MiB is listed ([`MAX_DIR_BYTES`]). A file has at most 1,000,000 extents. A virtual allocation table is at most 64 MiB.
- **Read** was tried on volumes formatted by Windows and `mkudffs`, and on discs mastered by Windows' IMAPI2 and `genisoimage`. No disc written by macOS has been tried.
- **In-place writing** is checked with the Linux kernel, `udfinfo` and Windows `chkdsk`.
- **Write-once appending and formatting** are tested on images and an emulated drive. **No real disc or burner has been tried.**
- Free space is not reported by `info`.
- **Fuzzed.** `fuzz/` holds `cargo-fuzz` targets.

[`CAPABILITIES`] is the same information as data: each feature, read and write, and how it is known.
