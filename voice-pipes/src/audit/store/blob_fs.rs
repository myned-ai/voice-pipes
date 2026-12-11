//! Audit blobs as files under one directory.

use std::path::PathBuf;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::{AuditStore, AuditStoreError, BlobReader, StoreResult, StoredBlob};

/// Stores audit blobs on the local filesystem under a base directory.
/// Keys containing `'/'` create subdirectories automatically.
#[derive(Debug)]
pub struct LocalFsAuditStore {
    base_dir: PathBuf,
}

impl LocalFsAuditStore {
    pub fn new(base_dir: PathBuf) -> Self {
        Self { base_dir }
    }

    pub fn base_dir(&self) -> &PathBuf {
        &self.base_dir
    }

    /// Resolve `key` under the base dir, rejecting anything that could
    /// escape it. Keys are validated **here at the store
    /// boundary**, not in HTTP handlers, so every caller gets the same
    /// guarantee: relative forward-slash paths only — no `..`, no
    /// absolute paths, no drive/UNC prefixes, no backslashes.
    fn safe_key_path(&self, key: &str) -> StoreResult<PathBuf> {
        validate_blob_key(key)?;
        Ok(self.base_dir.join(key))
    }
}

/// Shared blob-key validation for filesystem-backed stores.
pub fn validate_blob_key(key: &str) -> StoreResult<()> {
    let invalid = |reason| {
        Err(AuditStoreError::InvalidKey {
            key: key.to_string(),
            reason,
        })
    };
    if key.is_empty() {
        return invalid("it is empty");
    }
    if key.contains('\\') || key.contains(':') || key.starts_with('/') {
        return invalid("absolute paths and backslashes are not allowed");
    }
    for component in key.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return invalid("empty, `.` or `..` path components are not allowed");
        }
    }
    Ok(())
}

#[async_trait]
impl AuditStore for LocalFsAuditStore {
    /// Write to a sibling temporary file and rename it into place, so a
    /// reader (or a crash mid-write) never sees a partial blob.
    async fn put(&self, key: &str, data: &[u8]) -> StoreResult<()> {
        let path = self.safe_key_path(key)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp_name = format!(
            ".{}.{}.tmp",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("blob"),
            uuid::Uuid::new_v4().simple()
        );
        let tmp = path.with_file_name(tmp_name);
        let written = async {
            tokio::fs::write(&tmp, data).await?;
            tokio::fs::rename(&tmp, &path).await
        }
        .await;
        if written.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        written?;
        Ok(())
    }

    async fn delete(&self, key: &str) -> StoreResult<bool> {
        let path = self.safe_key_path(key)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    async fn get(&self, key: &str) -> StoreResult<Option<Vec<u8>>> {
        let path = self.safe_key_path(key)?;
        match tokio::fs::read(&path).await {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn open(&self, key: &str) -> StoreResult<Option<BlobReader>> {
        let path = self.safe_key_path(key)?;
        match tokio::fs::File::open(&path).await {
            Ok(file) => Ok(Some(Box::new(file) as BlobReader)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn list(&self, prefix: &str) -> StoreResult<Vec<StoredBlob>> {
        let dir = if prefix.is_empty() {
            self.base_dir.clone()
        } else {
            self.safe_key_path(prefix.strip_suffix('/').unwrap_or(prefix))?
        };

        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };

        let mut blobs = Vec::new();
        while let Some(entry) = rd.next_entry().await? {
            let path = entry.path();
            if path.is_dir() {
                continue;
            }

            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();

            let key = if prefix.is_empty() {
                name
            } else {
                let pfx = prefix.strip_suffix('/').unwrap_or(prefix);
                format!("{pfx}/{name}")
            };

            let meta = entry.metadata().await.ok();
            let size_bytes = meta.as_ref().map_or(0, std::fs::Metadata::len);
            // Not every filesystem records a creation time; the last
            // modification stands in for it.
            let created_at = meta
                .and_then(|m| m.created().or_else(|_| m.modified()).ok())
                .map(DateTime::<Utc>::from);

            blobs.push(StoredBlob {
                key,
                size_bytes,
                created_at,
            });
        }

        Ok(blobs)
    }

    async fn exists(&self, key: &str) -> StoreResult<bool> {
        let path = self.safe_key_path(key)?;
        Ok(tokio::fs::try_exists(&path).await?)
    }

    async fn append(&self, key: &str, data: &[u8]) -> StoreResult<()> {
        let path = self.safe_key_path(key)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await?;
        file.write_all(data).await?;
        // `write_all` on a tokio file returns once the bytes are handed to a
        // blocking thread, not once they are written, and dropping the handle
        // does not wait either. Without this the next append opens a second
        // handle while this write is still in flight. Two handles appending
        // to one file is only safe where the filesystem makes appends atomic,
        // which a container's bind mount does not: one record lands on top
        // of part of another, leaving a torn line and a lost event. Flushing
        // also surfaces a failed write here instead of discarding it on drop.
        file.flush().await?;
        Ok(())
    }
}
