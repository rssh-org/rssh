use super::run_data_dir_task;
use crate::db::snippet;
use crate::error::{AppError, AppResult};
use crate::models::{HighlightRule, Snippet};
use crate::secret::SecretStore;
use crate::state::AppState;

pub fn get_setting(state: &AppState, key: String) -> Result<Option<String>, AppError> {
    if crate::secret::is_secret_setting(&key) {
        return state.secret_store.get(&crate::secret::setting_key(&key));
    }
    crate::db::settings::get(&state.db, &key)
}

pub fn set_setting(state: &AppState, key: String, value: String) -> Result<(), AppError> {
    if crate::secret::is_secret_setting(&key) {
        return if value.is_empty() {
            state.secret_store.delete(&crate::secret::setting_key(&key))
        } else {
            state
                .secret_store
                .set(&crate::secret::setting_key(&key), &value)
        };
    }
    crate::db::settings::set(&state.db, &key, &value)
}

pub fn list_highlights(state: &AppState) -> Result<Vec<HighlightRule>, AppError> {
    crate::db::highlight::list(&state.db)
}

pub fn add_highlight(state: &AppState, rule: HighlightRule) -> Result<(), AppError> {
    crate::db::highlight::insert(&state.db, &rule)
}

pub fn remove_highlight(state: &AppState, keyword: String) -> Result<(), AppError> {
    crate::db::highlight::delete_by_keyword(&state.db, &keyword)
}

pub fn update_highlight(
    state: &AppState,
    old_keyword: String,
    rule: HighlightRule,
) -> Result<(), AppError> {
    crate::db::highlight::update(&state.db, &old_keyword, &rule)
}

pub async fn load_snippets(state: &AppState) -> AppResult<Vec<Snippet>> {
    run_data_dir_task(state, snippet::load).await?
}

pub async fn save_snippets(state: &AppState, snippets: Vec<Snippet>) -> AppResult<()> {
    run_data_dir_task(state, move |dir| snippet::save(dir, &snippets)).await?
}

pub async fn update_snippet(
    state: &AppState,
    index: Option<usize>,
    previous: Option<Snippet>,
    snippet: Option<Snippet>,
) -> AppResult<Vec<Snippet>> {
    run_data_dir_task(state, move |dir| {
        snippet::update(dir, index, previous, snippet)
    })
    .await?
}

// Commands may contain credentials. Keep them out of snippets and synced settings.
const RECENT_COMMANDS_KEY: &str = "terminal:recent_commands";
const RECENT_COMMANDS_LIMIT: usize = 1000;

pub async fn load_recent_commands(state: &AppState) -> AppResult<Vec<String>> {
    let store = state.secret_store.clone();
    run_data_dir_task(state, move |_| read_recent_commands(store.as_ref())).await?
}

pub async fn record_recent_command(state: &AppState, command: String) -> AppResult<()> {
    if !valid_recent_command(&command) {
        return Ok(());
    }
    let store = state.secret_store.clone();
    run_data_dir_task(state, move |dir| {
        insert_recent_command(dir, store.as_ref(), command)
    })
    .await?
}

fn valid_recent_command(command: &str) -> bool {
    !command.trim().is_empty()
        && !command.contains(['\u{2028}', '\u{2029}'])
        && !command.chars().any(char::is_control)
}

fn read_recent_commands(store: &dyn SecretStore) -> AppResult<Vec<String>> {
    let Some(data) = store.get(RECENT_COMMANDS_KEY)? else {
        return Ok(Vec::new());
    };
    // A JSON error can include the offending plaintext.
    let invalid = || AppError::other("recent_commands_invalid", serde_json::json!({}));
    let rows: Vec<String> = serde_json::from_str(&data).map_err(|_| invalid())?;
    if rows.len() > RECENT_COMMANDS_LIMIT || rows.iter().any(|row| !valid_recent_command(row)) {
        return Err(invalid());
    }
    Ok(rows)
}

fn insert_recent_command(
    dir: &std::path::Path,
    store: &dyn SecretStore,
    command: String,
) -> AppResult<()> {
    // Serialize the entire read-modify-write across windows and processes.
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("recent-commands.lock"))?;
    lock.lock()?;
    let mut rows = read_recent_commands(store)?;
    if rows.contains(&command) {
        return Ok(());
    }
    rows.insert(0, command);
    rows.truncate(RECENT_COMMANDS_LIMIT);
    let data = serde_json::to_string(&rows).map_err(|e| {
        AppError::other("serde_failed", serde_json::json!({ "err": e.to_string() }))
    })?;
    store.set(RECENT_COMMANDS_KEY, &data)
}

pub fn reset_highlights(state: &AppState) -> Result<(), AppError> {
    crate::db::highlight::reset_defaults(&state.db)
}

