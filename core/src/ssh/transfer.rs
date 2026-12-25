//! One resumable copy for local files, document providers and SFTP.
//! The queue owns the paths and SSH identity. Only this attempt's temporary
//! file is eligible for resume, and the destination is untouched until close.

use std::io::SeekFrom;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::emitter::Host;
use crate::error::{AppError, AppResult};
use crate::files::transfer::{RenameError, TransferEndpoint, TransferMode};

#[derive(Debug, Default)]
pub struct TransferState {
    part: Option<String>,
    backup: Option<String>,
    transferred: u64,
    resume_limit: Option<u64>,
    installed: bool,
}

impl TransferState {
    pub fn transferred(&self) -> u64 {
        self.transferred
    }
    pub fn part_path(&self) -> Option<&str> {
        self.part.as_deref()
    }
    pub fn backup_path(&self) -> Option<&str> {
        self.backup.as_deref()
    }
    pub fn completed(&self) -> bool {
        self.installed && self.backup.is_none()
    }
}

fn invalid_file(path: &str) -> AppError {
    AppError::sftp("sftp_transfer_invalid_file", json!({ "path": path }))
}

/// A cancelled copy drops its future without reaching the normal close path.
pub(super) struct Streaming<'a>(&'a dyn TransferEndpoint);

impl<'a> Streaming<'a> {
    pub(super) fn begin(endpoint: &'a dyn TransferEndpoint) -> Self {
        endpoint.set_streaming(true);
        Self(endpoint)
    }
}

impl Drop for Streaming<'_> {
    fn drop(&mut self) {
        self.0.set_streaming(false);
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn transfer(
    source: &dyn TransferEndpoint,
    source_path: &str,
    receiver: &dyn TransferEndpoint,
    destination: &str,
    state: &mut TransferState,
    host: &Host,
    transfer_id: &str,
    cancel: CancellationToken,
) -> AppResult<u64> {
    if state.installed {
        if let Some(backup) = state.backup_path() {
            // The previous removal may have succeeded with a lost reply.
            if receiver.stat(backup).await?.is_none() {
                state.backup = None;
            }
        }
        return cleanup(receiver, destination, state).await;
    }

    let channel = format!("sftp:progress:{transfer_id}");
    let progress = |phase: &str, transferred: u64, total: u64| {
        let _ = host.emit(
            &channel,
            json!({ "phase": phase, "transferred": transferred, "total": total }),
        );
    };

    // Cancellation must wake a stalled READ or WRITE without waiting for its timer.
    // Once replacement starts, let it finish so the old file is never stranded
    // by a cancellation between the two renames on a non-replacing provider.
    let copy = async {
        let total = source
            .stat(source_path)
            .await?
            .ok_or_else(|| invalid_file(source_path))?;
        let retained = match state.part.as_deref() {
            Some(part) => receiver.stat(part).await?.map(|size| (part, size)),
            None => None,
        };
        let offset = match retained {
            Some((part, size)) if size > total => return Err(invalid_file(part)),
            Some((_, size)) => size.min(state.resume_limit.unwrap_or(size)),
            None => 0,
        };
        state.transferred = offset;
        progress("transferring", offset, total);

        let input = if offset < total || retained.is_none() {
            Some(source.open(source_path, TransferMode::Read).await?)
        } else {
            None
        };
        let mut output = match retained {
            Some((part, _)) => receiver.open(part, TransferMode::ReadWrite).await?,
            None => {
                let part = receiver
                    .sibling(destination, &format!(".rssh-{}.part", uuid::Uuid::new_v4()))
                    .await?;
                let stream = receiver.open(&part, TransferMode::CreateNew).await?;
                state.part = Some(part);
                stream
            }
        };
        if let Some(mut input) = input {
            if offset > 0 {
                input.seek(SeekFrom::Start(offset)).await?;
                output.seek(SeekFrom::Start(offset)).await?;
            }
            {
                let _reading = Streaming::begin(source);
                let _writing = Streaming::begin(receiver);
                // A later WRITE can extend the file past a failed earlier one.
                // Only reuse the prefix outside the outstanding write window.
                let window = output.write_window_bytes();
                if window > 0 {
                    state.resume_limit = Some(offset);
                }
                let mut buf = vec![0; 65536];
                while state.transferred < total {
                    let take = (total - state.transferred).min(buf.len() as u64) as usize;
                    let n = input.read(&mut buf[..take]).await?;
                    if n == 0 {
                        return Err(invalid_file(source_path));
                    }
                    output.write_all(&buf[..n]).await?;
                    state.transferred += n as u64;
                    if window > 0 {
                        state.resume_limit =
                            Some(offset.max(state.transferred.saturating_sub(window)));
                    }
                    progress("transferring", state.transferred, total);
                }
            }
            input.close().await?;
        }
        // SFTP shutdown waits for every buffered WRITE acknowledgement and CLOSE.
        // Flushing each block here would additionally send one fsync per block.
        output.close().await
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::sftp(super::sftp::CANCELLED_CODE, json!({}))),
        result = copy => result?,
    }
    state.resume_limit = None;
    if cancel.is_cancelled() {
        return Err(AppError::sftp(super::sftp::CANCELLED_CODE, json!({})));
    }
    progress("committing", state.transferred, state.transferred);
    replace(receiver, destination, state).await?;
    state.installed = true;
    cleanup(receiver, destination, state).await
}

