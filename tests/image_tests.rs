#![cfg(all(feature = "std", unix))]

use cubefs::image::Image;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

static TEST_LOCK: Mutex<()> = Mutex::new(());

struct TestDir {
    path: PathBuf,
    _guard: MutexGuard<'static, ()>,
}

impl TestDir {
    fn new() -> Self {
        let guard = TEST_LOCK.lock().unwrap();
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "cubefs-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self {
            path,
            _guard: guard,
        }
    }
    fn path(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        for name in ["image", "link", "input", "output"] {
            let _ = fs::remove_file(self.path(name));
        }
        let _ = fs::remove_dir(&self.path);
    }
}

#[test]
fn persists_objects_and_shares_chunks_without_merging_content() {
    let dir = TestDir::new();
    let path = dir.path("image");
    let mut image = Image::create(&path, 1024 * 1024).unwrap();
    let mut first = vec![b'A'; 65535];
    first.extend_from_slice(b"first");
    let mut second = vec![b'A'; 65535];
    second.extend_from_slice(b"second");
    let a = image.put(&first).unwrap();
    let used = image.used_bytes();
    for _ in 0..32 {
        assert_eq!(image.put(&first).unwrap(), a);
    }
    assert_eq!(image.used_bytes(), used);
    let b = image.put(&second).unwrap();
    let empty = image.put(&[]).unwrap();
    assert_ne!(a, b);
    assert_eq!(image.chunk_count(), 3);
    drop(image);
    let mut restored = Image::open(&path).unwrap();
    assert_eq!(restored.object_count(), 3);
    assert_eq!(restored.get(&a).unwrap(), first);
    assert_eq!(restored.get(&b).unwrap(), second);
    assert_eq!(restored.get(&empty).unwrap(), b"");
    assert!(restored.get(&[42; 32]).is_err());
}

#[test]
fn failed_writes_do_not_publish_and_corruption_is_detected() {
    let dir = TestDir::new();
    let path = dir.path("image");
    let mut image = Image::create(&path, 8192).unwrap();
    let id = image.put(b"safe").unwrap();
    let tail = image.used_bytes();
    let too_large: Vec<u8> = (0..10000).map(|i| (i % 251) as u8).collect();
    assert!(image.put(&too_large).is_err());
    assert_eq!(image.used_bytes(), tail);
    drop(image);
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(tail)).unwrap();
    file.write_all(b"unfinished record").unwrap();
    file.sync_all().unwrap();
    drop(file);
    let mut reopened = Image::open(&path).unwrap();
    assert_eq!(reopened.get(&id).unwrap(), b"safe");
    let second = reopened.put(b"new").unwrap();
    drop(reopened);
    assert_eq!(Image::open(&path).unwrap().get(&second).unwrap(), b"new");
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(4096 + 48)).unwrap();
    file.write_all(&[255]).unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert!(Image::open(&path).is_err());
}

#[test]
fn refuses_existing_files_symlinks_devices_and_torn_commit() {
    let dir = TestDir::new();
    let path = dir.path("image");
    let mut image = Image::create(&path, 8192).unwrap();
    assert!(Image::create(&path, 8192).is_err());
    assert!(Image::open(&path).is_err());
    image.put(b"data").unwrap();
    drop(image);
    std::os::unix::fs::symlink(&path, dir.path("link")).unwrap();
    assert!(Image::open(&dir.path("link")).is_err());
    assert!(Image::create(&dir.path("link"), 8192).is_err());
    assert!(Image::open(std::path::Path::new("/dev/null")).is_err());
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(128 + 32)).unwrap();
    file.write_all(&[0xff]).unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert!(Image::open(&path).is_err());
}

