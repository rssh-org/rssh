use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{AppError, AppResult};
use crate::files::atomic::AtomicDownload;
use crate::models::Credential;
use crate::ssh::client;

/// i18n code returned when the user cancels a transfer. The frontend
/// (transfers.svelte.ts) matches this literal via `errStr.includes(...)` to
/// flip the status to "cancelled". Keep the constant in sync across both ends.
pub const CANCELLED_CODE: &str = "transfer_cancelled";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteEntry {
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    /// unix epoch seconds; 0 means the server did not provide the mtime
    pub mtime: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileStat {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<u32>,
}

/// Flat walk output. `rel_path` is always '/'-separated (even when the host is
/// Windows); the frontend swaps separators when joining the local path.
#[derive(Debug, Clone, Serialize)]
pub struct WalkEntry {
    pub rel_path: String,
    pub size: u64,
}

/// Maximum recursion depth, counting the root as depth 0. With CAP = 32 the
/// walker accepts paths up to 32 segments deep (root through depth 31) and
/// fails the whole command at depth 32 — guards against symlink cycles and
/// pathological server-side trees.
const WALK_DEPTH_CAP: u32 = 32;

/// Join a remote path segment. Special-cases dir == "/" so the result never
/// contains "//foo"; matches the convention used by the existing callers.
fn join_remote(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{}", name)
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), name)
    }
}

pub struct SftpHandle {
    sftp: russh_sftp::client::SftpSession,
    source: SftpSource,
    // set_timeout affects the entire subsystem. Browsing can share a channel,
    // but each queue transfer needs its own (as opened by the transfer store).
    usage: tokio::sync::RwLock<()>,
}

enum SftpSource {
    SharedSsh(String),
    Direct(String, u16),
}

impl SftpHandle {
    fn new(sftp: russh_sftp::client::SftpSession, source: SftpSource) -> Self {
        Self {
            sftp,
            source,
            usage: Default::default(),
        }
    }