async fn replace(
    receiver: &dyn TransferEndpoint,
    destination: &str,
    state: &mut TransferState,
) -> AppResult<()> {
    let part = state.part.as_deref().expect("closed temporary file");
    if state.backup.is_none() {
        match receiver.rename(part, destination, true).await {
            Ok(()) => return Ok(()),
            Err(RenameError::Other(error)) => return Err(error),
            Err(RenameError::Conflict(_)) => {}
        }

        // Only providers that cannot replace in place need a temporary backup.
        let backup = receiver
            .sibling(destination, &format!(".rssh-{}.bak", uuid::Uuid::new_v4()))
            .await?;
        if let Err(error) = receiver.rename(destination, &backup, false).await {
            let code = match error {
                RenameError::Conflict(_) => "sftp_transfer_backup_failed",
                RenameError::Other(_) => "sftp_transfer_backup_location_unknown",
            };
            return Err(AppError::sftp(
                code,
                json!({
                    "destination": destination, "part": part, "backup": backup, "err": error.into_error().code()
                }),
            ));
        }
        state.backup = Some(backup);
    }
    receiver.rename(part, destination, false).await.map_err(|error| {
        AppError::sftp("sftp_transfer_backup_preserved", json!({
            "destination": destination, "backup": state.backup, "part": part, "err": error.into_error().code()
        }))
    })
}