#[test]
fn cli_creates_puts_verifies_and_restores() {
    use std::process::Command;
    let dir = TestDir::new();
    let image = dir.path("image");
    let input = dir.path("input");
    let output = dir.path("output");
    fs::write(&input, b"persistent virtual disk").unwrap();
    let exe = env!("CARGO_BIN_EXE_cubefs");
    assert!(
        Command::new(exe)
            .args(["create", image.to_str().unwrap(), "8192"])
            .status()
            .unwrap()
            .success()
    );
    let result = Command::new(exe)
        .args(["put", image.to_str().unwrap(), input.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(result.status.success());
    let id = std::str::from_utf8(&result.stdout).unwrap().trim();
    assert!(
        Command::new(exe)
            .args(["check", image.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new(exe)
            .args(["get", image.to_str().unwrap(), id, output.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(fs::read(&output).unwrap(), b"persistent virtual disk");
    assert!(
        !Command::new(exe)
            .args(["get", image.to_str().unwrap(), id, output.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn awq_snapshots_cover_all_objects_and_branches_survive_reopening() {
    let dir = TestDir::new();
    let path = dir.path("image");
    let mut image = Image::create(&path, 1024 * 1024).unwrap();
    let a = image.put(b"first").unwrap();
    let b = image.put(b"second").unwrap();
    drop(image);

    let mut image = Image::open(&path).unwrap();
    assert!(image.awq_state().is_none());
    let initial = image.init_awq().unwrap();
    let mut expected = vec![a, b];
    expected.sort();
    assert_eq!(image.snapshot_objects(&initial).unwrap(), expected);
    let used = image.used_bytes();
    assert_eq!(image.capture_snapshot().unwrap(), initial);
    assert_eq!(image.used_bytes(), used);

    let c = image.put(b"third").unwrap();
    let later = image.capture_snapshot().unwrap();
    expected.push(c);
    expected.sort();
    assert_eq!(image.snapshot_objects(&later).unwrap(), expected);
    assert_eq!(image.snapshot_objects(&initial).unwrap().len(), 2);
    assert!(image.get_from_snapshot(&initial, &c).is_err());
    assert!(image.get_from_active(&c).is_err());

    let ephemeral = image.spawn_ephemeral(&initial, 100).unwrap();
    let deployment = image.spawn_deployment(&later).unwrap();
    assert!(image.promote_deployment(deployment).is_err());
    image.set_branch_root(deployment, &later).unwrap();
    image.promote_deployment(deployment).unwrap();
    drop(image);

    let mut image = Image::open(&path).unwrap();
    let state = image.awq_state().unwrap();
    assert_eq!(state.active_main_index, deployment);
    assert_eq!(state.get_active_root().as_bytes(), &later);
    assert_eq!(state.branches[ephemeral].root.as_bytes(), &initial);
    assert_eq!(image.get_from_active(&c).unwrap(), b"third");
    image.sweep_branches(100).unwrap();
    drop(image);

    let mut image = Image::open(&path).unwrap();
    let state = image.awq_state().unwrap();
    assert_eq!(state.active_main_index, deployment - 1);
    assert_eq!(state.get_active_root().as_bytes(), &later);
    assert_eq!(image.snapshot_ids().count(), 2);
    assert_eq!(image.snapshot_objects(&initial).unwrap().len(), 2);
    assert_eq!(image.get(&a).unwrap(), b"first");
    assert_eq!(image.get(&b).unwrap(), b"second");
    assert_eq!(image.get(&c).unwrap(), b"third");
    let rollback = image.spawn_deployment(&initial).unwrap();
    image.set_branch_root(rollback, &initial).unwrap();
    image.promote_deployment(rollback).unwrap();
    drop(image);
    let mut image = Image::open(&path).unwrap();
    assert_eq!(image.get_from_active(&a).unwrap(), b"first");
    assert!(image.get_from_active(&c).is_err());
    assert_eq!(image.get(&c).unwrap(), b"third");
}

#[test]
fn awq_rejects_missing_roots_branch_limits_and_insufficient_space() {
    let dir = TestDir::new();
    let path = dir.path("image");
    let mut image = Image::create(&path, 65536).unwrap();
    let initial = image.init_awq().unwrap();
    let used = image.used_bytes();
    assert!(image.init_awq().is_err());
    assert!(image.spawn_ephemeral(&[42; 32], 10).is_err());
    assert!(image.spawn_deployment(&[42; 32]).is_err());
    assert!(image.set_branch_root(0, &initial).is_err());
    assert!(image.set_branch_root(99, &initial).is_err());
    assert_eq!(image.used_bytes(), used);
    for _ in 1..awq::MAX_BRANCHES {
        image.spawn_ephemeral(&initial, 50).unwrap();
    }
    let used = image.used_bytes();
    assert!(image.spawn_ephemeral(&initial, 50).is_err());
    assert_eq!(image.used_bytes(), used);
    drop(image);
    let image = Image::open(&path).unwrap();
    assert_eq!(image.awq_state().unwrap().branches.len(), awq::MAX_BRANCHES);
    drop(image);

    let small_path = dir.path("input");
    let mut small = Image::create(&small_path, 8192).unwrap();
    let data: Vec<u8> = (0..3700).map(|i| (i % 251) as u8).collect();
    let id = small.put(&data).unwrap();
    let used = small.used_bytes();
    assert_eq!(
        small.init_awq().unwrap_err().kind(),
        std::io::ErrorKind::StorageFull
    );
    assert_eq!(small.used_bytes(), used);
    assert!(small.awq_state().is_none());
    assert_eq!(small.snapshot_ids().count(), 0);
    drop(small);
    let mut small = Image::open(&small_path).unwrap();
    assert!(small.awq_state().is_none());
    assert_eq!(small.get(&id).unwrap(), data);
    drop(small);

    let full_path = dir.path("output");
    let mut full = Image::create(&full_path, 8192).unwrap();
    let data: Vec<u8> = (0..3550).map(|i| (i % 251) as u8).collect();
    full.put(&data).unwrap();
    let root = full.init_awq().unwrap();
    let used = full.used_bytes();
    assert_eq!(
        full.spawn_ephemeral(&root, 50).unwrap_err().kind(),
        std::io::ErrorKind::StorageFull
    );
    assert_eq!(full.used_bytes(), used);
    assert_eq!(full.awq_state().unwrap().branches.len(), 1);
    drop(full);
    assert_eq!(
        Image::open(&full_path)
            .unwrap()
            .awq_state()
            .unwrap()
            .branches
            .len(),
        1
    );
}

#[test]
fn awq_ignores_uncommitted_bytes_and_rejects_unknown_roots() {
    let dir = TestDir::new();
    let path = dir.path("image");
    let mut image = Image::create(&path, 8192).unwrap();
    image.put(b"known").unwrap();
    let snapshot_start = image.used_bytes() as usize;
    let root = image.init_awq().unwrap();
    let tail = image.used_bytes();
    drop(image);

    let mut header = [0; 48];
    let body = [b'C', b'B', b'S', b'1', 0, 0, 0, 0, 0, 0, 0, 0];
    header[..4].copy_from_slice(b"CBR1");
    header[4] = 3;
    header[8..16].copy_from_slice(&(body.len() as u64).to_le_bytes());
    header[16..48].copy_from_slice(blake3::hash(&body).as_bytes());
    let mut hasher = blake3::Hasher::new();
    hasher.update(&header);
    hasher.update(&body);
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(tail)).unwrap();
    file.write_all(&header).unwrap();
    file.write_all(&body).unwrap();
    file.write_all(hasher.finalize().as_bytes()).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let image = Image::open(&path).unwrap();
    assert_eq!(
        image.awq_state().unwrap().get_active_root().as_bytes(),
        &root
    );
    assert_eq!(image.snapshot_ids().count(), 1);
    drop(image);

    let mut bytes = fs::read(&path).unwrap();
    let ledger_start = snapshot_start + 48 + 12 + 32 + 32;
    let body_start = ledger_start + 48;
    let body_end = body_start + 39;
    bytes[body_start + 7..body_end].fill(42);
    let id = *blake3::hash(&bytes[body_start..body_end]).as_bytes();
    bytes[ledger_start + 16..ledger_start + 48].copy_from_slice(&id);
    let checksum = blake3::hash(&bytes[ledger_start..body_end]);
    bytes[body_end..body_end + 32].copy_from_slice(checksum.as_bytes());
    fs::write(&path, bytes).unwrap();
    let error = match Image::open(&path) {
        Ok(_) => panic!("missing snapshot must be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("missing snapshot"));
}

#[test]
fn awq_rejects_snapshot_with_a_missing_object_even_with_valid_checksums() {
    let dir = TestDir::new();
    let path = dir.path("image");
    let mut image = Image::create(&path, 8192).unwrap();
    image.put(b"known").unwrap();
    let snapshot_start = image.used_bytes() as usize;
    image.init_awq().unwrap();
    drop(image);

    let mut bytes = fs::read(&path).unwrap();
    let body_start = snapshot_start + 48;
    let body_end = body_start + 12 + 32;
    bytes[body_start + 12..body_end].fill(42);
    let id = *blake3::hash(&bytes[body_start..body_end]).as_bytes();
    bytes[snapshot_start + 16..snapshot_start + 48].copy_from_slice(&id);
    let checksum = blake3::hash(&bytes[snapshot_start..body_end]);
    bytes[body_end..body_end + 32].copy_from_slice(checksum.as_bytes());
    fs::write(&path, bytes).unwrap();
    let error = match Image::open(&path) {
        Ok(_) => panic!("missing object must be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("missing object"));
}

#[test]
fn cli_manages_awq_snapshots_and_deployments() {
    use std::process::Command;
    let dir = TestDir::new();
    let image = dir.path("image");
    let input = dir.path("input");
    fs::write(&input, b"one").unwrap();
    let exe = env!("CARGO_BIN_EXE_cubefs");
    let path = image.to_str().unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(exe).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    run(&["create", path, "16384"]);
    let first = run(&["put", path, input.to_str().unwrap()]);
    let initial = run(&["awq", "init", path]);
    fs::write(&input, b"two").unwrap();
    let second = run(&["put", path, input.to_str().unwrap()]);
    let target = run(&["awq", "snapshot", path]);
    let objects = run(&["awq", "objects", path, &target]);
    assert!(objects.lines().any(|id| id == first));
    assert!(objects.lines().any(|id| id == second));
    let ephemeral = run(&["awq", "ephemeral", path, &initial, "123"]);
    assert!(run(&["awq", "branches", path]).contains(&format!("{ephemeral} {initial} ephemeral")));
    let index = run(&["awq", "deploy", path, &target]);
    run(&["awq", "set-root", path, &index, &target]);
    run(&["awq", "promote", path, &index]);
    let branches = run(&["awq", "branches", path]);
    assert!(branches.contains(&initial));
    assert!(branches.contains(&format!("{index} {target} main active")));
    let snapshots = run(&["awq", "snapshots", path]);
    assert!(snapshots.lines().any(|id| id == initial));
    assert!(snapshots.lines().any(|id| id == target));
    let output = dir.path("output");
    let rejected = Command::new(exe)
        .args([
            "awq",
            "get",
            path,
            &initial,
            &second,
            output.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(!output.exists());
    run(&["awq", "get-active", path, &second, output.to_str().unwrap()]);
    assert_eq!(fs::read(output).unwrap(), b"two");
    run(&["awq", "sweep", path, "123"]);
    assert!(!run(&["awq", "branches", path]).contains("ephemeral"));
}
