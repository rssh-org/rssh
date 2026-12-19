use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{AppError, AppResult};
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

/// Owns an AI download's deterministic `.part` path. Dropping the future at
/// any await point drops this guard after the open file, so cancellation cannot
/// leave a partial artifact behind.
struct PartialDownloadGuard {
    path: PathBuf,
    committed: bool,
}

impl PartialDownloadGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            committed: false,
        }
    }

    fn commit(mut self, local_path: &Path) -> std::io::Result<()> {
        std::fs::rename(&self.path, local_path)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for PartialDownloadGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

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
}

enum SftpSource {
    SharedSsh(String),
    Direct(String, u16),
}

impl SftpHandle {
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

        Ok(Self {
            sftp,
            source: SftpSource::SharedSsh(parent_ssh_id),
        })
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

        Ok(Self {
            sftp,
            source: SftpSource::Direct(host, port),
        })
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

    pub async fn download(&self, remote_path: &str) -> AppResult<Vec<u8>> {
        self.sftp.read(remote_path).await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "read", "err": e.to_string() }),
            )
        })
    }

    pub async fn upload(&self, remote_path: &str, data: &[u8]) -> AppResult<()> {
        self.sftp.write(remote_path, data).await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "write", "err": e.to_string() }),
            )
        })
    }

    pub async fn mkdir(&self, path: &str) -> AppResult<()> {
        self.sftp.create_dir(path).await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "create_dir", "err": e.to_string() }),
            )
        })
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

    /// Stream-download a remote file to a local path with a hard size cap.
    /// 优先用 metadata.size 早期 bail；metadata.size=None 或服务器撒谎时，
    /// 流式 cap 也会在超限的瞬间中止下载。
    ///
    /// 原子性：下载先写入 `<local_path>.part`，全部成功后 rename 到 local_path。
    /// 任何失败路径（size cap、IO error、metadata 错误）都会清理 .part，
    /// **不会污染 local_path**。无前端进度事件——AI 排障流程用。
    pub async fn download_to_path(
        &self,
        remote_path: &str,
        local_path: &Path,
        max_bytes: u64,
    ) -> AppResult<u64> {
        // 预检：metadata 已知大小且超限就早 bail，省一次 open。size=None
        // 时不能假装它是 0（之前的 unwrap_or(0) 会让任何"未声明大小"的文件
        // 直接绕过 max_bytes）—— 交给下面的 streaming cap 兜底。
        let meta = self.sftp.metadata(remote_path).await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "metadata", "err": e.to_string() }),
            )
        })?;
        if let Some(size) = meta.size {
            if size > max_bytes {
                return Err(AppError::sftp(
                    "sftp_file_too_large",
                    json!({ "path": remote_path, "size": size, "limit": max_bytes }),
                ));
            }
        }

        // tmp_path = "<local_path>.part"。用 with_file_name 保留目录前缀。
        let file_name = local_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                AppError::sftp(
                    "sftp_io_failed",
                    json!({ "op": "create", "err": "invalid local path" }),
                )
            })?;
        let tmp_path = local_path.with_file_name(format!("{file_name}.part"));
        let partial = PartialDownloadGuard::new(tmp_path.clone());
        let mut remote_file = self.sftp.open(remote_path).await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "open", "err": e.to_string() }),
            )
        })?;
        // `tokio::fs::File::create` runs on the blocking pool; dropping its
        // future cannot cancel an already-started create, so it could recreate
        // `.part` after the guard had removed it. The syscall is tiny: perform
        // it in this poll, then hand the open descriptor to Tokio for writes.
        let local_file = std::fs::File::create(&tmp_path)?;
        let mut local_file = tokio::fs::File::from_std(local_file);

        let mut transferred: u64 = 0;
        let mut buf = vec![0u8; 32768];
        loop {
            let n = remote_file.read(&mut buf).await.map_err(|e| {
                AppError::sftp(
                    "sftp_io_failed",
                    json!({ "op": "read", "err": e.to_string() }),
                )
            })?;
            if n == 0 {
                break;
            }
            // 运行时 cap：metadata 缺失 / 撒谎 / 下载途中文件增长都靠这里兜底。
            // 这是 max_bytes 的唯一权威检查点，预检只是优化。
            let next = transferred + n as u64;
            if next > max_bytes {
                // 主动关闭 server-side handle，免得让远端 fd 等到 session drop 才回收。
                let _ = remote_file.shutdown().await;
                return Err(AppError::sftp(
                    "sftp_file_too_large",
                    json!({ "path": remote_path, "size": next, "limit": max_bytes }),
                ));
            }
            local_file.write_all(&buf[..n]).await?;
            transferred = next;
        }

        remote_file.shutdown().await.map_err(|e| {
            AppError::sftp(
                "sftp_io_failed",
                json!({ "op": "close", "err": e.to_string() }),
            )
        })?;
        local_file.shutdown().await?;
        drop(local_file);
        partial.commit(local_path)?;
        Ok(transferred)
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dropping_partial_download_removes_the_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let tmp_path = dir.path().join("artifact.part");
        std::fs::write(&tmp_path, b"partial").unwrap();

        {
            let _partial = PartialDownloadGuard::new(tmp_path.clone());
        }

        assert!(!tmp_path.exists());
    }

    #[test]
    fn committing_partial_download_replaces_the_existing_target() {
        let dir = tempfile::tempdir().unwrap();
        let local_path = dir.path().join("artifact");
        let tmp_path = dir.path().join("artifact.part");
        std::fs::write(&local_path, b"old").unwrap();
        std::fs::write(&tmp_path, b"new").unwrap();

        PartialDownloadGuard::new(tmp_path.clone())
            .commit(&local_path)
            .unwrap();

        assert_eq!(std::fs::read(&local_path).unwrap(), b"new");
        assert!(!tmp_path.exists());
    }
}

