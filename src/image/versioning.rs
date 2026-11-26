use super::{
    BRANCH_STATE, Image, MAX_MANIFEST, RECORD_HASH, RECORD_HEADER, SNAPSHOT, invalid, read_u64,
};
use awq::{AwqState, Branch, BranchType, MAX_BRANCHES};
use noun::Noun;
use std::io;

const SNAPSHOT_MAGIC: &[u8; 4] = b"CBS1";
const BRANCH_MAGIC: &[u8; 4] = b"CBA1";
pub(super) const MAX_BRANCH_STATE: usize = 6 + MAX_BRANCHES * 65;

fn input_error(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn noun(id: &[u8; 32]) -> Noun {
    Noun::from_bytes(id).expect("a 32-byte identifier is a valid Noun")
}

fn encode_branches(state: &AwqState) -> Vec<u8> {
    let mut body = Vec::with_capacity(MAX_BRANCH_STATE);
    body.extend_from_slice(BRANCH_MAGIC);
    body.push(state.branches.len() as u8);
    body.push(state.active_main_index as u8);
    for branch in &state.branches {
        let tag = match branch.branch_type {
            BranchType::Main => 0,
            BranchType::Ephemeral { .. } => 1,
            BranchType::Deployment { .. } => 2,
        };
        body.push(tag);
        body.extend_from_slice(branch.root.as_bytes());
        match &branch.branch_type {
            BranchType::Main => {}
            BranchType::Ephemeral {
                expiration_timestamp,
            } => body.extend_from_slice(&expiration_timestamp.to_le_bytes()),
            BranchType::Deployment { target_noun } => {
                body.extend_from_slice(target_noun.as_bytes());
            }
        }
    }
    body
}

impl Image {
    fn snapshot_body(&self) -> io::Result<Vec<u8>> {
        let size = self
            .objects
            .len()
            .checked_mul(32)
            .and_then(|size| size.checked_add(12))
            .filter(|size| *size <= MAX_MANIFEST)
            .ok_or_else(|| input_error("Too many objects for a snapshot"))?;
        let mut body = Vec::with_capacity(size);
        body.extend_from_slice(SNAPSHOT_MAGIC);
        body.extend_from_slice(&(self.objects.len() as u64).to_le_bytes());
        for id in self.objects.keys() {
            body.extend_from_slice(id);
        }
        Ok(body)
    }

    pub(super) fn validate_snapshot(&self, id: &[u8; 32], body: &[u8]) -> io::Result<()> {
        if body.len() < 12 || &body[..4] != SNAPSHOT_MAGIC {
            return Err(invalid("Invalid snapshot header"));
        }
        if blake3::hash(body).as_bytes() != id {
            return Err(invalid("Snapshot hash mismatch"));
        }
        let count = usize::try_from(read_u64(&body[4..12]))
            .map_err(|_| invalid("Snapshot object count is too large"))?;
        let size = count
            .checked_mul(32)
            .and_then(|size| size.checked_add(12))
            .ok_or_else(|| invalid("Snapshot size overflow"))?;
        if size != body.len() {
            return Err(invalid("Invalid snapshot length"));
        }
        let mut previous: Option<&[u8; 32]> = None;
        for object in body[12..].as_chunks::<32>().0 {
            if previous.is_some_and(|id| id >= object) {
                return Err(invalid("Snapshot objects are not unique and sorted"));
            }
            if !self.objects.contains_key(object) {
                return Err(invalid("Snapshot references a missing object"));
            }
            previous = Some(object);
        }
        Ok(())
    }

    pub(super) fn decode_branches(&self, body: &[u8]) -> io::Result<AwqState> {
        if body.len() < 6 || &body[..4] != BRANCH_MAGIC {
            return Err(invalid("Invalid AWQ state header"));
        }
        let count = usize::from(body[4]);
        let active = usize::from(body[5]);
        if count == 0 || count > MAX_BRANCHES || active >= count {
            return Err(invalid("Invalid AWQ branch count or active index"));
        }
        let mut rest = &body[6..];
        let mut state = AwqState::new(&Noun::null());
        state.branches.clear();
        for _ in 0..count {
            if rest.len() < 33 {
                return Err(invalid("Truncated AWQ branch"));
            }
            let tag = rest[0];
            let root_id: &[u8; 32] = rest[1..33].try_into().expect("fixed-size field");
            if !self.snapshots.contains_key(root_id) {
                return Err(invalid("AWQ branch references a missing snapshot"));
            }
            let root = noun(root_id);
            rest = &rest[33..];
            let branch = match tag {
                0 => Branch::new_main(&root),
                1 => {
                    if rest.len() < 8 {
                        return Err(invalid("Truncated ephemeral branch"));
                    }
                    let timestamp = read_u64(&rest[..8]);
                    rest = &rest[8..];
                    Branch::new_ephemeral(&root, timestamp)
                }
                2 => {
                    if rest.len() < 32 {
                        return Err(invalid("Truncated deployment branch"));
                    }
                    let target: &[u8; 32] = rest[..32].try_into().expect("fixed-size field");
                    if !self.snapshots.contains_key(target) {
                        return Err(invalid("AWQ deployment references a missing snapshot"));
                    }
                    let branch = Branch::new_deployment(&root, &noun(target));
                    rest = &rest[32..];
                    branch
                }
                _ => return Err(invalid("Invalid AWQ branch type")),
            };
            state
                .branches
                .push(branch)
                .map_err(|_| invalid("Too many AWQ branches"))?;
        }
        if !rest.is_empty() || state.branches[active].branch_type != BranchType::Main {
            return Err(invalid("Invalid AWQ active branch or trailing data"));
        }
        state.active_main_index = active;
        Ok(state)
    }

    fn next_state(&self) -> io::Result<AwqState> {
        let state = self
            .branches
            .as_ref()
            .ok_or_else(|| input_error("AWQ is not initialized"))?;
        Ok(AwqState {
            branches: state.branches.clone(),
            active_main_index: state.active_main_index,
        })
    }

    fn require_snapshot(&self, id: &[u8; 32]) -> io::Result<()> {
        if !self.snapshots.contains_key(id) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Snapshot not found",
            ));
        }
        Ok(())
    }

    fn commit_metadata(
        &mut self,
        snapshot: Option<([u8; 32], Vec<u8>)>,
        state: Option<AwqState>,
    ) -> io::Result<()> {
        if self.poisoned {
            return Err(io::Error::other(
                "Image must be reopened after a write failure",
            ));
        }
        let snapshot = match snapshot {
            Some((id, body)) if self.snapshots.contains_key(&id) => {
                let record = self.snapshots[&id];
                if self.body(record)? != body {
                    return Err(invalid("Conflicting snapshot identity"));
                }
                None
            }
            other => other,
        };
        let state_body = state.as_ref().map(encode_branches);
        if snapshot.is_none() && state_body.is_none() {
            return Ok(());
        }
        let mut needed = 0u64;
        for body in snapshot
            .as_ref()
            .map(|(_, body)| body)
            .into_iter()
            .chain(state_body.as_ref())
        {
            needed = needed
                .checked_add((RECORD_HEADER + RECORD_HASH + body.len()) as u64)
                .ok_or_else(|| invalid("Metadata size overflow"))?;
        }
        if needed > self.capacity - self.tail {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "Image is full"));
        }
        let generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid("Commit generation exhausted"))?;
        let snapshot_record = if let Some((id, body)) = &snapshot {
            Some((*id, self.append(SNAPSHOT, id, body)?))
        } else {
            None
        };
        if let Some(body) = &state_body {
            let id = *blake3::hash(body).as_bytes();
            self.append(BRANCH_STATE, &id, body)?;
        }
        self.commit(generation)?;
        if let Some((id, record)) = snapshot_record {
            self.snapshots.insert(id, record);
        }
        if let Some(state) = state {
            self.branches = Some(state);
        }
        Ok(())
    }

    /// Capture the current complete set of object IDs as an immutable snapshot.
    pub fn capture_snapshot(&mut self) -> io::Result<[u8; 32]> {
        let body = self.snapshot_body()?;
        let id = *blake3::hash(&body).as_bytes();
        self.commit_metadata(Some((id, body)), None)?;
        Ok(id)
    }

    /// List all recorded snapshots, including those no longer on a branch.
    pub fn snapshot_ids(&self) -> impl Iterator<Item = &[u8; 32]> {
        self.snapshots.keys()
    }

    /// Return the object IDs in a verified snapshot.
    pub fn snapshot_objects(&mut self, id: &[u8; 32]) -> io::Result<Vec<[u8; 32]>> {
        let record = *self
            .snapshots
            .get(id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Snapshot not found"))?;
        let body = self.body(record)?;
        self.validate_snapshot(id, &body)?;
        Ok(body[12..].as_chunks::<32>().0.to_vec())
    }

    /// Read an object only if it belongs to the selected snapshot.
    pub fn get_from_snapshot(
        &mut self,
        snapshot: &[u8; 32],
        object: &[u8; 32],
    ) -> io::Result<Vec<u8>> {
        if self
            .snapshot_objects(snapshot)?
            .binary_search(object)
            .is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Object is not in this snapshot",
            ));
        }
        self.get(object)
    }

    /// Read an object from the active main branch's snapshot.
    pub fn get_from_active(&mut self, object: &[u8; 32]) -> io::Result<Vec<u8>> {
        let state = self
            .branches
            .as_ref()
            .ok_or_else(|| input_error("AWQ is not initialized"))?;
        let root = *state.get_active_root().as_bytes();
        self.get_from_snapshot(&root, object)
    }

    /// Initialize AWQ with a snapshot of all objects currently in the image.
    pub fn init_awq(&mut self) -> io::Result<[u8; 32]> {
        if self.branches.is_some() {
            return Err(input_error("AWQ is already initialized"));
        }
        let body = self.snapshot_body()?;
        let id = *blake3::hash(&body).as_bytes();
        let state = AwqState::new(&noun(&id));
        self.commit_metadata(Some((id, body)), Some(state))?;
        Ok(id)
    }

    /// Return the current AWQ state, if initialized.
    pub fn awq_state(&self) -> Option<&AwqState> {
        self.branches.as_ref()
    }

    /// Create an ephemeral branch from an existing snapshot.
    pub fn spawn_ephemeral(&mut self, root: &[u8; 32], expiration: u64) -> io::Result<usize> {
        self.require_snapshot(root)?;
        let mut state = self.next_state()?;
        let index = state.branches.len();
        state
            .spawn_ephemeral_from(&noun(root), expiration)
            .map_err(input_error)?;
        self.commit_metadata(None, Some(state))?;
        Ok(index)
    }

    /// Create a deployment branch targeting an existing snapshot.
    pub fn spawn_deployment(&mut self, target: &[u8; 32]) -> io::Result<usize> {
        self.require_snapshot(target)?;
        let mut state = self.next_state()?;
        let index = state.spawn_deployment(&noun(target)).map_err(input_error)?;
        self.commit_metadata(None, Some(state))?;
        Ok(index)
    }

    /// Update an ephemeral or deployment branch to an existing snapshot.
    pub fn set_branch_root(&mut self, index: usize, root: &[u8; 32]) -> io::Result<()> {
        self.require_snapshot(root)?;
        let mut state = self.next_state()?;
        let branch = state
            .branches
            .get_mut(index)
            .ok_or_else(|| input_error("Branch index out of range"))?;
        if branch.branch_type == BranchType::Main {
            return Err(input_error("Main branches are immutable"));
        }
        branch.root = noun(root);
        self.commit_metadata(None, Some(state))
    }

    /// Promote a deployment whose root matches its target.
    pub fn promote_deployment(&mut self, index: usize) -> io::Result<()> {
        let mut state = self.next_state()?;
        if !state.finalize_deployment(index) {
            return Err(input_error(
                "Deployment is invalid or has not reached its target",
            ));
        }
        self.commit_metadata(None, Some(state))
    }

    /// Explicitly remove expired ephemeral branches, without deleting snapshots or objects.
    pub fn sweep_branches(&mut self, timestamp: u64) -> io::Result<()> {
        let mut state = self.next_state()?;
        let before = state.branches.len();
        state.sweep(timestamp);
        if state.branches.len() != before {
            self.commit_metadata(None, Some(state))?;
        }
        Ok(())
    }
}
