//! Experimental file-backed, content-addressed image storage.

mod versioning;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const HEADER_SIZE: u64 = 4096;
const RECORD_HEADER: usize = 48;
const RECORD_HASH: usize = 32;
const CHUNK_SIZE: usize = u16::MAX as usize;
const MAX_MANIFEST: usize = 16 * 1024 * 1024;
const IMAGE_MAGIC: &[u8; 8] = b"CUBEVOL1";
const RECORD_MAGIC: &[u8; 4] = b"CBR1";
const COMMIT_MAGIC: &[u8; 4] = b"CBC1";
const CHUNK: u8 = 1;
const OBJECT: u8 = 2;
const SNAPSHOT: u8 = 3;
const BRANCH_STATE: u8 = 4;

#[derive(Clone, Copy)]
struct Record {
    body_offset: u64,
    body_len: usize,
}

/// A locked regular-file image. Physical and symbolic-link targets are rejected.
pub struct Image {
    file: File,
    capacity: u64,
    tail: u64,
    generation: u64,
    chunks: BTreeMap<[u8; 32], Record>,
    objects: BTreeMap<[u8; 32], Record>,
    snapshots: BTreeMap<[u8; 32], Record>,
    branches: Option<awq::AwqState>,
    poisoned: bool,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn read_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().expect("fixed-size field"))
}

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("fixed-size field"))
}

fn image_header(capacity: u64) -> [u8; HEADER_SIZE as usize] {
    let mut header = [0; HEADER_SIZE as usize];
    header[..8].copy_from_slice(IMAGE_MAGIC);
    header[8..12].copy_from_slice(&1u32.to_le_bytes());
    header[16..24].copy_from_slice(&capacity.to_le_bytes());
    let digest = blake3::hash(&header[..32]);
    header[32..64].copy_from_slice(digest.as_bytes());
    header[64..128].copy_from_slice(&commit_slot(0, HEADER_SIZE));
    header[128..192].copy_from_slice(&commit_slot(0, HEADER_SIZE));
    header
}

fn commit_slot(generation: u64, tail: u64) -> [u8; 64] {
    let mut slot = [0; 64];
    slot[..4].copy_from_slice(COMMIT_MAGIC);
    slot[8..16].copy_from_slice(&generation.to_le_bytes());
    slot[16..24].copy_from_slice(&tail.to_le_bytes());
    let digest = blake3::hash(&slot[..32]);
    slot[32..].copy_from_slice(digest.as_bytes());
    slot
}

fn parse_commit(slot: &[u8], capacity: u64) -> io::Result<(u64, u64)> {
    let generation = read_u64(&slot[8..16]);
    let tail = read_u64(&slot[16..24]);
    if slot != commit_slot(generation, tail) || !(HEADER_SIZE..=capacity).contains(&tail) {
        return Err(invalid("Invalid commit slot"));
    }
    Ok((generation, tail))
}

fn open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    options
}

fn lock(file: &File) -> io::Result<()> {
    file.try_lock()
        .map_err(|error| io::Error::other(format!("Cannot lock image: {error}")))
}

fn recipe(chunk: &[u8]) -> Vec<u8> {
    let is_rle = chunk.iter().all(|byte| *byte == chunk[0]);
    let mut data = Vec::with_capacity(if is_rle { 4 } else { 3 + chunk.len() });
    data.push(if is_rle {
        kpack::Opcode::Rle as u8
    } else {
        kpack::Opcode::Lit as u8
    });
    data.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
    if is_rle {
        data.push(chunk[0]);
    } else {
        data.extend_from_slice(chunk);
    }
    data
}

fn decode_chunk(data: &[u8]) -> io::Result<Vec<u8>> {
    if data.len() < 3 {
        return Err(invalid("Truncated chunk recipe"));
    }
    let length = usize::from(u16::from_le_bytes([data[1], data[2]]));
    if length == 0 {
        return Err(invalid("Empty chunk"));
    }
    let opcode = kpack::Opcode::from_u8(data[0]).ok_or_else(|| invalid("Unknown chunk opcode"))?;
    let payload = &data[3..];
    match opcode {
        kpack::Opcode::Lit if payload.len() == length => {}
        kpack::Opcode::Rle if payload.len() == 1 => {}
        _ => return Err(invalid("Invalid or unsupported chunk recipe")),
    }
    let mut decoded = vec![0; length];
    kpack::execute(&opcode, length as u32, payload, &mut decoded, None);
    Ok(decoded)
}