/// 当前 secret 存储后端的名字（"macos-keychain" / "ios-keychain" / "windows-credential-manager" /
/// "linux-secret-service" / "db"）。前端用来显示"凭证存哪儿"。
pub fn secret_backend(state: &AppState) -> String {
    state.secret_store.backend_name().to_string()
}

/// One installed font family + whether it is monospaced. The frontend uses
/// `monospaced` as a client-side filter (the "monospace only" toggle) and
/// prepends the chosen family to the terminal's base font stack.
#[derive(serde::Serialize)]
pub struct FontInfo {
    pub family: String,
    pub monospaced: bool,
}

/// List installed font families for the terminal-font picker. Collapses faces
/// to families; a family counts as monospaced if any of its faces reports the
/// fixed-pitch flag. Sorted + deduped via BTreeMap. Pure system query — no
/// state, no persistence. WKWebView has no Local Font Access API, so font
/// enumeration must happen here in Rust rather than in the webview.
pub async fn list_fonts() -> Vec<FontInfo> {
    // Enumeration scans the system font dirs and parses face headers — blocking
    // work, so run it off the async runtime's worker threads (keeps other
    // commands responsive). Sync Tauri commands already run off the UI thread,
    // so this is correctness/tidiness, not a UI-freeze fix.
    tokio::task::spawn_blocking(|| {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        let mut families: std::collections::BTreeMap<String, bool> =
            std::collections::BTreeMap::new();
        for face in db.faces() {
            if let Some((name, _)) = face.families.first() {
                *families.entry(name.clone()).or_insert(false) |= face.monospaced;
            }
        }
        families
            .into_iter()
            .map(|(family, monospaced)| FontInfo { family, monospaced })
            .collect()
    })
    .await
    .unwrap_or_default()
}

pub fn list_recordings(state: &AppState) -> AppResult<Vec<String>> {
    list_recordings_impl(&state)
}

/// Transport-agnostic body shared by the Tauri command and the headless server.
pub fn list_recordings_impl(state: &AppState) -> AppResult<Vec<String>> {
    let dir = recording_dir(state);
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut files: Vec<String> = std::fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map(|x| x == "cast").unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    files.sort_by(|a, b| b.cmp(a)); // newest first
    Ok(files)
}

pub fn read_recording(state: &AppState, name: String) -> AppResult<String> {
    read_recording_impl(&state, name)
}

/// A valid recording name is exactly what `list_recordings_impl` hands back: a
/// bare filename living directly in the recordings dir. Anything carrying path
/// separators, `..`, or an absolute prefix differs from its own `file_name()`,
/// so this one comparison rejects every traversal/escape shape with no special
/// cases.
fn is_safe_recording_name(name: &str) -> bool {
    std::path::Path::new(name).file_name() == Some(std::ffi::OsStr::new(name))
}

/// Transport-agnostic body shared by the Tauri command and the headless server.
pub fn read_recording_impl(state: &AppState, name: String) -> AppResult<String> {
    // Confine reads to the recordings dir. The headless server routes client
    // requests here verbatim, so an unchecked `name` ("../../etc/passwd", an
    // absolute path, …) would read arbitrary files the process can reach.
    if !is_safe_recording_name(&name) {
        return Err(AppError::config(
            "invalid_recording_name",
            serde_json::json!({ "name": name }),
        ));
    }
    let path = recording_dir(state).join(&name);
    std::fs::read_to_string(&path).map_err(|e| {
        AppError::other(
            "settings_read_failed",
            serde_json::json!({ "err": e.to_string() }),
        )
    })
}

/// Fixed recordings directory: `<data_dir>/recordings` (`~/.rssh/recordings` on
/// desktop, the app data dir on Android). Not user-configurable — writes go
/// through `recording_path_for` and reads (`list_recordings`, `read_recording`)
/// resolve here, so they can never disagree on where a `.cast` file lives.
pub fn recording_dir(state: &AppState) -> std::path::PathBuf {
    state.data_dir.join("recordings")
}

/// Reduce a user-controlled profile name to a safe filename component:
/// neutralize separators and dots so it can't inject `..` or extra path
/// segments and escape the recordings dir. The write-side mirror of
/// `is_safe_recording_name`.
fn safe_recording_stem(profile_name: &str) -> String {
    profile_name.replace(['/', '\\', '.', ' '], "_")
}

/// Best-effort: ensure the recordings dir exists and is owner-only on Unix.
/// Recordings can hold sensitive terminal output; a 0755 dir (default umask
/// 022) under a 0755 home would leave them readable by other local users. We
/// reapply 0700 each call (matching `secure_key_tmpdir`) in case it was
/// loosened. Errors are swallowed — recording is best-effort end to end
/// (`Recorder::new(...).ok()`), so a dir hiccup must never abort a connection.
fn ensure_recordings_dir(dir: &std::path::Path) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
}