    pub(crate) fn reserve_operation(&self) -> AppResult<tokio::sync::RwLockReadGuard<'_, ()>> {
        self.usage
            .try_read()
            .map_err(|_| AppError::sftp("transfer_busy", json!({})))
    }

    pub(crate) fn reserve_transfer(&self) -> AppResult<tokio::sync::RwLockWriteGuard<'_, ()>> {
        self.usage
            .try_write()
            .map_err(|_| AppError::sftp("transfer_busy", json!({})))
    }

    pub fn parent_ssh_id(&self) -> Option<&str> {
        match &self.source {
            SftpSource::SharedSsh(id) => Some(id),
            SftpSource::Direct(..) => None,
        }
    }

    pub(crate) fn direct_target(&self) -> Option<(&str, u16)> {
        match &self.source {
            SftpSource::SharedSsh(_) => None,
            SftpSource::Direct(host, port) => Some((host, *port)),
        }
    }

    /// Open SFTP subsystem on an existing SSH connection.
    pub async fn from_handle(
        ssh_handle: &crate::ssh::client::SshHandle,
        parent_ssh_id: String,
    ) -> AppResult<Self> {
        let channel = {
            let h = ssh_handle.lock().await;
            h.channel_open_session().await.map_err(|e| {
                AppError::sftp(
                    "sftp_io_failed",
                    json!({ "op": "open channel", "err": e.to_string() }),
                )
            })?
        };

        channel.request_subsystem(true, "sftp").await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "request_subsystem", "err": e.to_string() }),
            )
        })?;

        let sftp = russh_sftp::client::SftpSession::new(channel.into_stream())
            .await
            .map_err(|e| AppError::sftp("sftp_init_failed", json!({ "err": e.to_string() })))?;

        Ok(Self::new(sftp, SftpSource::SharedSsh(parent_ssh_id)))
    }

    pub async fn connect(
        host: String,
        port: u16,
        credential: Credential,
        known_hosts_path: PathBuf,
        timeout_secs: u64,
    ) -> AppResult<Self> {
        let dial = client::DialCtx {
            config: crate::ssh::client::default_client_config(),
            known_hosts_path,
            timeout_secs,
            log: crate::ssh::client::null_logger(),
            prompt_ctx: None,
            verified_key: None,
        };
        let mut handle = client::ssh_connect(dial, host.clone(), port).await?;

        client::authenticate(&mut handle, credential, None).await?;

        let channel = handle.channel_open_session().await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "open channel", "err": e.to_string() }),
            )
        })?;

        channel.request_subsystem(true, "sftp").await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "request_subsystem", "err": e.to_string() }),
            )
        })?;

        let sftp = russh_sftp::client::SftpSession::new(channel.into_stream())
            .await
            .map_err(|e| AppError::sftp("sftp_init_failed", json!({ "err": e.to_string() })))?;

        Ok(Self::new(sftp, SftpSource::Direct(host, port)))
    }

    pub async fn home_dir(&self) -> AppResult<String> {
        self.sftp.canonicalize(".").await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "canonicalize", "err": e.to_string() }),
            )
        })
    }

    pub async fn list_dir(&self, path: &str) -> AppResult<Vec<RemoteEntry>> {
        let entries = self.sftp.read_dir(path).await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "read_dir", "err": e.to_string() }),
            )
        })?;

        let mut result: Vec<RemoteEntry> = entries
            .map(|e| {
                let name = e.file_name();
                let ft = e.file_type();
                let meta = e.metadata();
                RemoteEntry {
                    name,
                    is_dir: ft.is_dir(),
                    is_symlink: ft.is_symlink(),
                    size: meta.size.unwrap_or(0),
                    mtime: meta.mtime.map(u64::from).unwrap_or(0),
                }
            })
            .collect();

        result.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        Ok(result)
    }

    /// Recursively list every downloadable file under `root`, returning a flat
    /// list of (relative path, size).
    ///
    /// - BFS to avoid blowing the stack on deep trees.
    /// - Symlink-to-file: follow once for size, treat as a regular file.
    ///   Symlink-to-dir: skipped to prevent loops.
    /// - Depth exceeding `WALK_DEPTH_CAP` fails the whole command.
    /// - Per-file failures are not handled here: each file is later dispatched
    ///   as an independent Transfer, which owns its own retry/cancel surface.
    ///   This function only builds the work list.
    pub async fn walk_files(&self, root: &str) -> AppResult<Vec<WalkEntry>> {
        let root_norm = root.trim_end_matches('/').to_string();
        let mut queue: VecDeque<(String, u32)> = VecDeque::new();
        queue.push_back((root.to_string(), 0));
        let mut result: Vec<WalkEntry> = Vec::new();

        while let Some((dir, depth)) = queue.pop_front() {
            if depth >= WALK_DEPTH_CAP {
                return Err(AppError::sftp(
                    "sftp_tree_too_deep",
                    json!({ "path": dir, "depth": depth, "limit": WALK_DEPTH_CAP }),
                ));
            }
            let entries = self.sftp.read_dir(&dir).await.map_err(|e| {
                AppError::sftp(
                    "sftp_io_failed",
                    json!({ "op": "read_dir", "path": dir, "err": e.to_string() }),
                )
            })?;
            for e in entries {
                let name = e.file_name();
                let full = join_remote(&dir, &name);
                let rel = full
                    .strip_prefix(&root_norm)
                    .unwrap_or(&full)
                    .trim_start_matches('/')
                    .to_string();
                let ft = e.file_type();
                if ft.is_dir() {
                    queue.push_back((full, depth + 1));
                } else if ft.is_file() {
                    result.push(WalkEntry {
                        rel_path: rel,
                        size: e.metadata().size.unwrap_or(0),
                    });
                } else if ft.is_symlink() {
                    // Follow once via STAT to learn what the target is.
                    if let Ok(meta) = self.sftp.metadata(&full).await {
                        if meta.file_type().is_file() {
                            result.push(WalkEntry {
                                rel_path: rel,
                                size: meta.size.unwrap_or(0),
                            });
                        }
                        // symlink-to-dir: skip to avoid cycles.
                        // anything else (block/char/fifo): skip.
                    }
                    // metadata failure (e.g. broken symlink): silently skip.
                }
                // Other types (block/char/fifo) are skipped.
            }
        }
        Ok(result)
    }

    pub async fn remove_file(&self, path: &str) -> AppResult<()> {
        self.sftp.remove_file(path).await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "remove_file", "err": e.to_string() }),
            )
        })
    }

    pub async fn remove_dir(&self, path: &str) -> AppResult<()> {
        self.sftp.remove_dir(path).await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "remove_dir", "err": e.to_string() }),
            )
        })
    }

    /// Delete a file or a directory tree. LSTAT decides which — the frontend's
    /// listing can be stale (e.g. a deploy swapped a real dir for a symlink
    /// since the last refresh), and recursing through a symlink would delete
    /// the *target's* contents. Anything that is not a real directory — file,
    /// symlink, special — is removed by name.
    pub async fn remove(&self, path: &str) -> AppResult<()> {
        let meta = self.sftp.symlink_metadata(path).await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "lstat", "err": e.to_string() }),
            )
        })?;
        if meta.file_type().is_dir() {
            self.remove_dir_all(path).await
        } else {
            self.remove_file(path).await
        }
    }

    /// Recursively delete a directory tree.
    ///
    /// Single BFS over `read_dir`: real directories are queued for traversal
    /// and recorded for bottom-up removal; everything else — regular files,
    /// symlinks (even symlinks to directories) and special files — is removed
    /// on the spot, because SFTP REMOVE deletes the name itself, never the
    /// target. Depth is capped like `walk_files`, so a hostile server (or a
    /// bind-mount cycle) cannot make the walk run forever.
    async fn remove_dir_all(&self, root: &str) -> AppResult<()> {
        let mut dirs: Vec<String> = Vec::new();
        let mut queue: VecDeque<(String, u32)> = VecDeque::new();
        queue.push_back((root.trim_end_matches('/').to_string(), 0));
        while let Some((dir, depth)) = queue.pop_front() {
            if depth >= WALK_DEPTH_CAP {
                return Err(AppError::sftp(
                    "sftp_tree_too_deep",
                    json!({ "path": dir, "depth": depth, "limit": WALK_DEPTH_CAP }),
                ));
            }
            let entries = self.sftp.read_dir(&dir).await.map_err(|e| {
                AppError::sftp(
                    "sftp_io_failed",
                    json!({ "op": "read_dir", "path": dir, "err": e.to_string() }),
                )
            })?;
            for e in entries {
                let full = join_remote(&dir, &e.file_name());
                if e.file_type().is_dir() {
                    queue.push_back((full.clone(), depth + 1));
                    dirs.push(full);
                } else {
                    self.remove_file(&full).await?;
                }
            }
        }
        // BFS order puts parents before children, so reverse = deepest-first.
        for d in dirs.iter().rev() {
            self.remove_dir(d).await?;
        }
        self.remove_dir(root).await
    }

    pub async fn rename(&self, old: &str, new: &str) -> AppResult<()> {
        self.sftp.rename(old, new).await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "rename", "err": e.to_string() }),
            )
        })
    }

    pub async fn stat(&self, path: &str) -> AppResult<FileStat> {
        let meta = self.sftp.metadata(path).await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "metadata", "err": e.to_string() }),
            )
        })?;
        let name = path.rsplit('/').next().unwrap_or(path).to_string();
        Ok(FileStat {
            name,
            is_dir: meta.file_type().is_dir(),
            size: meta.size.unwrap_or(0),
            mtime: meta.mtime.map(u64::from).unwrap_or(0),
            uid: meta.uid,
            gid: meta.gid,
            user: meta.user.clone(),
            group: meta.group.clone(),
            permissions: meta.permissions,
        })
    }

    /// AI downloads share the atomic local destination with PTY and connector
    /// downloads. Check the stream as well as metadata: size may be missing or stale.
    pub async fn download_to_path(
        &self,
        remote_path: &str,
        local_path: &Path,
        max_bytes: u64,
    ) -> AppResult<u64> {
        let _transfer = self.reserve_transfer()?;
        let too_large = |size: u64| {
            AppError::sftp(
                "sftp_file_too_large",
                json!({ "path": remote_path, "size": size, "limit": max_bytes }),
            )
        };
        let meta = self
            .sftp
            .metadata(remote_path)
            .await
            .map_err(|e| sftp_transfer_error("metadata", remote_path, e))?;
        if let Some(size) = meta.size.filter(|size| *size > max_bytes) {
            return Err(too_large(size));
        }

        let mut remote = self
            .sftp
            .open(remote_path)
            .await
            .map_err(|e| sftp_transfer_error("open", remote_path, e))?;
        let mut target = AtomicDownload::create(local_path)?;
        let result = async {
            let _reading = super::transfer::Streaming::begin(self);
            let mut transferred = 0;
            let mut buf = vec![0u8; 32_768];
            loop {
                let n = remote
                    .read(&mut buf)
                    .await
                    .map_err(|e| sftp_transfer_error("read", remote_path, e))?;
                if n == 0 {
                    return Ok(transferred);
                }
                transferred += n as u64;
                if transferred > max_bytes {
                    return Err(too_large(transferred));
                }
                target.stream().write_all(&buf[..n]).await?;
            }
        }
        .await;
        let close = remote
            .shutdown()
            .await
            .map_err(|e| sftp_transfer_error("close", remote_path, e));
        match result.and_then(|bytes| close.map(|()| bytes)) {
            Ok(bytes) => {
                target.commit().await?;
                Ok(bytes)
            }
            Err(error) => {
                target.abort().await;
                Err(error)
            }
        }
    }

    /// Remote `mkdir -p`: ensure every ancestor directory of `path` exists.
    ///
    /// Concurrency note: under MAX_CONCURRENT uploads several tasks may race
    /// to create the same shared subdirectory. We therefore *blindly attempt*
    /// `create_dir` per segment and, on failure, fall back to a metadata probe.
    /// If a directory is now present, treat it as success (a peer created it);
    /// otherwise propagate the original create error. This trades a few extra
    /// SFTP round-trips on the cold path for race-freeness — `mkdir_p` is
    /// already off the hot single-file path because callers short-circuit
    /// when the parent already exists.
    async fn mkdir_p(&self, path: &str) -> AppResult<()> {
        if path.is_empty() || path == "/" {
            return Ok(());
        }
        if let Ok(meta) = self.sftp.metadata(path).await {
            // A non-directory occupying the target path would cause obscure
            // failures later when the upload tries to write under it.
            if !meta.is_dir() {
                return Err(AppError::sftp(
                    "sftp_io_failed",
                    json!({ "op": "mkdir_p", "path": path, "err": "path exists but is not a directory" }),
                ));
            }
            return Ok(());
        }
        let mut current = String::new();
        for part in path.split('/').filter(|s| !s.is_empty()) {
            current.push('/');
            current.push_str(part);
            if let Err(create_err) = self.sftp.create_dir(&current).await {
                // Race-safe fallback: verify a directory now exists.
                match self.sftp.metadata(&current).await {
                    Ok(meta) if meta.is_dir() => {} // created by a concurrent peer
                    _ => {
                        return Err(AppError::sftp(
                            "sftp_io_failed",
                            json!({ "op": "mkdir_p", "path": &current, "err": create_err.to_string() }),
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

// The queue uses the same storage contract as local files/document trees. Raw
// SFTP status is retained here until collision classification is complete.
#[async_trait::async_trait]
impl crate::files::transfer::TransferEndpoint for SftpHandle {
    fn set_streaming(&self, active: bool) {
        // russh-sftp captures the timeout when enqueuing a request. Queued
        // WRITEs retain the maximum while shutdown sends CLOSE with 10 seconds.
        self.sftp
            .set_timeout(if active { u64::from(u32::MAX) } else { 10 });
    }

    async fn resolve_source(&self, path: &str) -> AppResult<String> {
        self.resolve_download_source(path).await
    }

    async fn canonicalize_target(&self, path: &str) -> AppResult<String> {
        let (parent, name) = path.rsplit_once('/').unwrap_or((".", path));
        if name.is_empty() || matches!(name, "." | "..") || name.contains('\0') {
            return Err(AppError::sftp(
                "sftp_transfer_invalid_file",
                json!({"path": path}),
            ));
        }
        let parent = self
            .sftp
            .canonicalize(if parent.is_empty() { "/" } else { parent })
            .await
            .map_err(|e| sftp_transfer_error("canonicalize", path, e))?;
        Ok(join_remote(&parent, name))
    }

    async fn sibling(&self, path: &str, name: &str) -> AppResult<String> {
        if name.is_empty() || name.contains(['/', '\0']) || matches!(name, "." | "..") {
            return Err(AppError::sftp(
                "sftp_transfer_invalid_file",
                json!({"path": name}),
            ));
        }
        let (parent, _) = path.rsplit_once('/').unwrap_or((".", path));
        Ok(join_remote(
            if parent.is_empty() { "/" } else { parent },
            name,
        ))
    }

    async fn stat(&self, path: &str) -> AppResult<Option<u64>> {
        use russh_sftp::{client::error::Error, protocol::StatusCode};
        let meta = match self.sftp.symlink_metadata(path).await {
            Ok(meta) => meta,
            Err(Error::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                return Ok(None)
            }
            Err(error) => return Err(sftp_transfer_error("stat", path, error)),
        };
        if !meta.is_regular() {
            return Err(AppError::sftp(
                "sftp_transfer_invalid_file",
                json!({"path": path}),
            ));
        }
        meta.size
            .map(Some)
            .ok_or_else(|| AppError::sftp("sftp_transfer_invalid_file", json!({"path": path})))
    }

    async fn open(
        &self,
        path: &str,
        mode: crate::files::transfer::TransferMode,
    ) -> AppResult<Box<dyn crate::files::transfer::TransferStream>> {
        use crate::files::transfer::TransferMode;
        use russh_sftp::protocol::OpenFlags;
        let flags = match mode {
            TransferMode::Read => OpenFlags::READ,
            TransferMode::ReadWrite => OpenFlags::WRITE,
            TransferMode::CreateNew => OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
        };
        let file = self
            .sftp
            .open_with_flags(path, flags)
            .await
            .map_err(|e| sftp_transfer_error("open", path, e))?;
        Ok(Box::new(file))
    }

    async fn rename(
        &self,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<(), crate::files::transfer::RenameError> {
        use crate::files::transfer::RenameError;
        if replace {
            // The extension is used only if advertised. Its successful POSIX
            // rename is an atomic replacement, so no backup dance is needed.
            match self.sftp.posix_rename(from, to).await {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    // Plain SFTP v3 RENAME requires a free target name. Pick
                    // the two-step replacement only for an existing file.
                    if crate::files::transfer::TransferEndpoint::stat(self, to)
                        .await
                        .map_err(RenameError::Other)?
                        .is_some()
                    {
                        return Err(RenameError::Conflict(sftp_transfer_error(
                            "rename",
                            to,
                            std::io::ErrorKind::AlreadyExists,
                        )));
                    }
                }
                Err(error) => {
                    return Err(RenameError::Other(sftp_transfer_error("rename", to, error)))
                }
            }
        }
        self.sftp.rename(from, to).await.map_err(|error| {
            // SFTP v3 has no FileAlreadyExists status. Failure + target exists
            // cannot distinguish collision from target-specific permission or
            // policy failures. Preserve the original and report the ambiguity.
            RenameError::Other(sftp_transfer_error("rename", to, error))
        })
    }

    async fn remove(&self, path: &str) -> AppResult<()> {
        self.sftp
            .remove_file(path)
            .await
            .map_err(|e| sftp_transfer_error("remove", path, e))
    }
}

fn sftp_transfer_error(op: &str, path: &str, error: impl std::fmt::Display) -> AppError {
    AppError::sftp(
        "sftp_io_failed",
        json!({"op": op, "path": path, "err": error.to_string()}),
    )
}

impl SftpHandle {
    /// A source symlink may be followed without granting authority to replace
    /// a receiver symlink.
    pub async fn resolve_download_source(&self, path: &str) -> AppResult<String> {
        self.sftp
            .canonicalize(path)
            .await
            .map_err(|error| sftp_transfer_error("canonicalize", path, error))
    }

    pub async fn prepare_upload(&self, path: &str) -> AppResult<()> {
        if let Some((parent, _)) = path.rsplit_once('/') {
            if !parent.is_empty() {
                self.mkdir_p(parent).await?;
            }
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl crate::files::transfer::TransferStream for russh_sftp::client::fs::File {
    fn write_window_bytes(&self) -> u64 {
        // SftpSession::new uses this config. Once the queue is full, each
        // further WRITE waits for the oldest request to succeed.
        let config = russh_sftp::client::Config::default();
        config.max_concurrent_writes as u64 * u64::from(config.max_write_packet_len)
    }

    async fn close(mut self: Box<Self>) -> AppResult<()> {
        self.shutdown().await?;
        drop(self);
        Ok(())
    }
}

#[cfg(test)]
mod transfer_protocol_tests {
    use super::*;
    use crate::files::transfer::{NativeEndpoint, RenameError, TransferEndpoint};
    use crate::ssh::transfer::{transfer, TransferState};
    use russh_sftp::protocol::{
        Attrs, Data, FileAttributes, Handle, OpenFlags, SftpHandle as FileHandle, Status,
        StatusCode,
    };
    use std::sync::Arc;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    struct SlowServer(CancellationToken);

    impl russh_sftp::server::Handler for SlowServer {
        type Error = StatusCode;
        fn unimplemented(&self) -> StatusCode {
            StatusCode::OpUnsupported
        }

        async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
            if path == "/part" {
                return Err(StatusCode::NoSuchFile);
            }
            let mut attrs = FileAttributes {
                size: Some(1),
                ..Default::default()
            };
            attrs.set_regular(true);
            Ok(Attrs { id, attrs })
        }

        async fn open(
            &mut self,
            id: u32,
            name: String,
            _: OpenFlags,
            _: FileAttributes,
        ) -> Result<Handle, StatusCode> {
            Ok(Handle {
                id,
                handle: name.into(),
            })
        }
        async fn read(
            &mut self,
            id: u32,
            handle: FileHandle,
            offset: u64,
            _: u32,
        ) -> Result<Data, StatusCode> {
            if handle.as_bytes() == b"/cancel" {
                self.0.cancel();
            }
            if handle.as_bytes() == b"/denied" {
                return Err(StatusCode::PermissionDenied);
            }
            if offset != 0 {
                return Err(StatusCode::Eof);
            }
            tokio::time::sleep(Duration::from_secs(12)).await;
            Ok(Data { id, data: vec![42] })
        }
        async fn write(
            &mut self,
            _: u32,
            _: FileHandle,
            _: u64,
            data: Vec<u8>,
        ) -> Result<Status, StatusCode> {
            assert_eq!(data, [42]);
            tokio::time::sleep(Duration::from_secs(12)).await;
            Err(StatusCode::Ok)
        }
        async fn close(&mut self, _: u32, handle: FileHandle) -> Result<Status, StatusCode> {
            if handle.as_bytes() == b"/slow-close" {
                tokio::time::sleep(Duration::from_secs(12)).await;
            }
            Err(StatusCode::Ok)
        }
        async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
            if path != "/slow" {
                return self.lstat(id, path).await;
            }
            tokio::time::sleep(Duration::from_secs(12)).await;
            Err(StatusCode::NoSuchFile)
        }
        async fn rename(&mut self, _: u32, _: String, _: String) -> Result<Status, StatusCode> {
            Err(StatusCode::Ok)
        }
    }

    async fn slow_server(cancel: CancellationToken) -> SftpHandle {
        let (client, server) = tokio::io::duplex(4096);
        russh_sftp::server::run(server, SlowServer(cancel)).await;
        SftpHandle::new(
            russh_sftp::client::SftpSession::new(client).await.unwrap(),
            SftpSource::Direct("files.example".into(), 2222),
        )
    }

    // Reject one WRITE but let subsequent, already queued offsets reach disk.
    struct FailedWriteServer {
        part: std::fs::File,
        writes: usize,
    }

    impl russh_sftp::server::Handler for FailedWriteServer {
        type Error = StatusCode;
        fn unimplemented(&self) -> StatusCode {
            StatusCode::OpUnsupported
        }

        async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
            if path == "/target" {
                return Err(StatusCode::NoSuchFile);
            }
            let mut attrs = FileAttributes {
                size: Some(self.part.metadata().unwrap().len()),
                ..Default::default()
            };
            attrs.set_regular(true);
            Ok(Attrs { id, attrs })
        }

        async fn open(
            &mut self,
            id: u32,
            name: String,
            _: OpenFlags,
            _: FileAttributes,
        ) -> Result<Handle, StatusCode> {
            Ok(Handle {
                id,
                handle: name.into(),
            })
        }

        async fn write(
            &mut self,
            _: u32,
            _: FileHandle,
            offset: u64,
            data: Vec<u8>,
        ) -> Result<Status, StatusCode> {
            use std::io::{Seek, SeekFrom, Write};
            self.writes += 1;
            if self.writes == 2 {
                return Err(StatusCode::Failure);
            }
            self.part.seek(SeekFrom::Start(offset)).unwrap();
            self.part.write_all(&data).unwrap();
            Err(StatusCode::Ok)
        }

        async fn close(&mut self, _: u32, _: FileHandle) -> Result<Status, StatusCode> {
            Err(StatusCode::Ok)
        }

        async fn rename(&mut self, _: u32, _: String, _: String) -> Result<Status, StatusCode> {
            Err(StatusCode::Ok)
        }
    }

    #[tokio::test]
    async fn upload_retry_repairs_a_missing_write_even_when_the_part_is_full_length() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let part = dir.path().join("part");
        let data = vec![42; 256 * 1024];
        std::fs::write(&source, &data).unwrap();
        let (client, server) = tokio::io::duplex(4096);
        let handler = FailedWriteServer {
            part: std::fs::File::create(&part).unwrap(),
            writes: 0,
        };
        russh_sftp::server::run(server, handler).await;
        let remote = SftpHandle::new(
            russh_sftp::client::SftpSession::new(client).await.unwrap(),
            SftpSource::Direct("files.example".into(), 2222),
        );
        let (host, _events) = crate::ssh::test_support::headless_host();
        let mut state = TransferState::default();
        for attempt in 0..2 {
            let result = transfer(
                &NativeEndpoint,
                source.to_str().unwrap(),
                &remote,
                "/target",
                &mut state,
                &host,
                "failed-write",
                CancellationToken::new(),
            )
            .await;
            if attempt == 0 {
                assert!(result.is_err());
                // Wait for the server to process all the pipelined WRITEs.
                let size = TransferEndpoint::stat(&remote, state.part_path().unwrap())
                    .await
                    .unwrap();
                assert_eq!(size, Some(data.len() as u64));
                assert!(std::fs::read(&part).unwrap().contains(&0));
            } else {
                assert_eq!(result.unwrap(), data.len() as u64);
                assert!(std::fs::read(&part).unwrap() == data);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_read_and_last_write_complete_but_close_and_stat_still_time_out() {
        let remote = slow_server(CancellationToken::new()).await;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        let local = path.to_str().unwrap();
        let (host, _events) = crate::ssh::test_support::headless_host();
        for (source, from, receiver, to) in [
            (
                &remote as &dyn TransferEndpoint,
                "/source",
                &NativeEndpoint as &dyn TransferEndpoint,
                local,
            ),
            (&NativeEndpoint, local, &remote, "/part"),
        ] {
            let copied = transfer(
                source,
                from,
                receiver,
                to,
                &mut TransferState::default(),
                &host,
                "slow-data",
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(copied, 1);
            assert_eq!(std::fs::read(&path).unwrap(), [42]);
        }

        std::fs::write(&path, b"old").unwrap();
        let error = transfer(
            &remote,
            "/slow-close",
            &NativeEndpoint,
            local,
            &mut TransferState::default(),
            &host,
            "slow-close",
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("Timeout"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_stat_timeout(&remote).await;
    }

    async fn assert_stat_timeout(remote: &SftpHandle) {
        let start = tokio::time::Instant::now();
        assert!(matches!(
            remote.sftp.metadata("/slow").await,
            Err(russh_sftp::client::error::Error::Timeout)
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_read_restores_the_operation_timeout() {
        let token = CancellationToken::new();
        let remote = slow_server(token.clone()).await;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        let (host, _events) = crate::ssh::test_support::headless_host();
        let error = transfer(
            &remote,
            "/cancel",
            &NativeEndpoint,
            path.to_str().unwrap(),
            &mut TransferState::default(),
            &host,
            "cancel",
            token,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), CANCELLED_CODE);
        assert!(!path.exists());
        assert_stat_timeout(&remote).await;
    }

    #[tokio::test(start_paused = true)]
    async fn ai_download_restores_timeout_on_success_and_read_error() {
        let remote = slow_server(CancellationToken::new()).await;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        assert_eq!(
            remote.download_to_path("/source", &path, 5).await.unwrap(),
            1
        );
        assert_stat_timeout(&remote).await;
        assert!(remote.download_to_path("/denied", &path, 5).await.is_err());
        assert_stat_timeout(&remote).await;
        assert_eq!(std::fs::read(&path).unwrap(), [42]);
    }

    #[tokio::test]
    async fn only_transfers_need_exclusive_use_of_their_own_subsystem() {
        let transfer = slow_server(CancellationToken::new()).await;
        let browser = slow_server(CancellationToken::new()).await;
        let active = transfer.reserve_transfer().unwrap();
        assert!(transfer.reserve_operation().is_err());
        assert!(transfer.reserve_transfer().is_err());
        let _listing = browser.reserve_operation().unwrap();
        assert!(browser.reserve_operation().is_ok());
        assert!(browser.reserve_transfer().is_err());
        drop(active);
        assert!(transfer.reserve_operation().is_ok());
    }

    struct Denied(russh_sftp::protocol::StatusCode);
    impl russh_sftp::server::Handler for Denied {
        type Error = russh_sftp::protocol::StatusCode;
        fn unimplemented(&self) -> Self::Error {
            self.0
        }
        async fn realpath(
            &mut self,
            id: u32,
            _: String,
        ) -> Result<russh_sftp::protocol::Name, Self::Error> {
            Ok(russh_sftp::protocol::Name {
                id,
                files: vec![russh_sftp::protocol::File::dummy("/")],
            })
        }
        async fn lstat(
            &mut self,
            id: u32,
            path: String,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            if path == "/absent" {
                return Err(StatusCode::NoSuchFile);
            }
            let mut attrs = russh_sftp::protocol::FileAttributes {
                size: Some(3),
                ..Default::default()
            };
            attrs.set_regular(true);
            Ok(russh_sftp::protocol::Attrs { id, attrs })
        }
    }

    async fn denied(code: russh_sftp::protocol::StatusCode) -> SftpHandle {
        let (client, server) = tokio::io::duplex(4096);
        russh_sftp::server::run(server, Denied(code)).await;
        SftpHandle::new(
            russh_sftp::client::SftpSession::new(client).await.unwrap(),
            SftpSource::Direct("files.example".into(), 2222),
        )
    }

    #[tokio::test]
    async fn session_status_identifies_a_standalone_sftp_connection_without_io() {
        use crate::commands::lifecycle::{reserve_generated_resource, ReadySession};
        use crate::state::{SessionKind, SessionOwner};
        let (app, _) = crate::ssh::test_support::headless_host();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let reservation =
            reserve_generated_resource(app.state(), SessionKind::Sftp, owner.clone()).unwrap();
        let id = reservation.id().to_owned();
        let handle = denied(russh_sftp::protocol::StatusCode::PermissionDenied).await;
        reservation
            .activate(ReadySession::Sftp(Arc::new(handle)))
            .unwrap();
        let status = crate::commands::status::session_status(app.state(), &owner).unwrap();
        assert_eq!(
            json!(status.sftp),
            json!([{
                "sftp_id": id, "phase": "ready", "parent_ssh_id": null,
                "host":"files.example", "port":2222
            }])
        );
    }

    #[tokio::test]
    async fn plain_v3_existing_target_needs_the_non_replacing_rename_path() {
        let handle = denied(StatusCode::Failure).await;
        assert!(matches!(
            TransferEndpoint::rename(&handle, "/owned.part", "/existing", true).await,
            Err(RenameError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn remote_generic_and_permission_failures_are_never_classified_as_collision() {
        for code in [
            russh_sftp::protocol::StatusCode::Failure,
            russh_sftp::protocol::StatusCode::PermissionDenied,
        ] {
            let handle = denied(code).await;
            assert!(matches!(
                TransferEndpoint::rename(&handle, "/owned.part", "/absent", true).await,
                Err(RenameError::Other(_))
            ));
        }
    }

    #[tokio::test]
    async fn remote_open_failure_never_creates_a_part_or_changes_existing_target() {
        let handle = denied(russh_sftp::protocol::StatusCode::PermissionDenied).await;
        let directory = tempfile::tempdir().unwrap();
        let destination = directory
            .path()
            .join("existing")
            .to_string_lossy()
            .into_owned();
        std::fs::write(&destination, b"original").unwrap();
        let (host, _events) = crate::ssh::test_support::headless_host();
        let mut state = TransferState::default();
        assert!(transfer(
            &handle,
            "/source",
            &NativeEndpoint,
            &destination,
            &mut state,
            &host,
            "denied-transfer",
            CancellationToken::new(),
        )
        .await
        .is_err());
        assert_eq!(std::fs::read(destination).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        assert!(state.part_path().is_none());
    }
}
