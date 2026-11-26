# cubefs

Content-addressed filesystem via KPACK recipes.

`cubefs` provides building blocks for an immutable, content-addressed filesystem.
Metadata can be represented in 4096-byte B-tree pages and extents can refer to
[`kpack`](https://docs.rs/kpack) recipes. Its core reader does not allocate.
An experimental regular-file image store is available separately.

The core library supports `no_std` and depends only on `kpack`. The optional
`std` feature enables the Unix image store and command-line tool, which also
use `blake3` and `libc`.

## Install

```toml
[dependencies]
cubefs = "0.1.1"
```

```sh
cargo add cubefs
```

## Pages

`BTreeNode` is `#[repr(C, align(4096))]`. The header is 8 bytes, the payload is
4056 bytes, and the trailing 32 bytes are the page identity.

| Field | Meaning |
| --- | --- |
| `magic` | Layout tag. Tests use `BNOD`. |
| `version` | Layout version. |
| `level` | `0` is a leaf. |
| `entry_count` | Entries packed in `payload`. |
| `payload` | Serialized keys and values. |
| `blake3_hash` | Identity of the page. Not part of the hashed prefix. |

A directory entry in `payload` is little-endian: `hash: u64`, `name_len: u16`,
`name_len` bytes, `val_type: u8`, `val_data: [u8; 32]`. `BTreeIterator` yields
those fields as `BTreeEntry`. A short payload ends the iterator. `val_type` is
caller-defined (`0` inode, `1` directory, `2` inline data in the comments).

`Inode` is a 32-byte id plus a logical size. `Checkpoint` records a sequence, a
hardware timestamp, the metadata-root id, the data-graph root, and a 64-byte
signature.

## Extents

An `Extent` maps a logical range to a run of chunks:

| Field | Meaning |
| --- | --- |
| `file_off`, `len` | Range covered, in bytes. |
| `first_chunk_id` | 32-byte id of the first recipe. |
| `count` | Number of chunks in the run. |
| `last_len` | Used bytes in the last chunk. |

`KpackReader` finds the extent containing `offset`. Extent chunks have a maximum
logical size of 65536 bytes, and the final chunk size is `last_len`. The extent
length must equal `(count - 1) * 65536 + last_len`. Reads may cross extent
boundaries. `read_into_section` uses `first_chunk_id` and reports an error for
later chunks. For multi-chunk extents, use `read_into_section_indexed` and
provide a resolver from `(extent, index)` to each chunk ID.

## Recipe

A chunk buffer is a recipe, not raw file bytes:

1. `opcode: u8`, a `kpack::Opcode`
2. `param: u16` little-endian, widened to `u32`
3. the remaining bytes, the payload

The reader reconstructs whole chunks in a 65536-byte stack buffer before copying
the requested range. It supports self-contained Lit, Rle, Seed, Xor and Rs
recipes and rejects truncated recipes. Delta and Dict require a reference image
and are rejected rather than silently returning incorrect data. Lit and Rle
use a `u16` parameter and therefore cannot describe 65536 output bytes in a
single recipe. An out-of-range request returns an error, possibly after writing
part of the destination buffer.

```rust
use cubefs::{Extent, KpackReader};

let extents = [Extent {
    file_off: 0,
    len: 8,
    first_chunk_id: [0xAA; 32],
    count: 1,
    last_len: 8,
}];
let reader = KpackReader::new(&extents);

// opcode RLE, param 8, fill byte 0x20
let recipe = [0x02, 0x08, 0x00, 0x20];
let mut section = [0u8; 8];
let n = reader
    .read_into_section(0, &mut section, |_| Ok(recipe.as_slice()))
    .expect("extent");
assert_eq!(n, 8);
assert_eq!(section, [0x20; 8]);
```

## Experimental virtual image

The Unix-only `std` feature adds a content-addressed object store in a regular
file. It creates a new sparse image; it does not format block devices, mount a
filesystem, or integrate with KLM. The image is **experimental** and is not
ready for important data or physical disks.

```sh
cargo run --features std -- create ./memory.cube 1048576
cargo run --features std -- put ./memory.cube ./input-file
cargo run --features std -- check ./memory.cube
cargo run --features std -- get ./memory.cube <object-id> ./restored-file
```

Capacity is specified in bytes, must be at least 8192, and must be a multiple of
4096. Sparse capacity does not reserve physical disk space. `create` and `get`
refuse to overwrite existing paths; images and input
files must be regular files, not symbolic links or devices. The tool takes an
exclusive cooperative lock on each open image.

Objects are identified by their BLAKE3 hash and split into chunks of at most
65535 bytes. Identical chunks are stored once. Each chunk uses a self-contained
Kpack Lit or Rle recipe; object manifests retain the order of the chunks.
Chunk boundaries are fixed: an insertion can shift later chunks and reduce
deduplication, so the actual savings depend on the input.
Different object IDs remain distinct. The image is not encrypted, and hashes
detect corruption but do not authenticate data against an attacker.

Records are append-only and checksummed. A write is synced before publishing
its committed end offset in one of two checksummed commit slots, then synced
again. On open, only committed records are read and their contents, manifests,
and hashes are validated. Uncommitted trailing bytes are ignored. Invalid
metadata or a torn commit slot causes an explicit error; there is no repair
tool yet. The program currently reads input and restored objects into memory,
and checks all committed objects when opening the image. There is no deletion,
garbage collection, or automatic compaction. Keep an independent backup and
test restoration before relying on any storage.

Run `cargo test --all-features` for the image and core tests. Check the `no_std`
core with `cargo check --no-default-features --lib`.

## Copy on write

`Nucleator::insert_byte` inserts one byte into a 4096-byte page and shifts the
tail right. The byte that falls off the end is returned. `offset >= 4096`
returns `None`. The caller keeps both pages: the original is not modified.

## Documentation

API docs are on [docs.rs/cubefs](https://docs.rs/cubefs).

## License

[AGPL-3.0-or-later](LICENSE).