// The queue uses the same storage contract as local files/document trees. Raw
// SFTP status is retained here until collision classification is complete.
#[async_trait::async_trait]
impl crate::files::transfer::TransferEndpoint for SftpHandle {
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

    async fn stat(&self, path: &str) -> AppResult<Option<crate::files::transfer::FileIdentity>> {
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
        Ok(Some(crate::files::transfer::FileIdentity {
            size: meta.size.ok_or_else(|| {
                AppError::sftp("sftp_transfer_invalid_file", json!({"path": path}))
            })?,
            modified: meta.mtime.map(|time| u64::from(time) * 1_000_000_000),
            // SFTP v3 supplies no inode or file ID. Canonical namespace, source
            // SHA-256 and strict prefix read-back jointly validate this endpoint.
            stable_id: None,
        }))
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
            TransferMode::ReadWrite => OpenFlags::READ | OpenFlags::WRITE,
            TransferMode::CreateNew => {
                OpenFlags::READ | OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE
            }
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
                Ok(false) => {}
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

fn sftp_transfer_error(op: &str, path: &str, error: russh_sftp::client::error::Error) -> AppError {
    AppError::sftp(
        "sftp_io_failed",
        json!({"op": op, "path": path, "err": error.to_string()}),
    )
}

impl SftpHandle {
    /// A source symlink may be followed without granting authority to replace
    /// a receiver symlink. The engine records this resolved source location,
    /// so retargeting the link between attempts invalidates the checkpoint.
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
    use std::sync::{atomic::AtomicBool, Arc};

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
            _: String,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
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
        SftpHandle {
            sftp: russh_sftp::client::SftpSession::new(client).await.unwrap(),
            source: SftpSource::Direct("files.example".into(), 2222),
        }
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
    async fn remote_generic_and_permission_failures_are_never_classified_as_collision() {
        for code in [
            russh_sftp::protocol::StatusCode::Failure,
            russh_sftp::protocol::StatusCode::PermissionDenied,
        ] {
            let handle = denied(code).await;
            assert!(matches!(
                TransferEndpoint::rename(&handle, "/owned.part", "/original", true).await,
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
            Arc::new(AtomicBool::new(false)),
            &tokio::sync::Mutex::new(()),
        )
        .await
        .is_err());
        assert_eq!(std::fs::read(destination).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        assert!(state.part_path().is_none());
    }
}