fn manifest(data: &[u8]) -> io::Result<(u64, Vec<[u8; 32]>)> {
    if data.len() < 12 {
        return Err(invalid("Truncated object manifest"));
    }
    let length = read_u64(&data[..8]);
    let count = read_u32(&data[8..12]) as usize;
    let expected = count
        .checked_mul(32)
        .and_then(|n| n.checked_add(12))
        .ok_or_else(|| invalid("Manifest length overflow"))?;
    if data.len() != expected {
        return Err(invalid("Invalid object manifest length"));
    }
    let ids = data[12..].as_chunks::<32>().0.to_vec();
    Ok((length, ids))
}

impl Image {
    /// Create a new sparse image. Never overwrites an existing path.
    pub fn create(path: &Path, capacity: u64) -> io::Result<Self> {
        if capacity < HEADER_SIZE * 2 || !capacity.is_multiple_of(HEADER_SIZE) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Capacity must be at least 8192 bytes and a multiple of 4096",
            ));
        }
        let mut file = open_options().create_new(true).open(path)?;
        lock(&file)?;
        file.set_len(capacity)?;
        file.write_all(&image_header(capacity))?;
        file.sync_all()?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        File::open(parent)?.sync_all()?;
        Ok(Self {
            file,
            capacity,
            tail: HEADER_SIZE,
            generation: 0,
            chunks: BTreeMap::new(),
            objects: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            branches: None,
            poisoned: false,
        })
    }

    /// Open and verify an existing regular-file image.
    pub fn open(path: &Path) -> io::Result<Self> {
        if !std::fs::symlink_metadata(path)?.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Only regular files are supported",
            ));
        }
        let mut file = open_options().open(path)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Only regular files are supported",
            ));
        }
        lock(&file)?;
        let capacity = file.metadata()?.len();
        if capacity < HEADER_SIZE * 2 || !capacity.is_multiple_of(HEADER_SIZE) {
            return Err(invalid("Invalid image capacity"));
        }
        let mut header = [0; HEADER_SIZE as usize];
        file.read_exact(&mut header)?;
        if header[..64] != image_header(capacity)[..64]
            || header[192..].iter().any(|byte| *byte != 0)
        {
            return Err(invalid("Invalid image header or capacity"));
        }
        let first = parse_commit(&header[64..128], capacity)?;
        let second = parse_commit(&header[128..192], capacity)?;
        if first.0.abs_diff(second.0) > 1 || (first.0 == second.0 && first != second) {
            return Err(invalid("Inconsistent commit slots"));
        }
        if (first.0 > 0 && first.0 % 2 != 0)
            || (second.0 > 0 && second.0 % 2 != 1)
            || (first.0 > second.0 && first.1 < second.1)
            || (second.0 > first.0 && second.1 < first.1)
        {
            return Err(invalid("Invalid commit order"));
        }
        let (generation, tail) = if first.0 >= second.0 { first } else { second };
        let mut image = Self {
            file,
            capacity,
            tail,
            generation,
            chunks: BTreeMap::new(),
            objects: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            branches: None,
            poisoned: false,
        };
        image.scan()?;
        Ok(image)
    }

    fn body(&mut self, record: Record) -> io::Result<Vec<u8>> {
        let mut body = vec![0; record.body_len];
        self.file.seek(SeekFrom::Start(record.body_offset))?;
        self.file.read_exact(&mut body)?;
        Ok(body)
    }

    fn chunk(&mut self, id: &[u8; 32]) -> io::Result<Vec<u8>> {
        let record = *self
            .chunks
            .get(id)
            .ok_or_else(|| invalid("Missing object chunk"))?;
        let body = self.body(record)?;
        let decoded = decode_chunk(&body)?;
        if blake3::hash(&decoded).as_bytes() != id {
            return Err(invalid("Chunk content hash mismatch"));
        }
        Ok(decoded)
    }

    fn verify_object(&mut self, id: &[u8; 32], body: &[u8]) -> io::Result<()> {
        let (length, chunks) = manifest(body)?;
        let expected_count = length.div_ceil(CHUNK_SIZE as u64);
        if expected_count != chunks.len() as u64 {
            return Err(invalid("Object chunk count mismatch"));
        }
        let mut total = 0u64;
        let mut hasher = blake3::Hasher::new();
        for (index, chunk_id) in chunks.iter().enumerate() {
            let data = self.chunk(chunk_id)?;
            let expected = if index + 1 == chunks.len() {
                (length - total) as usize
            } else {
                CHUNK_SIZE
            };
            if data.len() != expected {
                return Err(invalid("Object chunk length mismatch"));
            }
            total += data.len() as u64;
            hasher.update(&data);
        }
        if total != length || hasher.finalize().as_bytes() != id {
            return Err(invalid("Object content hash mismatch"));
        }
        Ok(())
    }

    fn scan(&mut self) -> io::Result<()> {
        let mut pos = HEADER_SIZE;
        while pos < self.tail {
            let remaining = self.tail - pos;
            if remaining < RECORD_HEADER as u64 {
                return Err(invalid("Incomplete committed record header"));
            }
            self.file.seek(SeekFrom::Start(pos))?;
            let mut header = [0; RECORD_HEADER];
            self.file.read_exact(&mut header)?;
            if &header[..4] != RECORD_MAGIC || header[5..8] != [0; 3] {
                return Err(invalid("Invalid or incomplete record header"));
            }
            let kind = header[4];
            let length = usize::try_from(read_u64(&header[8..16]))
                .map_err(|_| invalid("Record too large"))?;
            if (kind == CHUNK && length > CHUNK_SIZE + 3)
                || (kind == OBJECT && length > MAX_MANIFEST)
                || (kind == SNAPSHOT && length > MAX_MANIFEST)
                || (kind == BRANCH_STATE && length > versioning::MAX_BRANCH_STATE)
                || !matches!(kind, CHUNK | OBJECT | SNAPSHOT | BRANCH_STATE)
            {
                return Err(invalid("Invalid record type or length"));
            }
            let end = pos
                .checked_add(RECORD_HEADER as u64)
                .and_then(|value| value.checked_add(length as u64))
                .and_then(|value| value.checked_add(RECORD_HASH as u64))
                .filter(|value| *value <= self.tail)
                .ok_or_else(|| invalid("Record exceeds committed image data"))?;
            let mut body = vec![0; length];
            self.file.read_exact(&mut body)?;
            let mut checksum = [0; RECORD_HASH];
            self.file.read_exact(&mut checksum)?;
            let mut hasher = blake3::Hasher::new();
            hasher.update(&header);
            hasher.update(&body);
            if hasher.finalize().as_bytes() != &checksum {
                return Err(invalid("Record checksum mismatch or incomplete write"));
            }
            let mut id = [0; 32];
            id.copy_from_slice(&header[16..48]);
            let record = Record {
                body_offset: pos + RECORD_HEADER as u64,
                body_len: length,
            };
            match kind {
                CHUNK => {
                    let data = decode_chunk(&body)?;
                    if blake3::hash(&data).as_bytes() != &id {
                        return Err(invalid("Chunk content hash mismatch"));
                    }
                    if self.chunks.contains_key(&id) && self.chunk(&id)? != data {
                        return Err(invalid("Conflicting chunk identity"));
                    }
                    self.chunks.insert(id, record);
                }
                OBJECT => {
                    self.verify_object(&id, &body)?;
                    self.objects.insert(id, record);
                }
                SNAPSHOT => {
                    self.validate_snapshot(&id, &body)?;
                    self.snapshots.insert(id, record);
                }
                BRANCH_STATE => {
                    if blake3::hash(&body).as_bytes() != &id {
                        return Err(invalid("Branch state hash mismatch"));
                    }
                    self.branches = Some(self.decode_branches(&body)?);
                }
                _ => unreachable!("record kind was validated"),
            }
            pos = end;
        }
        Ok(())
    }

    fn append(&mut self, kind: u8, id: &[u8; 32], body: &[u8]) -> io::Result<Record> {
        if self.poisoned {
            return Err(io::Error::other(
                "Image must be reopened after a write failure",
            ));
        }
        let end = self
            .tail
            .checked_add(RECORD_HEADER as u64)
            .and_then(|value| value.checked_add(body.len() as u64))
            .and_then(|value| value.checked_add(RECORD_HASH as u64))
            .filter(|value| *value <= self.capacity)
            .ok_or_else(|| io::Error::new(io::ErrorKind::StorageFull, "Image is full"))?;
        let mut header = [0; RECORD_HEADER];
        header[..4].copy_from_slice(RECORD_MAGIC);
        header[4] = kind;
        header[8..16].copy_from_slice(&(body.len() as u64).to_le_bytes());
        header[16..48].copy_from_slice(id);
        let mut hasher = blake3::Hasher::new();
        hasher.update(&header);
        hasher.update(body);
        let result = (|| {
            self.file.seek(SeekFrom::Start(self.tail))?;
            self.file.write_all(&header)?;
            self.file.write_all(body)?;
            self.file.write_all(hasher.finalize().as_bytes())
        })();
        if let Err(error) = result {
            self.poisoned = true;
            return Err(error);
        }
        let record = Record {
            body_offset: self.tail + RECORD_HEADER as u64,
            body_len: body.len(),
        };
        self.tail = end;
        Ok(record)
    }

    /// Store one object, sharing identical chunks. Its ID hashes its original bytes.
    pub fn put(&mut self, data: &[u8]) -> io::Result<[u8; 32]> {
        if self.poisoned {
            return Err(io::Error::other(
                "Image must be reopened after a write failure",
            ));
        }
        let id = *blake3::hash(data).as_bytes();
        if self.objects.contains_key(&id) {
            if self.get(&id)? != data {
                return Err(invalid("Conflicting object identity"));
            }
            return Ok(id);
        }
        let next_generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid("Commit generation exhausted"))?;
        let count = data.len().div_ceil(CHUNK_SIZE);
        let manifest_len = count
            .checked_mul(32)
            .and_then(|n| n.checked_add(12))
            .filter(|n| *n <= MAX_MANIFEST)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Object is too large"))?;
        let mut seen = BTreeSet::new();
        let mut needed = (RECORD_HEADER + RECORD_HASH + manifest_len) as u64;
        let mut ids = Vec::with_capacity(count);
        for chunk in data.chunks(CHUNK_SIZE) {
            let chunk_id = *blake3::hash(chunk).as_bytes();
            ids.push(chunk_id);
            if self.chunks.contains_key(&chunk_id) {
                if self.chunk(&chunk_id)? != chunk {
                    return Err(invalid("Conflicting chunk identity"));
                }
            } else if seen.insert(chunk_id) {
                needed = needed
                    .checked_add((RECORD_HEADER + RECORD_HASH + recipe(chunk).len()) as u64)
                    .ok_or_else(|| invalid("Object size overflow"))?;
            }
        }
        if needed > self.capacity - self.tail {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "Image is full"));
        }
        for (chunk, chunk_id) in data.chunks(CHUNK_SIZE).zip(&ids) {
            if !self.chunks.contains_key(chunk_id) {
                let record = self.append(CHUNK, chunk_id, &recipe(chunk))?;
                self.chunks.insert(*chunk_id, record);
            }
        }
        let mut body = Vec::with_capacity(manifest_len);
        body.extend_from_slice(&(data.len() as u64).to_le_bytes());
        body.extend_from_slice(&(count as u32).to_le_bytes());
        for chunk_id in ids {
            body.extend_from_slice(&chunk_id);
        }
        let record = self.append(OBJECT, &id, &body)?;
        self.commit(next_generation)?;
        self.objects.insert(id, record);
        Ok(id)
    }

    fn commit(&mut self, next_generation: u64) -> io::Result<()> {
        let result = (|| {
            self.file.sync_all()?;
            let slot_offset = 64 + (next_generation % 2) * 64;
            self.file.seek(SeekFrom::Start(slot_offset))?;
            self.file
                .write_all(&commit_slot(next_generation, self.tail))?;
            self.file.sync_all()
        })();
        if let Err(error) = result {
            self.poisoned = true;
            return Err(error);
        }
        self.generation = next_generation;
        Ok(())
    }

    /// Reconstruct and verify an object.
    pub fn get(&mut self, id: &[u8; 32]) -> io::Result<Vec<u8>> {
        let record = *self
            .objects
            .get(id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Object not found"))?;
        let body = self.body(record)?;
        self.verify_object(id, &body)?;
        let (length, chunks) = manifest(&body)?;
        let len =
            usize::try_from(length).map_err(|_| invalid("Object too large for this platform"))?;
        let mut data = Vec::with_capacity(len);
        for chunk_id in chunks {
            data.extend_from_slice(&self.chunk(&chunk_id)?);
        }
        Ok(data)
    }

    pub fn used_bytes(&self) -> u64 {
        self.tail
    }
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }
    pub fn object_count(&self) -> usize {
        self.objects.len()
    }
}