async fn cleanup(
    receiver: &dyn TransferEndpoint,
    destination: &str,
    state: &mut TransferState,
) -> AppResult<u64> {
    if let Some(backup) = state.backup_path() {
        receiver.remove(backup).await.map_err(|error| {
            AppError::sftp("sftp_transfer_backup_location_unknown", json!({
                "backup": backup, "destination": destination, "part": state.part, "err": error.code()
            }))
        })?;
        state.backup = None;
    }
    state.part = None;
    Ok(state.transferred)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::transfer::{NativeEndpoint, TransferStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FaultEndpoint {
        no_replace: bool,
        generic_failure: bool,
        fail_install: AtomicBool,
        fail_backup: AtomicBool,
        occupy_backup_candidate: AtomicBool,
        lose_backup_reply: AtomicBool,
        fail_cleanup: AtomicBool,
        lose_cleanup_reply: AtomicBool,
        fail_close: Arc<AtomicBool>,
        fail_flush: Arc<AtomicBool>,
        reads: Mutex<Vec<String>>,
        renames: Mutex<Vec<(String, String, bool)>>,
    }

    #[async_trait::async_trait]
    impl TransferEndpoint for FaultEndpoint {
        async fn canonicalize_target(&self, path: &str) -> AppResult<String> {
            NativeEndpoint.canonicalize_target(path).await
        }
        async fn sibling(&self, path: &str, name: &str) -> AppResult<String> {
            let sibling = NativeEndpoint.sibling(path, name).await?;
            if name.ends_with(".bak") && self.occupy_backup_candidate.swap(false, Ordering::Relaxed)
            {
                std::fs::write(&sibling, b"preexisting backup")?;
            }
            Ok(sibling)
        }
        async fn stat(&self, path: &str) -> AppResult<Option<u64>> {
            NativeEndpoint.stat(path).await
        }
        async fn open(&self, path: &str, mode: TransferMode) -> AppResult<Box<dyn TransferStream>> {
            let stream = NativeEndpoint.open(path, mode).await?;
            if matches!(mode, TransferMode::Read) {
                self.reads.lock().unwrap().push(path.to_owned());
            }
            if !matches!(mode, TransferMode::Read) {
                Ok(Box::new(FaultStream {
                    inner: stream,
                    close: self.fail_close.clone(),
                    flush: self.fail_flush.clone(),
                }))
            } else {
                Ok(stream)
            }
        }
        async fn rename(&self, from: &str, to: &str, replace: bool) -> Result<(), RenameError> {
            self.renames
                .lock()
                .unwrap()
                .push((from.to_owned(), to.to_owned(), replace));
            let fail = || {
                RenameError::Other(AppError::sftp(
                    "sftp_io_failed",
                    json!({"op":"rename","err":"simulated failure"}),
                ))
            };
            if self.generic_failure {
                return Err(fail());
            }
            if !replace
                && from.ends_with(".part")
                && self.fail_install.swap(false, Ordering::Relaxed)
            {
                return Err(fail());
            }
            if replace && self.no_replace && NativeEndpoint.stat(to).await.unwrap().is_some() {
                return Err(RenameError::Conflict(AppError::sftp(
                    "sftp_io_failed",
                    json!({"op":"rename","err":"exists"}),
                )));
            }
            if to.ends_with(".bak") && self.fail_backup.swap(false, Ordering::Relaxed) {
                return Err(fail());
            }
            NativeEndpoint.rename(from, to, replace).await?;
            if to.ends_with(".bak") && self.lose_backup_reply.swap(false, Ordering::Relaxed) {
                return Err(fail());
            }
            Ok(())
        }
        async fn remove(&self, path: &str) -> AppResult<()> {
            if self.fail_cleanup.swap(false, Ordering::Relaxed) {
                return Err(AppError::sftp(
                    "sftp_io_failed",
                    json!({"op":"remove","err":"simulated failure"}),
                ));
            }
            NativeEndpoint.remove(path).await?;
            if self.lose_cleanup_reply.swap(false, Ordering::Relaxed) {
                return Err(std::io::Error::other("cleanup acknowledgement lost").into());
            }
            Ok(())
        }
    }

    struct FaultStream {
        inner: Box<dyn TransferStream>,
        close: Arc<AtomicBool>,
        flush: Arc<AtomicBool>,
    }
    impl tokio::io::AsyncRead for FaultStream {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }
    impl tokio::io::AsyncSeek for FaultStream {
        fn start_seek(
            mut self: std::pin::Pin<&mut Self>,
            position: SeekFrom,
        ) -> std::io::Result<()> {
            std::pin::Pin::new(&mut self.inner).start_seek(position)
        }
        fn poll_complete(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<u64>> {
            std::pin::Pin::new(&mut self.inner).poll_complete(cx)
        }
    }
    impl tokio::io::AsyncWrite for FaultStream {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.flush.swap(false, Ordering::Relaxed) {
                return std::task::Poll::Ready(Err(std::io::Error::other(
                    "final buffered write failed",
                )));
            }
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }
    #[async_trait::async_trait]
    impl TransferStream for FaultStream {
        async fn close(mut self: Box<Self>) -> AppResult<()> {
            self.flush().await?;
            self.inner.close().await?;
            if self.close.swap(false, Ordering::Relaxed) {
                return Err(std::io::Error::other("close failed").into());
            }
            Ok(())
        }
    }

    fn files(content: &[u8]) -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source").to_string_lossy().into_owned();
        let dest = dir.path().join("target").to_string_lossy().into_owned();
        std::fs::write(&source, content).unwrap();
        (dir, source, dest)
    }

    async fn run(
        source: &str,
        dest: &str,
        endpoint: &dyn TransferEndpoint,
        state: &mut TransferState,
    ) -> AppResult<u64> {
        let (host, _events) = crate::ssh::test_support::headless_host();
        transfer(
            &NativeEndpoint,
            source,
            endpoint,
            dest,
            state,
            &host,
            "test-transfer",
            CancellationToken::new(),
        )
        .await
    }

    #[tokio::test]
    async fn one_source_open_no_receiver_reads_and_no_extra_pass_on_rename_retry() {
        let (_dir, source, dest) = files(b"replacement");
        std::fs::write(&dest, b"old contents").unwrap();
        let mut endpoint = FaultEndpoint {
            generic_failure: true,
            ..Default::default()
        };
        let mut state = TransferState::default();
        let (host, _) = crate::ssh::test_support::headless_host();
        assert!(transfer(
            &endpoint,
            &source,
            &endpoint,
            &dest,
            &mut state,
            &host,
            "test",
            CancellationToken::new()
        )
        .await
        .is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"old contents");
        endpoint.generic_failure = false;
        transfer(
            &endpoint,
            &source,
            &endpoint,
            &dest,
            &mut state,
            &host,
            "test",
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(*endpoint.reads.lock().unwrap(), vec![source]);
        assert_eq!(std::fs::read(dest).unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn empty_file_replaces_existing_contents() {
        let (_dir, source, dest) = files(b"");
        std::fs::write(&dest, b"old").unwrap();
        let mut state = TransferState::default();
        assert_eq!(
            run(&source, &dest, &NativeEndpoint, &mut state)
                .await
                .unwrap(),
            0
        );
        assert!(std::fs::read(dest).unwrap().is_empty());
        assert!(state.completed());
    }

    #[tokio::test]
    async fn new_and_existing_destinations_keep_sources_and_unrelated_part_and_backup() {
        for existing in [false, true] {
            let (dir, source, dest) = files(b"new file contents");
            if existing {
                std::fs::write(&dest, b"old").unwrap();
            }
            std::fs::write(format!("{dest}.part"), b"user part").unwrap();
            std::fs::write(format!("{dest}.bak"), b"user backup").unwrap();
            let endpoint = FaultEndpoint::default();
            let mut state = TransferState::default();
            assert_eq!(
                run(&source, &dest, &endpoint, &mut state).await.unwrap(),
                17
            );
            assert_eq!(std::fs::read(&dest).unwrap(), b"new file contents");
            assert_eq!(std::fs::read(&source).unwrap(), b"new file contents");
            assert_eq!(std::fs::read(format!("{dest}.part")).unwrap(), b"user part");
            assert_eq!(
                std::fs::read(format!("{dest}.bak")).unwrap(),
                b"user backup"
            );
            assert_eq!(endpoint.renames.lock().unwrap().len(), 1);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4);
        }
    }

    #[tokio::test]
    async fn confirmed_conflict_moves_old_file_only_after_direct_rename_and_removes_own_backup() {
        let (_dir, source, dest) = files(b"replacement");
        std::fs::write(&dest, b"original").unwrap();
        let endpoint = FaultEndpoint {
            no_replace: true,
            ..Default::default()
        };
        let mut state = TransferState::default();
        run(&source, &dest, &endpoint, &mut state).await.unwrap();
        let ops = endpoint.renames.lock().unwrap();
        assert_eq!(ops.len(), 3);
        assert!(ops[0].0.ends_with(".part") && ops[0].1 == dest && ops[0].2);
        assert!(ops[1].0 == dest && ops[1].1.ends_with(".bak") && !ops[1].2);
        assert!(ops[2].0.ends_with(".part") && ops[2].1 == dest && !ops[2].2);
        assert!(!std::path::Path::new(&ops[1].1).exists());
        assert_eq!(std::fs::read(dest).unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn final_buffered_write_or_close_error_never_commits_until_successful_retry() {
        for final_close in [false, true] {
            let (_dir, source, dest) = files(b"buffered until flush");
            std::fs::write(&dest, b"original").unwrap();
            let endpoint = FaultEndpoint {
                fail_close: Arc::new(AtomicBool::new(final_close)),
                fail_flush: Arc::new(AtomicBool::new(!final_close)),
                ..Default::default()
            };
            let mut state = TransferState::default();
            assert!(run(&source, &dest, &endpoint, &mut state).await.is_err());
            assert!(endpoint.renames.lock().unwrap().is_empty());
            assert!(!state.completed());
            assert_eq!(std::fs::read(&dest).unwrap(), b"original");
            run(&source, &dest, &endpoint, &mut state).await.unwrap();
            assert_eq!(std::fs::read(dest).unwrap(), b"buffered until flush");
        }
    }

    #[tokio::test]
    async fn generic_failure_with_existing_target_never_moves_old_content() {
        let (_dir, source, dest) = files(b"replacement");
        std::fs::write(&dest, b"original").unwrap();
        let endpoint = FaultEndpoint {
            generic_failure: true,
            ..Default::default()
        };
        let mut state = TransferState::default();
        assert!(run(&source, &dest, &endpoint, &mut state).await.is_err());
        assert_eq!(endpoint.renames.lock().unwrap().len(), 1);
        assert!(state.backup_path().is_none());
        assert_eq!(std::fs::read(dest).unwrap(), b"original");
        assert_eq!(
            std::fs::read(state.part_path().unwrap()).unwrap(),
            b"replacement"
        );
    }

    #[tokio::test]
    async fn failed_install_retains_backup_reports_location_and_retry_finishes() {
        let (_dir, source, dest) = files(b"replacement");
        std::fs::write(&dest, b"original").unwrap();
        let endpoint = FaultEndpoint {
            no_replace: true,
            fail_install: AtomicBool::new(true),
            ..Default::default()
        };
        let mut state = TransferState::default();
        let error = run(&source, &dest, &endpoint, &mut state)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "sftp_transfer_backup_preserved");
        let backup = state.backup_path().unwrap().to_owned();
        assert!(error.to_string().contains(&backup));
        assert_eq!(std::fs::read(&backup).unwrap(), b"original");
        assert_eq!(
            std::fs::read(state.part_path().unwrap()).unwrap(),
            b"replacement"
        );
        run(&source, &dest, &endpoint, &mut state).await.unwrap();
        assert_eq!(std::fs::read(dest).unwrap(), b"replacement");
        assert!(!std::path::Path::new(&backup).exists());
    }

    #[tokio::test]
    async fn failed_backup_move_reports_uncertain_result_and_preserves_original() {
        let (_dir, source, dest) = files(b"replacement");
        std::fs::write(&dest, b"original").unwrap();
        let endpoint = FaultEndpoint {
            no_replace: true,
            fail_backup: AtomicBool::new(true),
            ..Default::default()
        };
        let mut state = TransferState::default();
        let error = run(&source, &dest, &endpoint, &mut state)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "sftp_transfer_backup_location_unknown");
        assert!(error.to_string().contains(&dest));
        assert!(state.backup_path().is_none());
        assert_eq!(std::fs::read(&dest).unwrap(), b"original");
        assert_eq!(
            std::fs::read(state.part_path().unwrap()).unwrap(),
            b"replacement"
        );
        run(&source, &dest, &endpoint, &mut state).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn backup_candidate_collision_is_never_adopted_and_retry_uses_a_new_name() {
        let (_dir, source, dest) = files(b"replacement");
        std::fs::write(&dest, b"original").unwrap();
        let endpoint = FaultEndpoint {
            no_replace: true,
            occupy_backup_candidate: AtomicBool::new(true),
            ..Default::default()
        };
        let mut state = TransferState::default();
        let error = run(&source, &dest, &endpoint, &mut state)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "sftp_transfer_backup_failed");
        let occupied = endpoint.renames.lock().unwrap().last().unwrap().1.clone();
        assert!(state.backup_path().is_none());
        assert_eq!(std::fs::read(&occupied).unwrap(), b"preexisting backup");
        run(&source, &dest, &endpoint, &mut state).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"replacement");
        assert_eq!(std::fs::read(&occupied).unwrap(), b"preexisting backup");
    }

    #[tokio::test]
    async fn lost_backup_move_reply_reports_both_paths_and_never_deletes_unconfirmed_backup() {
        let (_dir, source, dest) = files(b"replacement");
        std::fs::write(&dest, b"original").unwrap();
        let endpoint = FaultEndpoint {
            no_replace: true,
            lose_backup_reply: true.into(),
            ..Default::default()
        };
        let mut state = TransferState::default();
        let error = run(&source, &dest, &endpoint, &mut state)
            .await
            .unwrap_err();
        let backup = endpoint.renames.lock().unwrap().last().unwrap().1.clone();
        assert_eq!(error.code(), "sftp_transfer_backup_location_unknown");
        assert!(error.to_string().contains(&dest) && error.to_string().contains(&backup));
        run(&source, &dest, &endpoint, &mut state).await.unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), b"original");
        assert_eq!(std::fs::read(&dest).unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn cleanup_retry_does_not_repeat_installation() {
        let (_dir, source, dest) = files(b"new");
        std::fs::write(&dest, b"original").unwrap();
        let endpoint = FaultEndpoint {
            no_replace: true,
            fail_cleanup: true.into(),
            ..Default::default()
        };
        let mut state = TransferState::default();
        assert!(run(&source, &dest, &endpoint, &mut state).await.is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        std::fs::remove_file(&source).unwrap();
        run(&source, &dest, &endpoint, &mut state).await.unwrap();
        assert_eq!(endpoint.renames.lock().unwrap().len(), 3);
        assert!(state.completed());
    }

    #[tokio::test]
    async fn lost_backup_delete_reply_does_not_claim_the_deleted_backup_is_still_present() {
        let (_dir, source, dest) = files(b"replacement");
        std::fs::write(&dest, b"original").unwrap();
        let endpoint = FaultEndpoint {
            no_replace: true,
            lose_cleanup_reply: AtomicBool::new(true),
            ..Default::default()
        };
        let mut state = TransferState::default();
        let error = run(&source, &dest, &endpoint, &mut state)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "sftp_transfer_backup_location_unknown");
        assert!(!std::path::Path::new(state.backup_path().unwrap()).exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"replacement");
        run(&source, &dest, &endpoint, &mut state).await.unwrap();
        assert!(state.completed());
    }

    async fn interrupted(source: &str, dest: &str) -> TransferState {
        let cancel = CancellationToken::new();
        let flag = cancel.clone();
        let (base, _events) = crate::ssh::test_support::headless_host();
        let host = Host::new(
            base.weak_state().upgrade().unwrap(),
            Arc::new(move |_, event| {
                if event["phase"] == "transferring" && event["transferred"].as_u64().unwrap() > 0 {
                    flag.cancel();
                }
                true
            }),
        );
        let mut state = TransferState::default();
        let error = transfer(
            &NativeEndpoint,
            source,
            &NativeEndpoint,
            dest,
            &mut state,
            &host,
            "test-transfer",
            cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), "transfer_cancelled");
        assert!(state.transferred() > 0);
        state
    }

    #[tokio::test]
    async fn interrupted_transfer_seeks_to_actual_partial_length_without_rechecking_prefix() {
        let content: Vec<u8> = (0..220_000).map(|n| (n % 251) as u8).collect();
        let (_dir, source, dest) = files(&content);
        std::fs::write(&dest, b"original").unwrap();
        let mut state = interrupted(&source, &dest).await;
        // Buffered progress may be ahead of the retained file. Change the source
        // prefix as well so a restart from zero would be observable.
        let offset = 12345;
        std::fs::write(state.part_path().unwrap(), &content[..offset]).unwrap();
        let mut changed = content.clone();
        changed[..offset].fill(0);
        std::fs::write(&source, changed).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"original");
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = events.clone();
        let (base, _events) = crate::ssh::test_support::headless_host();
        let host = Host::new(
            base.weak_state().upgrade().unwrap(),
            Arc::new(move |_, event| {
                captured.lock().unwrap().push(event);
                true
            }),
        );
        transfer(
            &NativeEndpoint,
            &source,
            &NativeEndpoint,
            &dest,
            &mut state,
            &host,
            "test-transfer",
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let events = events.lock().unwrap();
        assert_eq!(events[0]["transferred"], offset);
        assert_eq!(events.last().unwrap()["phase"], "committing");
        assert!(events
            .iter()
            .all(|e| matches!(e["phase"].as_str(), Some("transferring" | "committing"))));
        assert_eq!(std::fs::read(&dest).unwrap(), content);
    }

    #[tokio::test]
    async fn partial_larger_than_source_must_not_be_published() {
        let (_dir, source, dest) = files(&[9; 160000]);
        std::fs::write(&dest, b"old").unwrap();
        let mut state = interrupted(&source, &dest).await;
        std::fs::write(state.part_path().unwrap(), b"oversized").unwrap();
        std::fs::write(&source, b"x").unwrap();
        let error = run(&source, &dest, &NativeEndpoint, &mut state)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "sftp_transfer_invalid_file");
        assert_eq!(std::fs::read(&dest).unwrap(), b"old");
    }
}
