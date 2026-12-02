//! Multipart retries and verification on the disk backend.

use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use orbic_core::Principal;
use orbic_storage::{DiskStorage, Integrity, StoredFile};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

fn integrity(data: &[u8]) -> Integrity {
    Integrity {
        bytes: data.len() as u64,
        sha256: Sha256::digest(data).into(),
    }
}

/// Every path below `dir`, so a test can look for leftover staging files.
fn tree(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(tree(&path));
        }
        found.push(path);
    }
    found
}

fn temporary_files(dir: &Path) -> Vec<PathBuf> {
    tree(dir)
        .into_iter()
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".tmp")
        })
        .collect()
}

async fn read(disk: &DiskStorage, owner: &Principal, file: StoredFile) -> Vec<u8> {
    let mut bytes = Vec::new();
    disk.open(owner, file.id)
        .await
        .unwrap()
        .read_to_end(&mut bytes)
        .await
        .unwrap();
    bytes
}

#[tokio::test]
async fn resumes_after_restart_and_only_publishes_verified_bytes() {
    let root = tempfile::tempdir().unwrap();
    let disk = DiskStorage::new(root.path()).await.unwrap();
    let owner = Principal::new("a");
    let other = Principal::new("b");
    let expected = Integrity {
        bytes: 7,
        sha256: Sha256::digest(b"abcdefg").into(),
    };
    let id = disk.begin(&owner, expected).await.unwrap();
    assert!(disk.open(&owner, id).await.is_err());
    assert!(disk.put_part(&other, id, 1, &b"abc"[..]).await.is_err());
    disk.put_part(&owner, id, 1, &b"bad"[..]).await.unwrap();
    assert_eq!(
        disk.complete(&owner, id, 2).await.unwrap_err().code(),
        "missing_part"
    );
    disk.put_part(&owner, id, 2, &b"defg"[..]).await.unwrap();
    assert_eq!(
        disk.complete(&owner, id, 2).await.unwrap_err().code(),
        "file_integrity_mismatch"
    );
    assert!(disk.open(&owner, id).await.is_err());
    drop(disk);
    let disk = DiskStorage::new(root.path()).await.unwrap();
    disk.put_part(&owner, id, 1, &b"abc"[..]).await.unwrap();
    assert!(
        disk.put_part(&owner, id, 1, &b"too many bytes"[..])
            .await
            .is_err()
    );
    let (a, b) = tokio::join!(disk.complete(&owner, id, 2), disk.complete(&owner, id, 2));
    assert_eq!(a.unwrap().integrity, expected);
    assert_eq!(b.unwrap().id, id);
    assert!(disk.complete(&other, id, 2).await.is_err());
    assert!(disk.open(&other, id).await.is_err());
    let mut bytes = Vec::new();
    disk.open(&owner, id)
        .await
        .unwrap()
        .read_to_end(&mut bytes)
        .await
        .unwrap();
    assert_eq!(bytes, b"abcdefg");
}

#[tokio::test]
async fn failed_writes_leave_no_staging_files_and_completion_removes_parts() {
    let root = tempfile::tempdir().unwrap();
    let disk = DiskStorage::new(root.path()).await.unwrap();
    let owner = Principal::new("a");
    let id = disk.begin(&owner, integrity(b"abcdefg")).await.unwrap();
    let upload = root.path().join(id.to_string());

    assert_eq!(
        disk.put_part(&owner, id, 1, &b"longer than declared"[..])
            .await
            .unwrap_err()
            .code(),
        "file_integrity_mismatch"
    );
    assert_eq!(temporary_files(root.path()), Vec::<PathBuf>::new());

    disk.put_part(&owner, id, 1, &b"abc"[..]).await.unwrap();
    assert_eq!(
        disk.complete(&owner, id, 2).await.unwrap_err().code(),
        "missing_part"
    );
    assert_eq!(temporary_files(root.path()), Vec::<PathBuf>::new());

    disk.put_part(&owner, id, 2, &b"xyzw"[..]).await.unwrap();
    assert_eq!(
        disk.complete(&owner, id, 2).await.unwrap_err().code(),
        "file_integrity_mismatch"
    );
    assert_eq!(temporary_files(root.path()), Vec::<PathBuf>::new());
    assert!(upload.join("parts").is_dir());

    disk.put_part(&owner, id, 2, &b"defg"[..]).await.unwrap();
    let stored = disk.complete(&owner, id, 2).await.unwrap();
    assert_eq!(read(&disk, &owner, stored).await, b"abcdefg");
    assert!(!upload.join("parts").exists());
    assert_eq!(temporary_files(root.path()), Vec::<PathBuf>::new());
}

/// Yields `xyz`, then stays pending and records that it was polled again.
struct Stalls {
    sent: bool,
    stalled: Arc<AtomicBool>,
}

impl AsyncRead for Stalls {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.sent {
            self.stalled.store(true, Ordering::SeqCst);
            Poll::Pending
        } else {
            self.sent = true;
            buf.put_slice(b"xyz");
            Poll::Ready(Ok(()))
        }
    }
}

#[tokio::test]
async fn cancelled_part_write_keeps_the_previous_part() {
    let root = tempfile::tempdir().unwrap();
    let disk = DiskStorage::new(root.path()).await.unwrap();
    let owner = Principal::new("a");
    let id = disk.begin(&owner, integrity(b"abc")).await.unwrap();
    disk.put_part(&owner, id, 1, &b"abc"[..]).await.unwrap();

    let stalled = Arc::new(AtomicBool::new(false));
    let reader = Stalls {
        sent: false,
        stalled: stalled.clone(),
    };
    {
        let mut write = pin!(disk.put_part(&owner, id, 1, reader));
        std::future::poll_fn(|cx| {
            assert!(write.as_mut().poll(cx).is_pending());
            if stalled.load(Ordering::SeqCst) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    assert_eq!(temporary_files(root.path()), Vec::<PathBuf>::new());
    let stored = disk.complete(&owner, id, 1).await.unwrap();
    assert_eq!(read(&disk, &owner, stored).await, b"abc");
}
