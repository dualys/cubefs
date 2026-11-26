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
