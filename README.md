# atlas-udf

A read-only UDF (ECMA-167, OSTA UDF 1.02 to 2.60) reader for DVD, Blu-ray and disc images. It implements `atlas_fs_core::fs::FileSystem`, so a mounted volume lists folders, looks up names, reads
file content and reports its allocation through the same trait as the other `atlas-*` readers.

- Anchor volume descriptor pointer, volume descriptor sequences, sector sizes of 512, 2048 and 4096 bytes.
- Physical and metadata partitions (virtual and sparable ones are reported as unsupported), file entries and extended file entries, short and long allocation descriptors, data embedded in the entry, sparse files.
- Symbolic links, Unicode (dstring) names and timestamps.
- No `unsafe`. Every length, offset and count read from the disk is checked; damage is an error, not a panic.
The reader uses `atlas-iso9660` for its date arithmetic and `atlas-fs-core` for the shared types.

```rust,no_run
use std::sync::Arc;
use atlas_fs_core::fs::FileSystem;
use atlas_fs_core::io::block::BlockSource;
use atlas_fs_core::io::file::FileSource;

let source: Arc<dyn BlockSource> = Arc::new(FileSource::open("volume.img".as_ref())?);
let volume = atlas_udf::mount(source)?;
let mut dir = volume.read_dir(volume.root())?;
# Ok::<(), atlas_fs_core::error::Error>(())
```

The `test-util` feature exposes the test image builder and fuzz seed inputs; it is for tests of crates that use
this one and is not part of the stable API.

## Licence

Licensed under either of Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)) or MIT license
([LICENSE-MIT](LICENSE-MIT)) at your option.