/// Compute the asciicast recording path for a new SSH session: honors
/// `recording_enabled`, ensures the fixed recordings dir exists (owner-only on
/// Unix), and stamps the file with a path-safe profile name + timestamp.
/// `None` when recording is disabled. The single source of truth for where a
/// new `.cast` is born — both desktop `ssh_connect` and the headless server
/// route through here, so they can never build the path differently.
pub fn recording_path_for(
    state: &AppState,
    profile_name: &str,
) -> AppResult<Option<std::path::PathBuf>> {
    let enabled = crate::db::settings::get(&state.db, "recording_enabled")?
        .map(|v| v == "true")
        .unwrap_or(false);
    if !enabled {
        return Ok(None);
    }
    let dir = recording_dir(state);
    ensure_recordings_dir(&dir);
    let name = format!(
        "{}_{}.cast",
        safe_recording_stem(profile_name),
        chrono::Local::now().format("%Y%m%d_%H%M%S")
    );
    Ok(Some(dir.join(name)))
}

#[cfg(test)]
mod tests {
    use super::{
        insert_recent_command, is_safe_recording_name, read_recent_commands, safe_recording_stem,
        RECENT_COMMANDS_KEY,
    };
    use crate::db::Db;
    use crate::secret::open_with_keyring;
    use std::sync::Arc;

    #[test]
    fn recent_commands_survive_reopening_but_stay_out_of_backups_and_sync() {
        use crate::sync::config::{build_payload, read_sync_prefs, ExportMode};

        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(dir.path()).unwrap());
        let open = || {
            open_with_keyring(db.clone(), dir.path(), None)
                .unwrap()
                .store
        };
        let store = open();
        let rows: Vec<_> = (0..1000).map(|i| format!("echo {i}")).collect();
        store
            .set(RECENT_COMMANDS_KEY, &serde_json::to_string(&rows).unwrap())
            .unwrap();
        insert_recent_command(dir.path(), store.as_ref(), "echo private-marker".into()).unwrap();
        drop(store);

        let store = open();
        let saved = read_recent_commands(store.as_ref()).unwrap();
        assert_eq!(saved[0], "echo private-marker");
        assert_eq!(saved[1..], rows[..999]);
        for mode in [
            ExportMode::LocalBackup,
            ExportMode::RemotePush(read_sync_prefs(&db).unwrap()),
        ] {
            let payload = build_payload(&db, store.as_ref(), dir.path(), &mode).unwrap();
            assert!(!payload.to_string().contains("private-marker"));
        }
    }

    #[test]
    fn invalid_recent_commands_are_neither_echoed_nor_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open_in_memory().unwrap());
        let store = open_with_keyring(db, dir.path(), None).unwrap().store;
        let invalid = r#""private-marker""#;
        store.set(RECENT_COMMANDS_KEY, invalid).unwrap();
        let error = insert_recent_command(dir.path(), store.as_ref(), "ls".into()).unwrap_err();
        assert_eq!(error.code(), "recent_commands_invalid");
        assert!(!error.to_string().contains("private-marker"));
        assert_eq!(
            store.get(RECENT_COMMANDS_KEY).unwrap().as_deref(),
            Some(invalid)
        );
    }

    #[test]
    fn accepts_bare_recording_filenames() {
        assert!(is_safe_recording_name("session_20260603_120000.cast"));
        assert!(is_safe_recording_name("my profile_1.cast"));
        assert!(is_safe_recording_name("会话.cast"));
    }

    #[test]
    fn rejects_traversal_and_escapes() {
        // `/`, `..`, and absolute paths escape on every platform. (Backslash is a
        // plain filename char on Unix, so it's intentionally not asserted here.)
        for bad in [
            "",
            ".",
            "..",
            "../secret.cast",
            "../../etc/passwd",
            "sub/dir.cast",
            "/etc/passwd",
            "/abs.cast",
        ] {
            assert!(!is_safe_recording_name(bad), "should reject {bad:?}");
        }
    }

    #[test]
    fn safe_recording_stem_stays_within_recordings_dir() {
        // Whatever a malicious profile name throws at it, the sanitized stem
        // must still pass the read-side guard — i.e. it never grows a path
        // separator or `..` that would escape the recordings dir.
        for evil in [
            "../../etc/passwd",
            "..",
            "sub/dir",
            "back\\slash",
            "with space",
            "normal-name",
        ] {
            let name = format!("{}.cast", safe_recording_stem(evil));
            assert!(
                is_safe_recording_name(&name),
                "stem escaped for {evil:?}: {name:?}"
            );
        }
    }
}
