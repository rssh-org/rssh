//! Headless WebSocket server — a second adapter over the SAME rssh engine the
//! Tauri app uses (INV-4); only the transport differs. It lets the unchanged
//! web frontend run outside Tauri (a browser, or IntelliJ's JCEF) by speaking
//! the wire protocol the IPC shim expects. Gated behind the `server` feature.
//!
//! Protocol (JSON over one WS):
//!   →  { type:"invoke",   id, cmd, args }
//!   ←  { type:"response",  id, ok, result|error }
//!   ←  { type:"event",     event, payload }
//!
//! Each dispatch arm calls the SAME `crate::db::*` / engine function the
//! matching `#[tauri::command]` calls, so there is no behaviour divergence.
//! Wired so far: local PTY + the DB-backed CRUD that populates the GUI.
//! SSH / SFTP / AI follow the identical pattern.

use std::path::Path;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http;
use tokio_tungstenite::tungstenite::Message;

use crate::commands::{incident_report, run_data_dir_task};
use crate::error::{locked, AppError, AppResult};
use crate::models::{
    Credential, Forward, Group, HighlightRule, ProfileInput, SerialProfile, TelnetProfile,
};
use crate::state::{AppState, SessionKind, SessionOwner};
use crate::terminal::pty::{self, PtyOut, PtySink};
use crate::terminal::serial::{self, SerialOut, SerialSink};
use crate::terminal::telnet::{self, TelnetOut, TelnetSink};

type ConnResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// The built frontend, embedded at compile time so the server is self-contained
/// (the IDEA plugin just spawns the binary + points JCEF at `http://127.0.0.1:<port>/`).
/// Requires `npm run build` (→ ../dist) before `cargo build --features server`.
static UI: include_dir::Dir<'_> = include_dir::include_dir!("$CARGO_MANIFEST_DIR/../dist");

/// Construct the engine state exactly like the Tauri app's `setup()` does:
/// open the DB at the shared data dir, open the secret store, run migrations.
/// Both adapters sit on this identical state (INV-3 shared data dir).
fn build_state() -> AppResult<AppState> {
    AppState::open(crate::db::data_dir()?)
}

/// Bind loopback on a random port, print `{"port":..,"token":..}` as a JSON line
/// on stdout (the launcher reads it), then serve until the process is killed.
pub async fn run() -> std::io::Result<()> {
    let state = Arc::new(build_state().map_err(|e| std::io::Error::other(e.to_string()))?);
    let control_service =
        match crate::mcp::control::ControlService::start(state.clone(), "headless").await {
            Ok(service) => Some(service),
            Err(error) => {
                log::warn!("MCP CLI control is unavailable: {error}");
                None
            }
        };
    let token = uuid::Uuid::new_v4().to_string();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    println!("{}", json!({ "port": port, "token": token }));
    {
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
    }

    loop {
        let (stream, _) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                // A transient accept error (ECONNABORTED: peer RST between SYN and
                // accept; EMFILE/ENFILE: fd exhaustion) must NOT tear down the whole
                // headless server. Propagating it `?`→`run()`→`process::exit(1)`
                // would drop every live SSH session and freeze the IDEA tool window.
                // Log and keep serving. The short backoff stops a hot spin under fd
                // exhaustion (accept would otherwise fail-and-retry at 100% CPU
                // until an fd frees up).
                log::warn!("rssh-server: accept failed (continuing): {e}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        let expected = token.clone();
        let state = state.clone();
        let control = control_service
            .as_ref()
            .map(|service| service.control.clone());
        tokio::spawn(async move {
            if let Err(e) = handle_conn(stream, expected, state, control).await {
                log::warn!("rssh-server: connection ended: {e}");
            }
        });
    }
}

async fn handle_conn(
    stream: TcpStream,
    expected: String,
    state: Arc<AppState>,
    control: Option<Arc<crate::mcp::control::Control>>,
) -> ConnResult {
    // Sniff the request without consuming it (peek): a WebSocket upgrade takes the
    // ws path below; any other GET is served the embedded frontend over HTTP, so a
    // single port serves both the UI and the IPC socket.
    let mut sniff = [0u8; 2048];
    let n = stream.peek(&mut sniff).await?;
    let head = String::from_utf8_lossy(&sniff[..n]).to_string();
    if !head.to_ascii_lowercase().contains("upgrade: websocket") {
        return serve_static(stream).await.map_err(Into::into);
    }

    // Loopback bind + per-launch token are the guard (INV-3). Browsers can't set
    // headers on a WS, so the token rides the query string: ws://..:port/?token=..
    let ws = tokio_tungstenite::accept_hdr_async(stream, move |req: &Request, resp: Response| {
        let ok = req
            .uri()
            .query()
            .and_then(query_token)
            .map(|t| t == expected)
            .unwrap_or(false);
        if ok {
            Ok(resp)
        } else {
            let err: ErrorResponse = http::Response::builder()
                .status(http::StatusCode::UNAUTHORIZED)
                .body(Some("invalid token".to_string()))
                .unwrap();
            Err(err)
        }
    })
    .await?;

    let (mut ws_tx, mut ws_rx) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let connection_owner = SessionOwner::Headless(uuid::Uuid::new_v4());
    let _control_registration = if let Some(control) = control {
        let events = tx.clone();
        match control.register(
            connection_owner.clone(),
            "RSSH browser / JetBrains".into(),
            Arc::new(move |event, payload| {
                events
                    .send(Message::Text(
                        json!({"type":"event", "event":event, "payload":payload}).to_string(),
                    ))
                    .is_ok()
            }),
        ) {
            Ok(()) => Some(ControlRegistration {
                control,
                owner: connection_owner.clone(),
            }),
            Err(error) => {
                // CLI bootstrap is optional; losing it must not reject an
                // already authenticated browser or JetBrains frontend.
                log::warn!("rssh-server: CLI control registration failed; continuing WebSocket service: {error}");
                None
            }
        }
    } else {
        None
    };
    // Broadcasts "connection gone" to in-flight invoke tasks. A task blocked on a
    // frontend response (SSH auth / passphrase / host-key prompt) would otherwise
    // wait forever after the socket drops — the headless emit is a sink no-op, so
    // no reply ever comes. On close we flip this; each task selects against it,
    // gets dropped, and its RAII guard releases the waiter + SSH handle. Aborting
    // the writer alone never touches those blocked dispatch tasks.
    let (shutdown_tx, _) = tokio::sync::watch::channel(false);

    // Single writer task: serializes responses + pushed events onto the socket.
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if ws_tx.send(m).await.is_err() {
                break;
            }
        }
    });

    while let Some(msg) = ws_rx.next().await {
        // `break`, NOT `?`: an abnormal close (TCP reset, protocol error, JCEF
        // process killed) yields `Some(Err(_))`. Returning early here would skip
        // the cleanup below, leaving SSH prompt workers parked forever. Break so
        // every exit path — clean or abnormal — runs the shutdown + waiter-clear.
        let msg = match msg {
            Ok(m) => m,
            Err(_) => break,
        };
        if !(msg.is_text() || msg.is_binary()) {
            continue;
        }
        let data = msg.into_data();
        let req: Value = match serde_json::from_slice(&data) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if req.get("type").and_then(Value::as_str) != Some("invoke") {
            continue;
        }
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let cmd = req
            .get("cmd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let args = req.get("args").cloned().unwrap_or_else(|| json!({}));

        // Each invoke runs concurrently: a slow ssh_connect must not block the
        // ssh_auth_respond on the SAME connection that unblocks its auth prompt.
        let state = state.clone();
        let tx = tx.clone();
        let owner = connection_owner.clone();
        let mut shutdown = shutdown_tx.subscribe();
        tokio::spawn(async move {
            tokio::select! {
                // Connection closed mid-flight: drop the dispatch future so its
                // RAII guards clean up. There's no reply to send — socket is gone.
                _ = shutdown.changed() => {}
                resp = dispatch_async(&state, &owner, &cmd, args, &tx) => {
                    let resp = match resp {
                        Ok(result) => json!({ "type": "response", "id": id, "ok": true, "result": result }),
                        Err(error) => json!({ "type": "response", "id": id, "ok": false, "error": error }),
                    };
                    let _ = tx.send(Message::Text(resp.to_string()));
                }
            }
        });
    }

    // Connection closed: stop its dispatch work, make its event sink fail, then
    // close resources and prompt waiters owned by this websocket. Other websocket
    // connections and native windows share AppState, so global waiter cleanup would
    // incorrectly cancel their in-flight SSH handshakes.
    let _ = shutdown_tx.send(true);
    drop(_control_registration);
    writer.abort();
    let _ = writer.await;
    crate::commands::lifecycle::close_owner(&state, &connection_owner);
    if let Err(error) = state.aws_auth.cancel_owner(&connection_owner).await {
        log::warn!("Failed to cancel disconnected AWS authorization: {error}");
    }
    Ok(())
}

struct ControlRegistration {
    control: Arc<crate::mcp::control::Control>,
    owner: SessionOwner,
}

impl Drop for ControlRegistration {
    fn drop(&mut self) {
        self.control.unregister(&self.owner);
    }
}

/// Synchronous command dispatch. Each arm mirrors the matching `#[tauri::command]`.
fn dispatch(
    state: &AppState,
    owner: &SessionOwner,
    cmd: &str,
    args: Value,
    tx: &mpsc::UnboundedSender<Message>,
) -> Result<Value, Value> {
    match cmd {
        // ---- profiles ----
        "list_profiles" => ok(crate::db::profile::list(&state.db)),
        "get_profile" => ok(crate::db::profile::get(
            &state.db,
            &arg::<String>(&args, "id")?,
        )),
        "create_profile" => ok(crate::commands::profile::create_profile(
            state,
            arg::<ProfileInput>(&args, "profile")?,
        )),
        "update_profile" => ok(crate::commands::profile::update_profile(
            state,
            arg::<ProfileInput>(&args, "profile")?,
            arg(&args, "previous")?,
        )),
        "delete_profile" => ok(crate::db::profile::delete(
            &state.db,
            &arg::<String>(&args, "id")?,
        )),
        "ssh_algorithm_catalog" => ok(Ok::<_, AppError>(crate::ssh::algorithms::catalog())),
        // List the local shells the host offers (pure engine, no UI).
        "refresh_shells" => ok(crate::commands::pty::refresh_shells()),

        // ---- dynamic discovery sources (CLI probes live in dispatch_async) ----
        "list_discovery_tags" => ok(crate::commands::discovery::list_discovery_tags(state)),
        "list_dynamic_discovery_sources" => ok(
            crate::commands::discovery::list_dynamic_discovery_sources(state),
        ),

        // ---- credentials (secret via SecretStore, metadata via DB) ----
        "list_credentials" => ok(crate::db::credential::list(&state.db)),
        "get_credential" => {
            let id: String = arg(&args, "id")?;
            let mut cred = crate::db::credential::get(&state.db, &id).map_err(err_value)?;
            cred.secret = state
                .secret_store
                .get(&crate::secret::cred_secret_key(&id))
                .map_err(err_value)?;
            ok::<Credential>(Ok(cred))
        }
        "create_credential" => {
            let c: Credential = arg(&args, "credential")?;
            crate::db::credential::insert(&state.db, &c).map_err(err_value)?;
            save_cred_secret(state, &c).map(|_| Value::Null)
        }
        "update_credential" => {
            let c: Credential = arg(&args, "credential")?;
            crate::db::credential::update(&state.db, &c).map_err(err_value)?;
            save_cred_secret(state, &c).map(|_| Value::Null)
        }
        "delete_credential" => {
            let id: String = arg(&args, "id")?;
            crate::db::credential::delete(&state.db, &id).map_err(err_value)?;
            state
                .secret_store
                .delete(&crate::secret::cred_secret_key(&id))
                .map_err(err_value)?;
            Ok(Value::Null)
        }

        // ---- groups ----
        "list_groups" => ok(crate::db::group::list(&state.db)),
        "create_group" => ok(crate::db::group::insert(
            &state.db,
            &arg::<Group>(&args, "group")?,
        )),
        "update_group" => ok(crate::db::group::update(
            &state.db,
            &arg::<Group>(&args, "group")?,
        )),
        "delete_group" => ok(crate::db::group::delete(
            &state.db,
            &arg::<String>(&args, "id")?,
        )),

        // ---- forwards (CRUD; active start/stop need SSH — deferred) ----
        "list_forwards" => ok(crate::db::forward::list(&state.db)),
        "get_forward" => ok(crate::db::forward::get(
            &state.db,
            &arg::<String>(&args, "id")?,
        )),
        "create_forward" => ok(crate::db::forward::insert(
            &state.db,
            &arg::<Forward>(&args, "forward")?,
        )),
        "update_forward" => ok(crate::db::forward::update(
            &state.db,
            &arg::<Forward>(&args, "forward")?,
        )),
        "delete_forward" => ok(crate::db::forward::delete(
            &state.db,
            &arg::<String>(&args, "id")?,
        )),

        // ---- plugins (JCEF hosts the UI but has no asset protocol, so iframe
        //      loading is unavailable there; registry + exec still work) ----
        "plugins_root" => ok(Ok::<_, AppError>(
            crate::commands::plugin::plugins_dir(state)
                .to_string_lossy()
                .into_owned(),
        )),
        "install_plugin" => {
            use base64::{engine::general_purpose::STANDARD, Engine};
            let b64: String = arg(&args, "base64Zip")?;
            // Same region-button contract as the Tauri command — passing None
            // here would silently skip the area mismatch validation.
            let area = optional_string_arg(&args, "area")?;
            crate::commands::plugin::ensure_zip_b64_within_cap(&b64).map_err(err_value)?;
            let bytes = STANDARD.decode(b64.trim()).map_err(|e| {
                err_value(AppError::config(
                    "crypto_base64_decode_failed",
                    json!({ "err": e.to_string() }),
                ))
            })?;
            ok(crate::commands::plugin::install_impl(
                state,
                &bytes,
                area.as_deref(),
            ))
        }
        "list_plugins" => ok(crate::db::plugin::list(&state.db)),
        "set_plugin_enabled" => {
            let id: String = arg(&args, "id")?;
            let enabled: bool = arg(&args, "enabled")?;
            ok(crate::db::plugin::set_enabled(&state.db, &id, enabled))
        }
        "set_plugin_order" => {
            let ids: Vec<String> = arg(&args, "ids")?;
            ok(crate::db::plugin::set_order(&state.db, &ids))
        }
        "uninstall_plugin" => {
            let id: String = arg(&args, "id")?;
            ok(crate::commands::plugin::uninstall_impl(state, &id))
        }

        // ---- settings / snippets / highlights ----
        "get_setting" => {
            let key: String = arg(&args, "key")?;
            if crate::secret::is_secret_setting(&key) {
                ok(state.secret_store.get(&crate::secret::setting_key(&key)))
            } else {
                ok(crate::db::settings::get(&state.db, &key))
            }
        }
        "set_setting" => {
            let key: String = arg(&args, "key")?;
            let value: String = arg(&args, "value")?;
            let r = if crate::secret::is_secret_setting(&key) {
                if value.is_empty() {
                    state.secret_store.delete(&crate::secret::setting_key(&key))
                } else {
                    state
                        .secret_store
                        .set(&crate::secret::setting_key(&key), &value)
                }
            } else {
                crate::db::settings::set(&state.db, &key, &value)
            };
            ok(r)
        }
        "command_block_list_redact_rules" => {
            ok(crate::commands::command_block::list_redact_rules(&state.db))
        }
        "command_block_save_redact_rule" => ok(crate::commands::command_block::save_redact_rule(
            &state.db,
            &crate::db::command_block_redact_rule::RedactRuleRow {
                id: arg(&args, "id")?,
                pattern: arg(&args, "pattern")?,
                replacement: arg(&args, "replacement")?,
            },
        )),
        "command_block_delete_redact_rule" => {
            ok(crate::commands::command_block::delete_redact_rule(
                &state.db,
                &arg::<String>(&args, "id")?,
            ))
        }
        "set_sync_auto_pull" => ok(crate::commands::sync::set_sync_auto_pull_impl(
            state,
            arg(&args, "provider")?,
            arg(&args, "enabled")?,
            arg(&args, "password")?,
        )),
        "get_sync_auto_pull_status" => {
            ok(crate::commands::sync::get_sync_auto_pull_status_impl(state))
        }
        "list_highlights" => ok(crate::db::highlight::list(&state.db)),
        "add_highlight" => ok(crate::db::highlight::insert(
            &state.db,
            &arg::<HighlightRule>(&args, "rule")?,
        )),
        "remove_highlight" => ok(crate::db::highlight::delete_by_keyword(
            &state.db,
            &arg::<String>(&args, "keyword")?,
        )),
        "update_highlight" => ok(crate::db::highlight::update(
            &state.db,
            &arg::<String>(&args, "oldKeyword")?,
            &arg::<HighlightRule>(&args, "rule")?,
        )),
        "reset_highlights" => ok(crate::db::highlight::reset_defaults(&state.db)),
        "secret_backend" => Ok(json!(state.secret_store.backend_name())),

        // ---- local PTY ----
        "list_shells" => Ok(json!(pty::available_shells())),
        "pty_spawn" => {
            let cols = checked_u16_arg(&args, "cols", 80)?;
            let rows = checked_u16_arg(&args, "rows", 24)?;
            let requested_id = optional_string_arg(&args, "sessionId")?;
            let session_id =
                crate::commands::lifecycle::resolve_session_id(requested_id).map_err(err_value)?;
            let reservation = crate::commands::lifecycle::reserve_resource(
                state,
                &session_id,
                SessionKind::Pty,
                owner.clone(),
            )
            .map_err(err_value)?;
            let shell = crate::db::settings::get(&state.db, "local_shell")
                .ok()
                .flatten()
                .filter(|s| !s.is_empty());
            let tx = tx.clone();
            let sink: PtySink = Arc::new(move |id: &str, out: PtyOut| {
                let msg = match out {
                    PtyOut::Data(b) => {
                        json!({ "type": "event", "event": format!("pty:data:{id}"), "payload": crate::emitter::b64_payload(&b) })
                    }
                    PtyOut::Close => {
                        json!({ "type": "event", "event": format!("pty:close:{id}"), "payload": Value::Null })
                    }
                };
                let _ = tx.send(Message::Text(msg.to_string()));
            });
            let (id, handle) =
                pty::spawn(session_id, cols, rows, sink, shell).map_err(err_value)?;
            reservation
                .activate_returned(&id, crate::commands::lifecycle::ReadySession::Pty(handle))
                .map_err(err_value)?;
            Ok(json!(id))
        }
        "pty_write" => {
            let sid: String = arg(&args, "sessionId")?;
            let data: Vec<u8> = arg(&args, "data")?;
            let handle = locked(&state.pty_sessions)
                .map_err(err_value)?
                .get(&sid)
                .cloned();
            match handle {
                Some(h) => h.write(&data).map(|_| Value::Null).map_err(err_value),
                None => Err(json!("pty_not_found")),
            }
        }
        "pty_resize" => {
            let sid: String = arg(&args, "sessionId")?;
            let cols = checked_u16_arg(&args, "cols", 80)?;
            let rows = checked_u16_arg(&args, "rows", 24)?;
            let handle = locked(&state.pty_sessions)
                .map_err(err_value)?
                .get(&sid)
                .cloned();
            match handle {
                Some(h) => h.resize(cols, rows).map(|_| Value::Null).map_err(err_value),
                None => Err(json!("pty_not_found")),
            }
        }
        "pty_close" => {
            let sid: String = arg(&args, "sessionId")?;
            crate::commands::lifecycle::close_resource(state, &sid, SessionKind::Pty, owner)
                .map_err(err_value)?;
            Ok(Value::Null)
        }

        // ---- telnet (open lives in dispatch_async — blocking DNS+connect) ----
        "telnet_write" => {
            let sid: String = arg(&args, "sessionId")?;
            let data: Vec<u8> = arg(&args, "data")?;
            let handle = locked(&state.telnet_sessions)
                .map_err(err_value)?
                .get(&sid)
                .cloned();
            match handle {
                Some(h) => h.write(&data).map(|_| Value::Null).map_err(err_value),
                None => Err(json!("telnet_not_found")),
            }
        }
        "telnet_write_line" => {
            let sid: String = arg(&args, "sessionId")?;
            let text: String = arg(&args, "text")?;
            let handle = locked(&state.telnet_sessions)
                .map_err(err_value)?
                .get(&sid)
                .cloned();
            match handle {
                Some(h) => h.write_line(&text).map(|_| Value::Null).map_err(err_value),
                None => Err(json!("telnet_not_found")),
            }
        }
        "telnet_resize" => {
            let sid: String = arg(&args, "sessionId")?;
            let cols = checked_u16_arg(&args, "cols", 80)?;
            let rows = checked_u16_arg(&args, "rows", 24)?;
            let handle = locked(&state.telnet_sessions)
                .map_err(err_value)?
                .get(&sid)
                .cloned();
            match handle {
                Some(h) => h.resize(cols, rows).map(|_| Value::Null).map_err(err_value),
                None => Err(json!("telnet_not_found")),
            }
        }
        "telnet_close" => {
            let sid: String = arg(&args, "sessionId")?;
            crate::commands::lifecycle::close_resource(state, &sid, SessionKind::Telnet, owner)
                .map_err(err_value)?;
            Ok(Value::Null)
        }

        // ---- telnet profiles (CRUD; peer of serial profiles) ----
        "list_telnet_profiles" => ok(crate::telnet_profile::list_metadata(&state.db)),
        "get_telnet_profile" => {
            let id: String = arg(&args, "id")?;
            let profile =
                crate::telnet_profile::get_full(&state.db, state.secret_store.as_ref(), &id)
                    .map_err(err_value)?;
            Ok(json!(profile))
        }
        "create_telnet_profile" => {
            let profile: TelnetProfile = arg(&args, "profile")?;
            let intent = crate::telnet_profile::LoginScriptIntent::from_profile(&profile);
            crate::telnet_profile::upsert(&state.db, state.secret_store.as_ref(), &profile, intent)
                .map_err(err_value)?;
            Ok(Value::Null)
        }
        "update_telnet_profile" => {
            let profile: TelnetProfile = arg(&args, "profile")?;
            let update: Option<crate::telnet_profile::LoginScriptUpdate> =
                arg(&args, "loginScriptUpdate")?;
            let intent =
                crate::telnet_profile::LoginScriptIntent::from_update_profile(&profile, update);
            crate::telnet_profile::update(&state.db, state.secret_store.as_ref(), &profile, intent)
                .map_err(err_value)?;
            Ok(Value::Null)
        }
        "delete_telnet_profile" => {
            let id: String = arg(&args, "id")?;
            crate::telnet_profile::delete(&state.db, state.secret_store.as_ref(), &id)
                .map_err(err_value)?;
            Ok(Value::Null)
        }

        // ---- serial profiles (CRUD; peer of forwards) ----
        "list_serial_profiles" => ok(crate::db::serial_profile::list(&state.db)),
        "get_serial_profile" => ok(crate::db::serial_profile::get(
            &state.db,
            &arg::<String>(&args, "id")?,
        )),
        "create_serial_profile" => ok(crate::db::serial_profile::insert(
            &state.db,
            &arg::<SerialProfile>(&args, "profile")?,
        )),
        "update_serial_profile" => ok(crate::db::serial_profile::update(
            &state.db,
            &arg::<SerialProfile>(&args, "profile")?,
        )),
        "delete_serial_profile" => ok(crate::db::serial_profile::delete(
            &state.db,
            &arg::<String>(&args, "id")?,
        )),

        // ---- recordings (asciicast playback) ----
        "list_recordings" => ok(crate::commands::settings::list_recordings_impl(state)),
        "read_recording" => ok(crate::commands::settings::read_recording_impl(
            state,
            arg(&args, "name")?,
        )),

        "read_default_key_file" => ok(crate::commands::profile::read_default_key_file(arg(
            &args, "name",
        )?)),

        // ---- config import/export (JSON-string core; the *_to_file / *_from_file
        //      dialog variants are handled browser-side by the IPC shim) ----
        "export_config" => ok(crate::commands::sync::export_config_impl(state)),

        // ---- port forwarding: stop + live stats (start is async, see dispatch_async) ----
        "forward_stop" => {
            let active_id: String = arg(&args, "activeId")?;
            match crate::commands::lifecycle::close_resource(
                state,
                &active_id,
                SessionKind::Forward,
                owner,
            )
            .map_err(err_value)
            {
                Ok(()) => Ok(Value::Null),
                Err(_) => Err(json!("fwd_not_found")),
            }
        }
        "forward_stats" => {
            let active_id: String = arg(&args, "activeId")?;
            ok(crate::commands::forward::forward_stats_impl(
                state, owner, active_id,
            ))
        }

        // ---- CLI: PATH-based status; install is host-managed in embedded mode ----
        "get_runtime_capabilities" => ok(Ok::<_, AppError>(
            crate::platform::runtime::RuntimeCapabilities::headless(),
        )),
        "set_back_navigation_enabled" => {
            let _: bool = arg(&args, "enabled")?;
            Ok(Value::Null)
        }
        "cli_status" => ok(Ok::<_, AppError>(crate::cli::cli_status_headless())),
        "cli_install" => Err(json!("cli_install_not_applicable_embedded")),

        // ---- AI: audit save to a server-side path ----
        "ai_audit_save" => {
            let tab_id: String = arg(&args, "tabId")?;
            let file_path: String = arg(&args, "filePath")?;
            let audit = crate::ai::commands::ai_audit_handle(
                state,
                &tab_id,
                owner,
                args.get("instanceId").and_then(Value::as_str),
            )
            .map_err(err_value)?;
            let g = audit.lock().map_err(|_| err_value(AppError::Lock))?;
            g.save_to_file(&std::path::PathBuf::from(file_path))
                .map_err(|error| err_value(error.into()))?;
            Ok(Value::Null)
        }
        // `getVersion()` (@tauri-apps/api/app) → plugin:app|version. Desktop has
        // the Tauri app plugin; headless answers with the crate version (synced
        // across manifests at release) so About + update checks work embedded.
        "plugin:app|version" => Ok(json!(env!("CARGO_PKG_VERSION"))),

        other => Err(json!(format!("unknown command: {other}"))),
    }
}

/// Async dispatch: the `async` commands (ssh / sftp / ai) live here; everything
/// else falls through to the sync `dispatch`. Mirrors the matching commands.
async fn dispatch_async(
    state: &Arc<AppState>,
    owner: &SessionOwner,
    cmd: &str,
    args: Value,
    tx: &mpsc::UnboundedSender<Message>,
) -> Result<Value, Value> {
    match cmd {
        "list_incident_reports" => run_report_query(state, incident_report::list).await,
        "load_incident_report" => {
            let id: String = arg(&args, "id")?;
            run_report_query(state, move |dir| incident_report::load(dir, &id)).await
        }
        "select_incident_report" => {
            let id: String = arg(&args, "id")?;
            run_report_query(state, move |dir| incident_report::select(dir, &id)).await
        }
        "delete_incident_report" => {
            let id: String = arg(&args, "id")?;
            run_report_query(state, move |dir| incident_report::delete(dir, &id)).await
        }
        "capture_incident_excerpt" => {
            let excerpt = arg(&args, "excerpt")?;
            let target = arg(&args, "target")?;
            let default_title: String = arg(&args, "defaultTitle")?;
            run_report_query(state, move |dir| {
                incident_report::capture(dir, &excerpt, target, &default_title)
            })
            .await
        }
        "update_incident_report" => {
            let id: String = arg(&args, "id")?;
            let content: String = arg(&args, "content")?;
            let previous_content: String = arg(&args, "previousContent")?;
            run_report_query(state, move |dir| {
                incident_report::update(dir, &id, &content, &previous_content)
            })
            .await
        }
        "load_snippets" => ok(crate::commands::settings::load_snippets(state).await),
        "save_snippets" => {
            ok(crate::commands::settings::save_snippets(state, arg(&args, "snippets")?).await)
        }
        "update_snippet" => ok(crate::commands::settings::update_snippet(
            state,
            arg(&args, "index")?,
            arg(&args, "previous")?,
            arg(&args, "snippet")?,
        )
        .await),
        "load_recent_commands" => ok(crate::commands::settings::load_recent_commands(state).await),
        "record_recent_command" => ok(crate::commands::settings::record_recent_command(
            state,
            arg(&args, "command")?,
        )
        .await),
        "save_discovery_tags" => ok(crate::commands::discovery::save_discovery_tags(
            state,
            arg(&args, "tags")?,
            arg(&args, "expectedTags")?,
        )
        .await),
        "match_discovery_tags" => ok(crate::commands::discovery::match_discovery_tags(
            arg(&args, "patterns")?,
            arg(&args, "names")?,
        )
        .await),
        "save_dynamic_discovery_sources" => ok(
            crate::commands::discovery::save_dynamic_discovery_sources_for_owner(
                state.clone(),
                arg(&args, "sources")?,
                owner.clone(),
                arg(&args, "authCommit")?,
                arg(&args, "expectedSources")?,
            )
            .await,
        ),
        "get_aws_connection_preferences" => {
            ok(crate::commands::discovery::get_aws_connection_preferences(
                state,
                arg(&args, "targets")?,
            )
            .await)
        }
        "save_aws_connection_preference" => {
            ok(crate::commands::discovery::save_aws_connection_preference(
                state,
                arg(&args, "target")?,
                arg(&args, "ssh")?,
                arg(&args, "otherTargets")?,
            )
            .await)
        }
        "dynamic_discovery_tool_status" => ok(
            crate::commands::discovery::dynamic_discovery_tool_status(arg(&args, "platform")?)
                .await,
        ),
        "list_dynamic_discovery_contexts" => ok(
            crate::commands::discovery::list_dynamic_discovery_contexts(arg(&args, "platform")?)
                .await,
        ),
        "discover_dynamic_targets" => ok(crate::commands::discovery::discover_dynamic_targets(
            state,
            arg(&args, "sourceId")?,
        )
        .await),
        "aws_signin_status" => ok(crate::commands::aws_signin::aws_signin_status(
            state,
            arg(&args, "sourceId")?,
        )
        .await),
        "aws_signin_start" => ok(crate::commands::aws_signin::aws_signin_start(
            owner.clone(),
            state,
            arg(&args, "sourceId")?,
            arg(&args, "region")?,
        )
        .await),
        "aws_signin_complete" => ok(crate::commands::aws_signin::aws_signin_complete(
            owner.clone(),
            state,
            arg(&args, "sourceId")?,
            arg(&args, "loginId")?,
            arg(&args, "code")?,
        )
        .await),
        "aws_signin_cancel" => ok(crate::commands::aws_signin::aws_signin_cancel(
            owner.clone(),
            state,
            arg(&args, "sourceId")?,
            arg(&args, "loginId")?,
        )
        .await),
        "aws_signin_logout" => ok(crate::commands::aws_signin::aws_signin_logout(
            state,
            arg(&args, "sourceId")?,
        )
        .await),
        "aws_ssm_open" => ok(crate::commands::aws_ssm::aws_ssm_open(
            headless_host(state, tx),
            owner.clone(),
            state,
            arg(&args, "sourceId")?,
            arg(&args, "region")?,
            arg(&args, "instanceId")?,
            arg(&args, "accountId")?,
            checked_u16_arg(&args, "cols", 80)?,
            checked_u16_arg(&args, "rows", 24)?,
            optional_string_arg(&args, "sessionId")?,
        )
        .await),
        "aws_ssh_connect" => ok(crate::commands::session::ssh_connect(
            headless_host(state, tx),
            owner.clone(),
            state,
            crate::commands::session::SshTarget::Aws(arg(&args, "target")?),
            optional_string_arg(&args, "logSessionId")?,
            u32::from(checked_u16_arg(&args, "cols", 80)?),
            u32::from(checked_u16_arg(&args, "rows", 24)?),
            optional_string_arg(&args, "sessionId")?,
        )
        .await),
        "aws_ssm_write" => ok(crate::commands::aws_ssm::aws_ssm_write(
            owner.clone(),
            state,
            arg(&args, "sessionId")?,
            arg(&args, "data")?,
        )),
        "aws_ssm_resize" => ok(crate::commands::aws_ssm::aws_ssm_resize(
            owner.clone(),
            state,
            arg(&args, "sessionId")?,
            checked_u16_arg(&args, "cols", 80)?,
            checked_u16_arg(&args, "rows", 24)?,
        )),
        "aws_ssm_close" => ok(crate::commands::aws_ssm::aws_ssm_close(
            owner.clone(),
            state,
            arg(&args, "sessionId")?,
        )
        .await),
        "pty_spawn_connector" => ok(crate::commands::pty::pty_spawn_connector(
            headless_host(state, tx),
            owner.clone(),
            state,
            checked_u16_arg(&args, "cols", 80)?,
            checked_u16_arg(&args, "rows", 24)?,
            arg(&args, "spec")?,
            optional_string_arg(&args, "sessionId")?,
        )),
        "mcp_start" => ok(crate::mcp::start(state.clone(), owner.clone()).await),
        "mcp_status" => ok(crate::mcp::status(state, owner)),
        "mcp_stop" => ok(crate::mcp::stop(state, owner)),
        "mcp_register_session" => {
            let tx = tx.clone();
            let sink = Arc::new(move |event: &str, payload: Value| {
                tx.send(Message::Text(
                    json!({"type":"event", "event":event, "payload":payload}).to_string(),
                ))
                .is_ok()
            });
            ok(rssh_core::agent::register_session(
                state,
                owner,
                sink,
                arg(&args, "sessionId")?,
                arg(&args, "tabId")?,
                arg(&args, "label")?,
            ))
        }
        "mcp_unregister_session" => ok(rssh_core::agent::unregister_session(
            state,
            owner,
            &arg::<String>(&args, "sessionId")?,
        )),
        "mcp_accept_session" => ok(rssh_core::agent::accept_session(
            state,
            headless_host(state, tx),
            owner,
            &arg::<String>(&args, "requestId")?,
            arg(&args, "shell")?,
        )
        .await),
        "mcp_session_ready" => ok(rssh_core::agent::session_ready(
            state,
            owner,
            &arg::<String>(&args, "requestId")?,
            &arg::<String>(&args, "instanceId")?,
        )),
        "mcp_reject_session" => ok(rssh_core::agent::reject_session(
            state,
            owner,
            &arg::<String>(&args, "requestId")?,
        )),
        // ---- orphan-session reap on (re)mount: the server outlives a page reload,
        //      so stale ssh/sftp/forward/pty from before the reload get cleaned ----
        "reconcile_sessions" => {
            let active_ids: Vec<String> = args
                .get("activeIds")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            ok(crate::commands::lifecycle::reconcile_sessions_impl(state, owner, active_ids).await)
        }
        "session_cleanup_status" => ok(crate::commands::lifecycle::session_cleanup_status(
            owner.clone(),
            state,
            arg(&args, "sessionIds")?,
        )),

        // ---- serial console ----
        "serial_get_capabilities" => Ok(json!(crate::commands::serial::serial_get_capabilities(
            state
        )
        .await
        .map_err(err_value)?)),
        "serial_list_ports" => Ok(json!(crate::commands::serial::serial_list_ports(state)
            .await
            .map_err(err_value)?)),
        "serial_open" => {
            let port: String = arg(&args, "port")?;
            let config: serial::SerialConfig = arg(&args, "config")?;
            let requested_id = optional_string_arg(&args, "sessionId")?;
            let session_id =
                crate::commands::lifecycle::resolve_session_id(requested_id).map_err(err_value)?;
            let reservation = crate::commands::lifecycle::reserve_resource(
                state,
                &session_id,
                SessionKind::Serial,
                owner.clone(),
            )
            .map_err(err_value)?;
            let tx = tx.clone();
            let sink: SerialSink = Arc::new(move |id: &str, out: SerialOut| {
                let msg = match out {
                    SerialOut::Data(b) => {
                        json!({ "type": "event", "event": format!("serial:data:{id}"), "payload": crate::emitter::b64_payload(&b) })
                    }
                    SerialOut::Close => {
                        json!({ "type": "event", "event": format!("serial:close:{id}"), "payload": Value::Null })
                    }
                };
                let _ = tx.send(Message::Text(msg.to_string()));
            });
            let operation = reservation.pending_operation().map_err(err_value)?;
            let opened = serial::open_resource(
                state.serial_backend.clone(),
                session_id,
                &port,
                config,
                sink,
                operation,
            )
            .await
            .map_err(err_value)?;
            let id = opened
                .activate(|id, handle| {
                    reservation.activate_returned(
                        id,
                        crate::commands::lifecycle::ReadySession::Serial(handle),
                    )
                })
                .await
                .map_err(err_value)?;
            Ok(json!(id))
        }
        "serial_write" => {
            let sid: String = arg(&args, "sessionId")?;
            let data: Vec<u8> = arg(&args, "data")?;
            let handle = locked(&state.serial_sessions)
                .map_err(err_value)?
                .get(&sid)
                .cloned();
            match handle {
                Some(h) => h.write(&data).await.map(|_| Value::Null).map_err(err_value),
                None => Err(json!("serial_not_found")),
            }
        }
        "serial_close" => {
            let sid: String = arg(&args, "sessionId")?;
            crate::commands::lifecycle::close_resource_and_wait(
                state,
                &sid,
                SessionKind::Serial,
                owner,
            )
            .await
            .map_err(err_value)?;
            Ok(Value::Null)
        }
        "serial_set_dtr" => {
            let sid: String = arg(&args, "sessionId")?;
            let level: bool = arg(&args, "level")?;
            let handle = locked(&state.serial_sessions)
                .map_err(err_value)?
                .get(&sid)
                .cloned();
            match handle {
                Some(h) => h
                    .set_dtr(level)
                    .await
                    .map(|_| Value::Null)
                    .map_err(err_value),
                None => Err(json!("serial_not_found")),
            }
        }
        "serial_set_rts" => {
            let sid: String = arg(&args, "sessionId")?;
            let level: bool = arg(&args, "level")?;
            let handle = locked(&state.serial_sessions)
                .map_err(err_value)?
                .get(&sid)
                .cloned();
            match handle {
                Some(h) => h
                    .set_rts(level)
                    .await
                    .map(|_| Value::Null)
                    .map_err(err_value),
                None => Err(json!("serial_not_found")),
            }
        }
        "serial_send_break" => {
            let sid: String = arg(&args, "sessionId")?;
            let handle = locked(&state.serial_sessions)
                .map_err(err_value)?
                .get(&sid)
                .cloned();
            match handle {
                Some(h) => h.send_break().await.map(|_| Value::Null).map_err(err_value),
                None => Err(json!("serial_not_found")),
            }
        }

        "ssh_connect" => ssh_connect(state, owner, args, tx).await,
        // Async like the Tauri command, for the same reason: DNS + TCP connect
        // can block up to 10s per address and must not stall the ws event loop.
        "telnet_open" => {
            let host: String = arg(&args, "host")?;
            let port = checked_u16_arg(&args, "port", 23)?;
            let cols = checked_u16_arg(&args, "cols", 80)?;
            let rows = checked_u16_arg(&args, "rows", 24)?;
            let input_newline = match args.get("inputNewline") {
                None | Some(Value::Null) => "crlf".to_owned(),
                Some(Value::String(value)) => value.clone(),
                Some(_) => {
                    return Err(err_value(AppError::config(
                        "telnet_profile_invalid",
                        json!({ "field": "input_newline" }),
                    )))
                }
            };
            let requested_id = optional_string_arg(&args, "sessionId")?;
            let session_id =
                crate::commands::lifecycle::resolve_session_id(requested_id).map_err(err_value)?;
            let reservation = crate::commands::lifecycle::reserve_resource(
                state,
                &session_id,
                SessionKind::Telnet,
                owner.clone(),
            )
            .map_err(err_value)?;
            let tx = tx.clone();
            let sink: TelnetSink = Arc::new(move |id: &str, out: TelnetOut| {
                let msg = match out {
                    TelnetOut::Data(b) => {
                        json!({ "type": "event", "event": format!("telnet:data:{id}"), "payload": crate::emitter::b64_payload(&b) })
                    }
                    TelnetOut::RemoteEcho(enabled) => {
                        json!({ "type": "event", "event": format!("telnet:echo:{id}"), "payload": enabled })
                    }
                    TelnetOut::Close => {
                        json!({ "type": "event", "event": format!("telnet:close:{id}"), "payload": Value::Null })
                    }
                };
                let _ = tx.send(Message::Text(msg.to_string()));
            });
            let spawn_session_id = session_id.clone();
            let opened = tokio::task::spawn_blocking(move || {
                telnet::open(
                    spawn_session_id,
                    &host,
                    port,
                    cols,
                    rows,
                    &input_newline,
                    sink,
                )
            })
            .await
            // Same coded error as the desktop command, so errMsg() can
            // translate it; a bare JoinError string has no protocol prefix.
            .map_err(|e| {
                err_value(AppError::other(
                    "task_join_failed",
                    json!({ "err": e.to_string() }),
                ))
            });
            let (id, handle) = match opened {
                Ok(result) => result.map_err(err_value)?,
                Err(e) => return Err(e),
            };
            reservation
                .activate_returned(
                    &id,
                    crate::commands::lifecycle::ReadySession::Telnet(handle),
                )
                .map_err(err_value)?;
            Ok(json!(id))
        }
        "ssh_write" => ok(crate::commands::session::ssh_write(
            owner,
            state,
            arg(&args, "sessionId")?,
            arg(&args, "data")?,
        )
        .await),
        "ssh_resize" => {
            let sid: String = arg(&args, "sessionId")?;
            let cols = args.get("cols").and_then(Value::as_u64).unwrap_or(80) as u32;
            let rows = args.get("rows").and_then(Value::as_u64).unwrap_or(24) as u32;
            ok(crate::commands::session::ssh_resize(owner, state, sid, cols, rows).await)
        }
        "ssh_disconnect" => {
            let sid: String = arg(&args, "sessionId")?;
            crate::commands::lifecycle::close_resource_and_wait(
                state,
                &sid,
                SessionKind::Ssh,
                owner,
            )
            .await
            .map_err(err_value)?;
            if let Some(tid) = args.get("tabId").and_then(Value::as_str) {
                if tid != sid {
                    let _ = waiter_cancel_owned(&state.auth_waiters, tid, owner);
                    let _ = waiter_cancel_owned(&state.passphrase_waiters, tid, owner);
                    let _ = waiter_cancel_owned(&state.host_key_waiters, tid, owner);
                }
            }
            Ok(Value::Null)
        }
        "ssh_auth_respond" => {
            let prompt_id: String = arg(&args, "tabId")?;
            let responses: Vec<String> = arg(&args, "responses")?;
            let w = take_waiter_owned(&state.auth_waiters, &prompt_id, owner).map_err(err_value)?;
            w.send(responses)
                .map(|_| Value::Null)
                .map_err(|_| json!("auth_channel_closed"))
        }
        "ssh_passphrase_respond" => {
            let prompt_id: String = arg(&args, "tabId")?;
            let passphrase: String = arg(&args, "passphrase")?;
            let w = take_waiter_owned(&state.passphrase_waiters, &prompt_id, owner)
                .map_err(err_value)?;
            w.send(passphrase)
                .map(|_| Value::Null)
                .map_err(|_| json!("passphrase_channel_closed"))
        }
        "ssh_host_key_respond" => {
            let prompt_id: String = arg(&args, "tabId")?;
            let answer: String = arg(&args, "answer")?;
            let w =
                take_waiter_owned(&state.host_key_waiters, &prompt_id, owner).map_err(err_value)?;
            w.send(answer)
                .map(|_| Value::Null)
                .map_err(|_| json!("hostkey_channel_closed"))
        }
        "ssh_auth_cancel" => waiter_cancel(&state.auth_waiters, &args, owner),
        "ssh_passphrase_cancel" => waiter_cancel(&state.passphrase_waiters, &args, owner),
        "ssh_host_key_cancel" => waiter_cancel(&state.host_key_waiters, &args, owner),

        // ---- SFTP (core ops + streaming to/from a caller-supplied local path;
        //      the native pick dialogs that supply that path are host-provided) ----
        "sftp_connect" => sftp_connect(state, owner, args).await,
        "sftp_connect_session" => sftp_connect_session(state, owner, args).await,
        "sftp_register_transfer" => ok(crate::commands::sftp_transfer::register(
            state,
            owner,
            &arg::<String>(&args, "sessionId")?,
            &arg::<String>(&args, "transferId")?,
        )),
        "plugin_exec" => {
            let session_id: String = arg(&args, "sessionId")?;
            let command: String = arg(&args, "command")?;
            let timeout_ms = args.get("timeoutMs").and_then(Value::as_u64);
            ok(crate::commands::plugin::plugin_exec_impl(
                state, owner, session_id, command, timeout_ms,
            )
            .await)
        }
        "sftp_home" => ok(sftp_handle(state, &arg::<String>(&args, "sftpId")?)?
            .home_dir()
            .await),
        "sftp_list" => {
            let h = sftp_handle(state, &arg::<String>(&args, "sftpId")?)?;
            ok(h.list_dir(&arg::<String>(&args, "path")?).await)
        }
        "sftp_walk_remote_dir" => {
            let h = sftp_handle(state, &arg::<String>(&args, "sftpId")?)?;
            ok(h.walk_files(&arg::<String>(&args, "remoteRoot")?).await)
        }
        "resolve_local_paths" => ok(crate::files::resolve_paths(
            arg(&args, "localRoot")?,
            arg(&args, "relativePaths")?,
            arg(&args, "write")?,
        )
        .await),
        "walk_local_dir" => {
            ok(crate::files::walk_directory(arg::<String>(&args, "localRoot")?).await)
        }
        "sftp_download" => {
            let h = sftp_handle(state, &arg::<String>(&args, "sftpId")?)?;
            ok(h.download(&arg::<String>(&args, "path")?).await)
        }
        "sftp_upload" => {
            let h = sftp_handle(state, &arg::<String>(&args, "sftpId")?)?;
            ok(h.upload(
                &arg::<String>(&args, "path")?,
                &arg::<Vec<u8>>(&args, "data")?,
            )
            .await)
        }
        "sftp_mkdir" => {
            let h = sftp_handle(state, &arg::<String>(&args, "sftpId")?)?;
            ok(h.mkdir(&arg::<String>(&args, "path")?).await)
        }
        "sftp_close" => {
            let sftp_id: String = arg(&args, "sftpId")?;
            crate::commands::lifecycle::close_resource(state, &sftp_id, SessionKind::Sftp, owner)
                .map_err(err_value)?;
            Ok(Value::Null)
        }
        "sftp_cancel_transfer" => ok(crate::commands::sftp::sftp_cancel_transfer(
            state,
            owner,
            arg(&args, "transferId")?,
        )),
        "sftp_remove" => {
            let h = sftp_handle(state, &arg::<String>(&args, "sftpId")?)?;
            ok(h.remove(&arg::<String>(&args, "path")?).await)
        }
        "sftp_rename" => {
            let h = sftp_handle(state, &arg::<String>(&args, "sftpId")?)?;
            ok(h.rename(
                &arg::<String>(&args, "oldPath")?,
                &arg::<String>(&args, "newPath")?,
            )
            .await)
        }
        "sftp_stat" => {
            let h = sftp_handle(state, &arg::<String>(&args, "sftpId")?)?;
            ok(h.stat(&arg::<String>(&args, "path")?).await)
        }
        "sftp_forget_transfer" => ok(state
            .sftp_transfers
            .forget(owner, &arg::<String>(&args, "transferId")?)),
        "sftp_download_to" | "sftp_upload_from" => {
            let host = headless_host(state, tx);
            let direction = if cmd == "sftp_download_to" {
                crate::commands::sftp_transfer::Direction::Download
            } else {
                crate::commands::sftp_transfer::Direction::Upload
            };
            let local_path: String = arg(&args, "localPath")?;
            ok(crate::commands::sftp_transfer::run(
                state,
                owner,
                &host,
                &arg::<String>(&args, "sftpId")?,
                &rssh_core::files::transfer::NativeEndpoint,
                &local_path,
                &arg::<String>(&args, "remotePath")?,
                &arg::<String>(&args, "transferId")?,
                direction,
            )
            .await)
        }

        // ---- AI (settings + models + sessions + messaging + skills + audit) ----
        "ai_settings_get" => ok(crate::ai::commands::ai_settings_get_impl(
            state,
            args.get("provider")
                .and_then(Value::as_str)
                .map(str::to_string),
        )
        .await),
        "ai_settings_set" => {
            ok(crate::ai::commands::ai_settings_set_impl(state, arg(&args, "patch")?).await)
        }
        "ai_list_models" => ok(crate::ai::commands::ai_list_models_impl(
            state,
            args.get("providerId")
                .and_then(Value::as_str)
                .map(str::to_string),
            arg(&args, "protocol")?,
            arg(&args, "endpoint")?,
            args.get("apiKey")
                .and_then(Value::as_str)
                .map(str::to_string),
        )
        .await),
        "ai_provider_list" => ok(crate::ai::commands::ai_provider_list_impl(state).await),
        "ai_codex_auth_status" => ok(state
            .codex_auth
            .status(&arg::<String>(&args, "providerId")?)),
        "ai_codex_login_start" => ok(state
            .codex_auth
            .login_start(&arg::<String>(&args, "providerId")?)
            .await),
        "ai_codex_login_poll" => ok(state
            .codex_auth
            .login_poll(
                &arg::<String>(&args, "providerId")?,
                &arg::<String>(&args, "loginId")?,
            )
            .await),
        "ai_codex_login_cancel" => ok(state
            .codex_auth
            .login_cancel(
                &arg::<String>(&args, "providerId")?,
                &arg::<String>(&args, "loginId")?,
            )
            .await),
        "ai_codex_logout" => ok(state
            .codex_auth
            .logout(&arg::<String>(&args, "providerId")?)
            .await),
        "ai_provider_save" => {
            ok(crate::ai::commands::ai_provider_save_impl(state, arg(&args, "patch")?).await)
        }
        "ai_provider_delete" => {
            ok(crate::ai::commands::ai_provider_delete_impl(state, arg(&args, "id")?).await)
        }
        "ai_list_sessions" => ok(crate::ai::commands::ai_list_sessions_for_owner(
            state, owner,
        )),
        "ai_session_start" => {
            let host = headless_host(state, tx);
            ok(crate::ai::commands::ai_session_start_impl(
                state,
                host,
                owner.clone(),
                arg(&args, "tabId")?,
                arg(&args, "target")?,
                args.get("skill")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                arg(&args, "provider")?,
                arg(&args, "model")?,
                args.get("locale")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                args.get("resume")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                arg(&args, "shell")?,
            )
            .await)
        }
        "ai_user_message" => ok(crate::ai::commands::ai_user_message_impl(
            state,
            &arg::<String>(&args, "tabId")?,
            owner,
            arg(&args, "text")?,
            args.get("instanceId").and_then(Value::as_str),
        )
        .await),
        "ai_terminal_command" => ok(crate::ai::commands::ai_terminal_command(
            owner.clone(),
            state,
            arg(&args, "tabId")?,
            arg(&args, "instanceId")?,
            arg(&args, "toolCallId")?,
            arg(&args, "targetSessionId")?,
            arg(&args, "action")?,
        )
        .await),
        "ai_command_result" => ok(crate::ai::commands::ai_command_result_impl(
            state,
            &arg::<String>(&args, "tabId")?,
            owner,
            arg(&args, "toolCallId")?,
            arg::<i32>(&args, "exitCode")?,
            arg(&args, "output")?,
            arg::<bool>(&args, "timedOut")?,
            arg::<Option<bool>>(&args, "earlyTerminated")?.unwrap_or(false),
            args.get("instanceId").and_then(Value::as_str),
        )
        .await),
        "ai_command_reject" => ok(crate::ai::commands::ai_command_reject_impl(
            state,
            &arg::<String>(&args, "tabId")?,
            owner,
            arg(&args, "toolCallId")?,
            arg(&args, "reason")?,
            args.get("instanceId").and_then(Value::as_str),
        )
        .await),
        "ai_session_clear_context" => ok(crate::ai::commands::ai_session_clear_context_impl(
            state,
            &arg::<String>(&args, "tabId")?,
            owner,
            args.get("instanceId").and_then(Value::as_str),
        )
        .await),
        "ai_session_rollback_context" => ok(crate::ai::commands::ai_session_rollback_context_impl(
            state,
            &arg::<String>(&args, "tabId")?,
            owner,
            arg::<usize>(&args, "userMessageIndex")?,
            arg(&args, "expectedUserMessages")?,
            args.get("instanceId").and_then(Value::as_str),
        )
        .await),
        "ai_session_prepare_stop" => crate::commands::lifecycle::prepare_ai_session_stop(
            state,
            &arg::<String>(&args, "tabId")?,
            owner,
            args.get("instanceId").and_then(Value::as_str),
        )
        .await
        .map(|mutations| json!(mutations))
        .map_err(err_value),
        "ai_session_stop" => {
            let tab_id: String = arg(&args, "tabId")?;
            crate::commands::lifecycle::close_ai_session(
                state,
                &tab_id,
                owner,
                args.get("instanceId").and_then(Value::as_str),
            )
            .await
            .map(|_| Value::Null)
            .map_err(err_value)
        }
        "ai_cancel_stream" => {
            let tab_id: String = arg(&args, "tabId")?;
            let slot = crate::ai::commands::ai_cancel_slot(
                state,
                &tab_id,
                owner,
                args.get("instanceId").and_then(Value::as_str),
            )
            .map_err(err_value)?;
            let notify = {
                slot.lock()
                    .map_err(|_| err_value(AppError::Lock))?
                    .as_ref()
                    .cloned()
            };
            if let Some(n) = notify {
                n.notify_one();
            }
            Ok(Value::Null)
        }
        "ai_session_rebind_target" => ai_rebind(state, owner, args),
        "ai_list_skills" => ok(crate::ai::skills::list_all(&state.db)),
        "ai_get_skill" => ok(crate::ai::skills::get(
            &state.db,
            &arg::<String>(&args, "id")?,
        )),
        "ai_save_skill" => ok(crate::ai::skills::save_user(
            &state.db,
            &crate::ai::skills::SkillRecord {
                id: arg(&args, "id")?,
                name: arg(&args, "name")?,
                description: arg(&args, "description")?,
                content: arg(&args, "content")?,
                builtin: false,
            },
        )),
        "ai_delete_skill" => ok(crate::ai::skills::delete_user(
            &state.db,
            &arg::<String>(&args, "id")?,
        )),
        "ai_list_redact_rules" => ok(crate::ai::redact_rules::list(&state.db)),
        "ai_save_redact_rule" => ok(crate::ai::redact_rules::save(
            &state.db,
            &crate::ai::redact_rules::RedactRuleRecord {
                id: arg(&args, "id")?,
                pattern: arg(&args, "pattern")?,
                replacement: arg(&args, "replacement")?,
            },
        )),
        "ai_delete_redact_rule" => ok(crate::ai::redact_rules::delete(
            &state.db,
            &arg::<String>(&args, "id")?,
        )),
        "ai_audit_get" => {
            let tab_id: String = arg(&args, "tabId")?;
            let audit = crate::ai::commands::ai_audit_handle(
                state,
                &tab_id,
                owner,
                args.get("instanceId").and_then(Value::as_str),
            )
            .map_err(err_value)?;
            let g = audit.lock().map_err(|_| err_value(AppError::Lock))?;
            ok(Ok::<_, AppError>(g.clone()))
        }
        "ai_audit_log_text" => {
            let tab_id: String = arg(&args, "tabId")?;
            let audit = crate::ai::commands::ai_audit_handle(
                state,
                &tab_id,
                owner,
                args.get("instanceId").and_then(Value::as_str),
            )
            .map_err(err_value)?;
            let g = audit.lock().map_err(|_| err_value(AppError::Lock))?;
            Ok(json!(g.to_log_string()))
        }
        "ai_session_set_shell" => ok(crate::ai::commands::ai_session_set_shell(
            owner.clone(),
            state,
            arg(&args, "tabId")?,
            Some(arg(&args, "instanceId")?),
            arg(&args, "shell")?,
        )
        .await),
        "ai_conversations_list" => ok(crate::ai::commands::ai_conversations_list_impl(
            state,
            &arg(&args, "target")?,
        )),
        "ai_conversation_timeline" => {
            let target: Option<crate::ai::commands::AiTarget> = arg(&args, "target")?;
            ok(crate::ai::commands::ai_conversation_timeline_impl(
                state,
                &arg::<String>(&args, "id")?,
                target.as_ref(),
            ))
        }
        "ai_conversation_save_timeline" => ok(crate::db::ai_conversation::set_timeline(
            &state.db,
            &arg::<String>(&args, "id")?,
            &arg::<String>(&args, "timeline")?,
        )),
        "ai_conversation_delete" => ok(crate::ai::commands::ai_conversation_delete_impl(
            state,
            &arg::<String>(&args, "id")?,
        )),

        // Import may wait for the auth file lock held across a Codex HTTP
        // request. Keep that wait off the single-threaded server runtime so
        // the auth task can finish and release the lock.
        "import_config" => {
            let json: String = arg(&args, "json")?;
            let state = state.clone();
            let result = tokio::task::spawn_blocking(move || {
                crate::commands::sync::import_config_impl(&state, json)
            })
            .await
            .map_err(|e| {
                err_value(AppError::other(
                    "task_join_failed",
                    json!({ "err": e.to_string() }),
                ))
            })?;
            ok(result)
        }

        // ---- GitHub config sync ----
        "github_push" => {
            ok(crate::commands::sync::github_push_impl(state, arg(&args, "password")?).await)
        }
        "github_pull" => {
            ok(crate::commands::sync::github_pull_impl(state, arg(&args, "password")?).await)
        }

        // ---- WebDAV config sync ----
        "webdav_push" => {
            ok(crate::commands::sync::webdav_push_impl(state, arg(&args, "password")?).await)
        }
        "webdav_pull" => {
            ok(crate::commands::sync::webdav_pull_impl(state, arg(&args, "password")?).await)
        }
        "sync_check" => ok(crate::commands::sync::sync_check_impl(state).await),
        "sync_refresh_local_metadata" => {
            ok(crate::commands::sync::sync_refresh_local_metadata_impl(state).await)
        }
        "sync_check_remotes" => ok(crate::commands::sync::sync_check_remotes_impl(state).await),

        // ---- port forwarding: start (stop is sync, in dispatch) ----
        "forward_start" => ok(crate::commands::forward::forward_start_impl(
            state,
            owner.clone(),
            arg(&args, "forwardId")?,
        )
        .await),
        "forward_rule_start" => ok(crate::commands::forward::forward_rule_start_impl(
            state,
            owner,
            arg(&args, "activeId")?,
            arg(&args, "ruleIndex")?,
        )
        .await),
        "forward_rule_stop" => ok(crate::commands::forward::forward_rule_stop_impl(
            state,
            owner,
            arg(&args, "activeId")?,
            arg(&args, "ruleIndex")?,
        )
        .await),

        // ---- update check ----
        "fetch_latest_release_tag" => {
            ok(crate::commands::update::fetch_latest_release_tag(arg(&args, "repo")?).await)
        }

        // ---- fonts (fontdb scan; the impl runs it on a blocking thread) ----
        "list_fonts" => ok(Ok::<_, AppError>(
            crate::commands::settings::list_fonts().await,
        )),

        _ => dispatch(state, owner, cmd, args, tx),
    }
}

fn waiter_cancel<T>(
    map: &std::sync::Mutex<std::collections::HashMap<String, crate::state::OwnedWaiter<T>>>,
    args: &Value,
    owner: &SessionOwner,
) -> Result<Value, Value> {
    let prompt_id: String = arg(args, "tabId")?;
    waiter_cancel_owned(map, &prompt_id, owner).map_err(err_value)?;
    Ok(Value::Null)
}

fn waiter_cancel_owned<T>(
    map: &std::sync::Mutex<std::collections::HashMap<String, crate::state::OwnedWaiter<T>>>,
    prompt_id: &str,
    owner: &SessionOwner,
) -> AppResult<()> {
    let mut waiters = locked(map)?;
    if waiters
        .get(prompt_id)
        .is_some_and(|waiter| &waiter.owner == owner)
    {
        waiters.remove(prompt_id);
    }
    Ok(())
}

fn take_waiter_owned<T>(
    map: &std::sync::Mutex<std::collections::HashMap<String, crate::state::OwnedWaiter<T>>>,
    prompt_id: &str,
    owner: &SessionOwner,
) -> AppResult<tokio::sync::oneshot::Sender<T>> {
    let mut waiters = locked(map)?;
    if !waiters
        .get(prompt_id)
        .is_some_and(|waiter| &waiter.owner == owner)
    {
        return Err(AppError::not_found("prompt_waiter_not_found", json!({})));
    }
    Ok(waiters
        .remove(prompt_id)
        .expect("waiter was validated")
        .sender)
}

/// Build an engine host whose event sink pushes `{type:"event",..}` frames
/// onto this connection's writer — the server counterpart of Tauri's
/// `app.emit`. Shared by every dispatch arm that drives engine events
/// (ssh_connect, ai_session_start, sftp streaming).
fn headless_host(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Message>,
) -> crate::emitter::Host {
    let tx = tx.clone();
    crate::emitter::Host::new(
        state.clone(),
        Arc::new(move |event: &str, payload: Value| {
            // `is_ok()` is false once the writer's receiver is dropped (connection
            // closed) → Host::emit returns Err so prompt paths stop waiting.
            tx.send(Message::Text(
                json!({ "type": "event", "event": event, "payload": payload }).to_string(),
            ))
            .is_ok()
        }),
    )
}

/// Server-side `ssh_connect` — a faithful copy of the Tauri command body, but
/// the engine emits through a host event sink (ws push) and we skip the
/// per-window session bookkeeping (there are no windows).
async fn ssh_connect(
    state: &Arc<AppState>,
    owner: &SessionOwner,
    args: Value,
    tx: &mpsc::UnboundedSender<Message>,
) -> Result<Value, Value> {
    let requested_id = optional_string_arg(&args, "sessionId")?;
    let requested_session_id = requested_id.clone();
    let session_id =
        crate::commands::lifecycle::resolve_session_id(requested_id).map_err(err_value)?;
    let reservation = crate::commands::lifecycle::reserve_resource(
        state,
        &session_id,
        SessionKind::Ssh,
        owner.clone(),
    )
    .map_err(err_value)?;
    use crate::ssh::client;

    let profile_id: String = arg(&args, "profileId")?;
    let log_session_id: Option<String> = args
        .get("logSessionId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let cols = args.get("cols").and_then(Value::as_u64).unwrap_or(80) as u32;
    let rows = args.get("rows").and_then(Value::as_u64).unwrap_or(24) as u32;

    let profile = crate::db::profile::get(&state.db, &profile_id).map_err(err_value)?;
    let mut credential =
        crate::db::credential::get(&state.db, &profile.credential_id).map_err(err_value)?;
    credential.secret = state
        .secret_store
        .get(&crate::secret::cred_secret_key(&credential.id))
        .map_err(err_value)?;

    let chain_profiles =
        crate::ssh::bastion::resolve_chain(&state.db, &profile).map_err(err_value)?;
    let mut chain = Vec::with_capacity(chain_profiles.len());
    for hop in chain_profiles {
        let mut bc =
            crate::db::credential::get(&state.db, &hop.credential_id).map_err(err_value)?;
        bc.secret = state
            .secret_store
            .get(&crate::secret::cred_secret_key(&bc.id))
            .map_err(err_value)?;
        chain.push((hop, bc));
    }

    let verbose_log = crate::db::settings::get(&state.db, "verbose_log")
        .map_err(err_value)?
        .map(|v| v == "true")
        .unwrap_or(true);
    let timeout_secs: u64 = crate::db::settings::get(&state.db, "connect_timeout")
        .map_err(err_value)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(client::DEFAULT_CONNECT_TIMEOUT);
    let prompt_session_id = requested_session_id
        .map(|_| session_id.clone())
        .or_else(|| log_session_id.clone());
    let effective_log_id = if verbose_log {
        prompt_session_id.clone()
    } else {
        None
    };
    let known_hosts_path = crate::ssh::known_hosts::path_for(&state.data_dir);
    let init_command = profile.init_command.clone();
    let recording_path =
        crate::commands::settings::recording_path_for(state, &profile.name).map_err(err_value)?;
    let emitter = headless_host(state, tx);
    let connection_owner = owner.clone();

    let result = client::run_blocking_ssh(move || async move {
        client::connect(client::ConnectParams {
            session_id,
            profile,
            credential,
            bastion_chain: chain,
            cols,
            rows,
            app: emitter,
            owner: connection_owner,
            recording_path,
            log_session_id: effective_log_id,
            prompt_session_id,
            known_hosts_path,
            timeout_secs,
        })
        .await
    })
    .await
    .map_err(err_value)?;

    if let Some(ref cmd) = init_command {
        if !cmd.is_empty() {
            result
                .handle
                .write(format!("{}\n", cmd).as_bytes())
                .map_err(err_value)?;
        }
    }
    let session_id = result.session_id;
    reservation
        .activate_returned(
            &session_id,
            crate::commands::lifecycle::ReadySession::Ssh(result.handle),
        )
        .map_err(err_value)?;
    Ok(json!(session_id))
}

/// Serve an embedded frontend asset over HTTP/1.1 (one-shot, Connection: close).
/// Unknown paths fall back to index.html for client-side routing.
///
/// We must READ (drain) the request before replying, not just peek it.
/// `handle_conn` only PEEKED the head (so the ws path can hand the untouched
/// stream to tungstenite), leaving the request bytes unread in the socket's RX
/// buffer. Closing a socket that still has unread RX data makes the kernel send
/// an RST instead of a FIN — and an RST discards whatever is still queued in the
/// TX buffer, truncating large responses mid-flight. The 1.3 MB JS bundle would
/// arrive cut off (intermittently, depending on the RST-vs-transfer race), CEF
/// would see a half script, and the SPA would never mount → blank panel. Reading
/// to end-of-head lets us close cleanly (FIN), so the whole body is delivered.
async fn serve_static(mut stream: TcpStream) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Drain the request to end-of-head (a GET has no body). Parsing the path from
    // what we actually read is also more reliable than the single peek, which
    // could have been a partial fragment.
    let mut req: Vec<u8> = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        if req.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if req.len() > 16 * 1024 {
            break; // header-flood guard
        }
        match stream.read(&mut tmp).await? {
            0 => break, // peer closed early
            n => req.extend_from_slice(&tmp[..n]),
        }
    }

    let head = String::from_utf8_lossy(&req);
    let target = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/");
    let path = target
        .split('?')
        .next()
        .unwrap_or("/")
        .trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    let (body, ctype): (&[u8], &str) = match UI.get_file(path) {
        Some(f) => (f.contents(), mime_for(path)),
        None => match UI.get_file("index.html") {
            Some(f) => (f.contents(), "text/html; charset=utf-8"),
            None => (b"not found".as_slice(), "text/plain"),
        },
    };
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.write_all(body).await?;
    let _ = stream.shutdown().await;
    Ok(())
}

fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "woff2" => "font/woff2",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn ai_rebind(state: &AppState, owner: &SessionOwner, args: Value) -> Result<Value, Value> {
    use crate::ai::commands::AiTarget;
    let target: AiTarget = arg(&args, "target")?;
    let tab_id: String = arg(&args, "tabId")?;
    crate::ai::commands::ai_session_rebind_target_impl(
        state,
        owner,
        tab_id,
        target,
        args.get("conversationId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        args.get("instanceId").and_then(Value::as_str),
    )
    .map(|_| Value::Null)
    .map_err(err_value)
}

fn sftp_handle(
    state: &AppState,
    id: &str,
) -> Result<std::sync::Arc<crate::ssh::sftp::SftpHandle>, Value> {
    locked(&state.sftp_sessions)
        .map_err(err_value)?
        .get(id)
        .cloned()
        .ok_or_else(|| json!("sftp_session_not_found"))
}

async fn sftp_connect(
    state: &Arc<AppState>,
    owner: &SessionOwner,
    args: Value,
) -> Result<Value, Value> {
    use crate::models::{Credential, CredentialType};
    use crate::ssh::sftp::SftpHandle;
    let reservation = crate::commands::lifecycle::reserve_generated_resource(
        state,
        SessionKind::Sftp,
        owner.clone(),
    )
    .map_err(err_value)?;
    let id = reservation.id().to_owned();
    let host: String = arg(&args, "host")?;
    let port = args.get("port").and_then(Value::as_u64).unwrap_or(22) as u16;
    let username: String = arg(&args, "username")?;
    let auth_type: String = arg(&args, "authType")?;
    let secret: Option<String> = args
        .get("secret")
        .and_then(Value::as_str)
        .map(str::to_string);
    let cred = Credential {
        id: String::new(),
        name: String::new(),
        username,
        credential_type: CredentialType::from_str(&auth_type),
        secret,
        save_to_remote: false,
    };
    let timeout_secs: u64 = crate::db::settings::get(&state.db, "connect_timeout")
        .map_err(err_value)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(crate::ssh::client::DEFAULT_CONNECT_TIMEOUT);
    let known_hosts_path = crate::ssh::known_hosts::path_for(&state.data_dir);
    let handle = crate::ssh::client::run_blocking_ssh(move || async move {
        SftpHandle::connect(host, port, cred, known_hosts_path, timeout_secs).await
    })
    .await
    .map_err(err_value)?;
    reservation
        .activate(crate::commands::lifecycle::ReadySession::Sftp(
            std::sync::Arc::new(handle),
        ))
        .map_err(err_value)?;
    Ok(json!(id))
}

async fn sftp_connect_session(
    state: &Arc<AppState>,
    owner: &SessionOwner,
    args: Value,
) -> Result<Value, Value> {
    ok(crate::commands::sftp::sftp_connect_session(
        owner.clone(),
        state,
        arg(&args, "sessionId")?,
        args.get("transferId")
            .and_then(Value::as_str)
            .map(str::to_owned),
    )
    .await)
}

// Serialize large reports on the same blocking worker that reads them.
async fn run_report_query<T: serde::Serialize>(
    state: &AppState,
    work: impl FnOnce(&Path) -> AppResult<T> + Send + 'static,
) -> Result<Value, Value> {
    run_data_dir_task(state, move |dir| ok(work(dir)))
        .await
        .map_err(err_value)?
}

/// Map an `AppResult<T>` into the wire's Ok(result) / Err(error) JSON.
fn ok<T: serde::Serialize>(r: AppResult<T>) -> Result<Value, Value> {
    match r {
        Ok(v) => serde_json::to_value(v).map_err(|e| json!(e.to_string())),
        Err(e) => Err(err_value(e)),
    }
}

/// Deserialize one named argument (camelCase, as Tauri sends it on the wire).
fn arg<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> Result<T, Value> {
    serde_json::from_value(args.get(key).cloned().unwrap_or(Value::Null))
        .map_err(|e| json!(format!("bad arg '{key}': {e}")))
}

fn checked_u16_arg(args: &Value, key: &'static str, default: u16) -> Result<u16, Value> {
    let Some(value) = args.get(key) else {
        return Ok(default);
    };
    let Some(value) = value.as_u64() else {
        return Err(err_value(AppError::config(
            "numeric_arg_invalid",
            json!({ "field": key }),
        )));
    };
    u16::try_from(value).map_err(|_| {
        err_value(AppError::config(
            "numeric_arg_invalid",
            json!({ "field": key }),
        ))
    })
}

fn optional_string_arg(args: &Value, key: &'static str) -> Result<Option<String>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(err_value(AppError::config("session_id_invalid", json!({})))),
    }
}

fn save_cred_secret(state: &AppState, c: &Credential) -> Result<(), Value> {
    let key = crate::secret::cred_secret_key(&c.id);
    match c.secret.as_deref() {
        Some(s) if !s.is_empty() => state.secret_store.set(&key, s).map_err(err_value),
        _ => state.secret_store.delete(&key).map_err(err_value),
    }
}

fn err_value(e: AppError) -> Value {
    json!(e.to_string())
}

fn query_token(q: &str) -> Option<String> {
    q.split('&')
        .find_map(|kv| kv.strip_prefix("token="))
        .map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashMap, sync::Mutex};

    fn test_state() -> (Arc<AppState>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(crate::db::Db::open(dir.path()).unwrap());
        let secret_store: Arc<dyn crate::secret::SecretStore> =
            Arc::new(crate::secret::DbStore::new(db.clone()));
        let state = AppState {
            serial_backend: serial::native_backend().unwrap(),
            aws_auth: Arc::new(
                rssh_core::aws::auth::AwsAuth::new(secret_store.clone(), dir.path().into())
                    .unwrap(),
            ),
            codex_auth: Arc::new(
                crate::ai::codex_auth::CodexAuth::new(
                    db.clone(),
                    secret_store.clone(),
                    dir.path().into(),
                )
                .unwrap(),
            ),
            db,
            secret_store,
            lifecycle_sessions: Default::default(),
            sessions: Mutex::new(HashMap::new()),
            pty_sessions: Mutex::new(HashMap::new()),
            serial_sessions: Mutex::new(HashMap::new()),
            telnet_sessions: Mutex::new(HashMap::new()),
            ssm_sessions: Mutex::new(HashMap::new()),
            sftp_sessions: Mutex::new(HashMap::new()),
            sftp_transfers: Default::default(),
            transfer_cancels: Mutex::new(HashMap::new()),
            active_forwards: Mutex::new(HashMap::new()),
            auth_waiters: Mutex::new(HashMap::new()),
            passphrase_waiters: Mutex::new(HashMap::new()),
            host_key_waiters: Mutex::new(HashMap::new()),
            passphrase_cache: Mutex::new(HashMap::new()),
            ai_sessions: Mutex::new(HashMap::new()),
            ai_session_owners: Arc::new(Mutex::new(HashMap::new())),
            agent_bridge: rssh_core::agent::AgentBridge::default(),
            data_dir: dir.path().into(),
        };
        (Arc::new(state), dir)
    }

    #[test]
    fn stale_profile_edit_cannot_undo_a_new_proxy() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let run = |cmd, args| dispatch(&state, &owner, cmd, args, &tx);
        let get = || run("get_profile", json!({"id":"p"})).unwrap();
        run(
            "create_profile",
            json!({"profile":{
                "id":"p", "name":"Server", "host":"ssh.example", "port":22, "credential_id":"ssh"
            }}),
        )
        .unwrap();
        let direct = get();
        let mut proxied = direct.clone();
        proxied["route"] = json!({"kind":"socks5","host":"proxy.example","port":1080});
        run(
            "update_profile",
            json!({"previous":direct,"profile":proxied}),
        )
        .unwrap();

        let mut stale = direct.clone();
        stale["name"] = json!("Renamed");
        let err = run("update_profile", json!({"previous":direct,"profile":stale})).unwrap_err();
        assert!(err.as_str().unwrap().contains("profile_changed"));
        assert_eq!(get(), proxied);

        run(
            "update_profile",
            json!({"previous":proxied,"profile":direct}),
        )
        .unwrap();
        assert_eq!(get(), direct);
    }

    #[test]
    fn profile_routes_survive_legacy_ipc_writes() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let run = |cmd, args| dispatch(&state, &owner, cmd, args, &tx);
        let mut legacy = json!({"id":"p", "name":"Server", "host":"ssh.example", "port":22,
            "credential_id":"ssh"});
        let mut profile = legacy.clone();
        profile["route"] = json!({"kind":"http","host":"proxy","port":8080});
        run("create_profile", json!({"profile":profile})).unwrap();
        for cmd in ["update_profile", "create_profile"] {
            run(cmd, json!({"profile":legacy})).unwrap();
            assert_eq!(
                run("get_profile", json!({"id":"p"})).unwrap()["route"],
                profile["route"]
            );
        }
        legacy["bastion_profile_id"] = json!("jump");
        assert!(run("update_profile", json!({"profile":legacy})).is_err());
        legacy["proxy"] = Value::Null;
        assert!(run("update_profile", json!({"profile":legacy})).is_err());
        profile["route"] = json!({"kind":"bastion","profile_id":"jump"});
        run("update_profile", json!({"profile":profile})).unwrap();

        // Editors that do not understand route send an empty selection on rename.
        legacy.as_object_mut().unwrap().remove("proxy");
        legacy["name"] = json!("Renamed");
        legacy["bastion_profile_id"] = Value::Null;
        run("update_profile", json!({"profile":legacy})).unwrap();
        let saved = run("get_profile", json!({"id":"p"})).unwrap();
        assert_eq!(saved["name"], "Renamed");
        assert_eq!(saved["route"], profile["route"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn incident_reports_dispatch_the_frontend_wire_format_without_blocking() {
        let (state, dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let run = |cmd, args| dispatch_async(&state, &owner, cmd, args, &tx);
        let capture = |target| {
            run(
                "capture_incident_excerpt",
                json!({
                    "excerpt": {"sessionId": "s1", "sessionName": "gateway", "text": " abc "},
                    "defaultTitle": "2026-11-21 gateway", "target": target
                }),
            )
        };
        assert_eq!(
            run("list_incident_reports", json!({})).await.unwrap(),
            json!([])
        );
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.path().join("incident-reports/index.lock"))
            .unwrap();
        lock.lock().unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            // Release even if a synchronous dispatch blocks the test runtime.
            let released = release_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .is_ok();
            drop(lock);
            released
        });
        let first = capture(json!("current"));
        tokio::pin!(first);
        tokio::select! {
            biased;
            _ = &mut first => panic!("capture completed while the report lock was held"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
        release_tx.send(()).unwrap();
        let first = first.await.unwrap();
        assert!(holder.join().unwrap(), "file lock wait blocked the runtime");
        let a = &first[0]["id"];
        assert!(first[0]["createdAt"].as_i64().unwrap() > 0);
        assert_eq!(first[0]["isCurrent"], true);
        let second = capture(json!("new")).await.unwrap();
        let b = &second[0]["id"];
        assert_ne!(a, b);
        capture(json!({"existing": a})).await.unwrap();
        let snapshot = run("load_incident_report", json!({"id": a})).await.unwrap();
        let before = snapshot["content"].as_str().unwrap();
        assert_eq!(before.matches("## gateway").count(), 1);
        assert_eq!(
            before,
            "2026-11-21 gateway\n\n## gateway\n\n```\n abc \n\n abc \n```"
        );
        let revised = before.replacen("2026-11-21 gateway", "new\n\nobservation", 1);
        run(
            "update_incident_report",
            json!({"id":a,"content":revised,"previousContent":before}),
        )
        .await
        .unwrap();
        let report = run("load_incident_report", json!({"id": a})).await.unwrap();
        assert_eq!(
            report,
            json!({"id":a,"title":"new","createdAt":first[0]["createdAt"],"content":revised})
        );
        let selected = run("select_incident_report", json!({"id": b}))
            .await
            .unwrap();
        assert_eq!(selected[0]["id"], *b);
        assert_eq!(selected[0]["isCurrent"], true);
        let remaining = run("delete_incident_report", json!({"id": b}))
            .await
            .unwrap();
        assert_eq!(remaining.as_array().unwrap().len(), 1);
        assert_eq!(remaining[0]["id"], *a);
        assert_eq!(remaining[0]["isCurrent"], true);
        assert_eq!(
            run("delete_incident_report", json!({"id": b}))
                .await
                .unwrap(),
            remaining
        );
        assert_eq!(
            run("delete_incident_report", json!({"id": a}))
                .await
                .unwrap(),
            json!([])
        );
        assert_eq!(
            run("load_incident_report", json!({"id": a}))
                .await
                .unwrap_err(),
            err_value(AppError::not_found("incident_report_not_found", json!({})))
        );
    }

    #[tokio::test]
    async fn sftp_enqueue_registration_requires_a_live_verified_session() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let transfer_id = uuid::Uuid::new_v4().to_string();
        let error = dispatch_async(
            &state,
            &owner,
            "sftp_register_transfer",
            json!({"sessionId": uuid::Uuid::new_v4(), "transferId": transfer_id}),
            &tx,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            err_value(AppError::not_found("ssh_session_not_found_msg", json!({})))
        );
    }

    #[tokio::test]
    async fn recent_commands_are_shared_across_connections_without_losing_updates() {
        let (state, _dir) = test_state();
        let a = SessionOwner::Headless(uuid::Uuid::new_v4());
        let b = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let record = |owner, command: &str| {
            dispatch_async(
                &state,
                owner,
                "record_recent_command",
                json!({"command": command}),
                &tx,
            )
        };
        let load = || dispatch_async(&state, &b, "load_recent_commands", json!({}), &tx);
        assert_eq!(load().await.unwrap(), json!([]));
        record(&a, "ls").await.unwrap();
        record(&b, "pwd").await.unwrap();
        for ignored in [
            "ls",
            "  ",
            "ls\nexit",
            "echo\r",
            "\x1b[2J",
            "ls\u{2028}exit",
        ] {
            record(&a, ignored).await.unwrap();
        }
        assert_eq!(load().await.unwrap(), json!(["pwd", "ls"]));

        tokio::try_join!(record(&a, "echo  a"), record(&b, "echo a")).unwrap();
        let mut rows = load().await.unwrap();
        rows.as_array_mut()
            .unwrap()
            .sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        assert_eq!(rows, json!(["echo  a", "echo a", "ls", "pwd"]));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snippet_updates_yield_on_lock_contention_and_reject_stale_rows() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let update = |args| dispatch_async(&state, &owner, "update_snippet", args, &tx);
        let first = json!({"name": "logs", "command": "echo old"});
        let edited = json!({
            "name": "logs",
            "command": "echo yyy xxx zzz xxx",
            "parameters": [{"name": "xxx", "defaultValue": "nginx"}],
        });
        let lock = std::fs::File::create(state.data_dir.join("snippets.lock")).unwrap();
        lock.lock().unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            // Watchdog prevents a broken synchronous dispatch hanging the suite.
            let woke = release_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .is_ok();
            drop(lock);
            woke
        });
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let _ = release_tx.send(());
        };
        let (added, ()) = tokio::join!(biased; update(json!({"snippet": first})), release);
        assert!(holder.join().unwrap(), "file lock wait blocked the runtime");
        assert_eq!(added.unwrap(), json!([first]));
        assert_eq!(
            update(json!({"index": 0, "previous": first, "snippet": edited}))
                .await
                .unwrap(),
            json!([edited])
        );
        assert_eq!(
            update(json!({"index": 0, "previous": first}))
                .await
                .unwrap_err(),
            err_value(AppError::config("snippet_changed", json!({})))
        );
        assert_eq!(
            update(json!({"index": 0})).await.unwrap_err(),
            err_value(AppError::config("snippet_update_invalid", json!({})))
        );
        assert_eq!(
            update(json!({"index": 0, "previous": edited, "snippet": null}))
                .await
                .unwrap(),
            json!([])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_cleanup_status_is_owner_scoped_and_never_initiates_close() {
        use crate::commands::lifecycle;
        use rssh_core::resource::{Cleanup, CleanupFuture, CleanupHandle};
        use rssh_core::state::{SessionKind, SessionPhase};
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct Probe {
            calls: AtomicUsize,
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }
        impl Cleanup for Probe {
            fn close(&self) -> CleanupFuture<'_> {
                Box::pin(async move {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    self.entered.notify_one();
                    self.release.notified().await;
                    Ok(())
                })
            }
        }
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let other = SessionOwner::Headless(uuid::Uuid::new_v4());
        let id = uuid::Uuid::new_v4().to_string();
        let missing = uuid::Uuid::new_v4().to_string();
        let (tx, _rx) = mpsc::unbounded_channel();
        let reservation =
            lifecycle::reserve_resource(&state, &id, SessionKind::Ssm, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        let probe = Arc::new(Probe::default());
        operation
            .retain_cleanup(CleanupHandle::new(probe.clone()))
            .unwrap();
        let args = json!({"sessionIds":[id,missing]});
        assert_eq!(
            dispatch_async(&state, &owner, "session_cleanup_status", args.clone(), &tx)
                .await
                .unwrap(),
            json!([missing])
        );
        assert_eq!(
            state.lifecycle_sessions.lock().unwrap()[&id].phase(),
            SessionPhase::Pending
        );
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), operation.cancelled())
                .await
                .is_err()
        );
        let mut operation = Some(operation);
        for phase in [
            SessionPhase::Pending,
            SessionPhase::Closing,
            SessionPhase::Closed,
        ] {
            assert_eq!(state.lifecycle_sessions.lock().unwrap()[&id].phase(), phase);
            let foreign =
                dispatch_async(&state, &other, "session_cleanup_status", args.clone(), &tx)
                    .await
                    .unwrap_err();
            assert!(foreign.as_str().unwrap().contains("session_owner_mismatch"));
            match phase {
                SessionPhase::Pending => {
                    lifecycle::close_resource(&state, &id, SessionKind::Ssm, &owner).unwrap();
                    // An interrupted opener transfers its retained cleanup to
                    // the registry; the query itself must never start it.
                    drop(operation.take());
                    tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        probe.entered.notified(),
                    )
                    .await
                    .unwrap();
                    assert_eq!(
                        dispatch_async(&state, &owner, "session_cleanup_status", args.clone(), &tx)
                            .await
                            .unwrap(),
                        json!([missing])
                    );
                    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
                }
                SessionPhase::Closing => {
                    probe.release.notify_one();
                    lifecycle::close_resource_and_wait(&state, &id, SessionKind::Ssm, &owner)
                        .await
                        .unwrap();
                    assert_eq!(
                        dispatch_async(&state, &owner, "session_cleanup_status", args.clone(), &tx)
                            .await
                            .unwrap(),
                        json!([id, missing])
                    );
                    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
                }
                _ => {}
            }
        }
        assert_eq!(state.lifecycle_sessions.lock().unwrap().len(), 1);
        drop(reservation);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_native_aws_auth_and_session_commands_preserve_ownership() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let other = SessionOwner::Headless(uuid::Uuid::new_v4());
        let source_id = uuid::Uuid::new_v4().to_string();
        let (tx, _rx) = mpsc::unbounded_channel();
        let capabilities =
            dispatch_async(&state, &owner, "get_runtime_capabilities", json!({}), &tx)
                .await
                .unwrap();
        assert_eq!(capabilities["cloudDiscovery"], true);
        let status = dispatch_async(
            &state,
            &owner,
            "aws_signin_status",
            json!({"sourceId":source_id}),
            &tx,
        )
        .await
        .unwrap();
        assert_eq!(status["authenticated"], false);
        let started = dispatch_async(
            &state,
            &owner,
            "aws_signin_start",
            json!({"sourceId":source_id,"region":"ap-southeast-1"}),
            &tx,
        )
        .await
        .unwrap();
        assert!(started["authorization_url"]
            .as_str()
            .unwrap()
            .starts_with("https://ap-southeast-1.signin.aws.amazon.com/v1/authorize?"));
        let cancel = json!({"sourceId":source_id,"loginId":started["login_id"]});
        let error = dispatch_async(&state, &other, "aws_signin_cancel", cancel.clone(), &tx)
            .await
            .unwrap_err();
        assert!(error.as_str().unwrap().contains("aws_login_owner_mismatch"));
        dispatch_async(&state, &owner, "aws_signin_cancel", cancel, &tx)
            .await
            .unwrap();
        let error = dispatch_async(
            &state,
            &owner,
            "aws_signin_complete",
            json!({"sourceId":source_id,"loginId":started["login_id"],"code":"unused"}),
            &tx,
        )
        .await
        .unwrap_err();
        assert!(error.as_str().unwrap().contains("aws_login_cancelled"));

        let ssh_session = uuid::Uuid::new_v4().to_string();
        let error = dispatch_async(
            &state,
            &owner,
            "aws_ssh_connect",
            json!({
                "target": {
                    "source_id":source_id, "region":"ap-southeast-1", "instance_id":"i-0123456789abcdef0",
                    "account_id":"123456789012", "credential_id":"missing-credential",
                    "document_name":"ssh-session-mgmt"
                },
                "sessionId":ssh_session, "cols":80, "rows":24
            }),
            &tx,
        )
        .await
        .unwrap_err();
        assert!(
            error.as_str().unwrap().contains("profile_cred_not_found"),
            "{error}"
        );
        assert!(state.sessions.lock().unwrap().is_empty());
        for (command, input) in [
            ("ssh_write", json!({"sessionId":ssh_session, "data":[0]})),
            (
                "ssh_resize",
                json!({"sessionId":ssh_session, "cols":80, "rows":24}),
            ),
        ] {
            let error = dispatch_async(&state, &other, command, input.clone(), &tx)
                .await
                .unwrap_err();
            assert!(
                error.as_str().unwrap().contains("session_owner_mismatch"),
                "{error}"
            );
            let error = dispatch_async(&state, &owner, command, input, &tx)
                .await
                .unwrap_err();
            assert!(
                error.as_str().unwrap().contains("session_not_found"),
                "{error}"
            );
        }

        let session_id = uuid::Uuid::new_v4().to_string();
        let error = dispatch_async(
            &state,
            &owner,
            "aws_ssm_open",
            json!({
                "sourceId":source_id,"region":"ap-southeast-1","instanceId":"i-0123456789abcdef0",
                "accountId":"123456789012","sessionId":session_id,"cols":80,"rows":24
            }),
            &tx,
        )
        .await
        .unwrap_err();
        assert!(
            error.as_str().unwrap().contains("aws_login_required"),
            "{error}"
        );
        crate::commands::lifecycle::close_resource_and_wait(
            &state,
            &session_id,
            crate::state::SessionKind::Ssm,
            &owner,
        )
        .await
        .unwrap();
        assert!(state.ssm_sessions.lock().unwrap().is_empty());
        assert_eq!(
            state.lifecycle_sessions.lock().unwrap()[&session_id].phase(),
            crate::state::SessionPhase::Closed
        );
        for command in ["aws_ssm_write", "aws_ssm_resize"] {
            let error = dispatch_async(
                &state,
                &owner,
                command,
                json!({"sessionId":session_id,"data":[13],"cols":80,"rows":24}),
                &tx,
            )
            .await
            .unwrap_err();
            assert!(error.as_str().unwrap().contains("aws_ssm_not_found"));
        }
        dispatch_async(
            &state,
            &owner,
            "aws_signin_logout",
            json!({"sourceId":source_id}),
            &tx,
        )
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_session_shell_is_owned_and_persisted() {
        use crate::ai::{commands::AiTarget, shell::ShellKind};
        use crate::commands::lifecycle::{self, ReadySession};
        use crate::state::SessionKind;
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let other = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let id = uuid::Uuid::new_v4().to_string();
        let reservation =
            lifecycle::reserve_resource(&state, &id, SessionKind::Pty, owner.clone()).unwrap();
        let (_, handle) =
            crate::terminal::pty::spawn(id.clone(), 80, 24, Arc::new(|_, _| {}), None).unwrap();
        reservation.activate(ReadySession::Pty(handle)).unwrap();
        let (info, _) = crate::ai::commands::ai_mcp_session_start_impl(
            &state,
            headless_host(&state, &tx),
            owner.clone(),
            "shell-tab".into(),
            AiTarget::Local(id.clone()),
            "Manual shell".into(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(info.shell, ShellKind::Posix);
        let args = json!({
            "tabId": info.tab_id, "instanceId": info.instance_id, "shell": "powershell"
        });
        let error = dispatch_async(&state, &other, "ai_session_set_shell", args.clone(), &tx)
            .await
            .unwrap_err();
        assert!(error.as_str().unwrap().starts_with("__rssh_err__|"));
        let mut stale = args.clone();
        stale["instanceId"] = json!(uuid::Uuid::new_v4().to_string());
        assert!(
            dispatch_async(&state, &owner, "ai_session_set_shell", stale, &tx)
                .await
                .is_err()
        );
        let saved = dispatch_async(&state, &owner, "ai_session_set_shell", args, &tx)
            .await
            .unwrap();
        assert_eq!(saved["shell"], "powershell");
        assert_eq!(saved["instance_id"], info.instance_id);
        assert_eq!(
            crate::db::ai_conversation::get(&state.db, &info.conversation_id)
                .unwrap()
                .unwrap()
                .shell,
            ShellKind::Powershell
        );
        lifecycle::close_ai_session(&state, &info.tab_id, &owner, Some(&info.instance_id))
            .await
            .unwrap();
        lifecycle::close_resource_and_wait(&state, &id, SessionKind::Pty, &owner)
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discovery_save_rejects_stale_snapshot_before_grant_cleanup() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let first = json!({"id":uuid::Uuid::new_v4().to_string(),"name":"First",
            "enabled":true,"platform":"aws_native","region":"us-east-1"});
        let added = json!({"id":uuid::Uuid::new_v4().to_string(),"name":"Added",
            "enabled":true,"platform":"aws_native","region":"us-east-1"});
        let expected = json!([first]);
        let current = json!([first, added]);
        // The optional argument keeps older clients' payloads valid.
        dispatch_async(
            &state,
            &owner,
            "save_dynamic_discovery_sources",
            json!({"sources":expected}),
            &tx,
        )
        .await
        .unwrap();
        dispatch_async(
            &state,
            &owner,
            "save_dynamic_discovery_sources",
            json!({"sources":current,"expectedSources":expected}),
            &tx,
        )
        .await
        .unwrap();
        let source_id = added["id"].as_str().unwrap();
        let key = rssh_core::aws::auth::credential_key(source_id);
        state.secret_store.set(&key, "saved-grant").unwrap();
        for auth_commit in [
            Value::Null,
            json!({"source_id":first["id"],"login_id":uuid::Uuid::new_v4().to_string()}),
        ] {
            let error = dispatch_async(
                &state,
                &owner,
                "save_dynamic_discovery_sources",
                json!({"sources":expected,"expectedSources":expected,"authCommit":auth_commit}),
                &tx,
            )
            .await
            .unwrap_err();
            let wire = error
                .as_str()
                .unwrap()
                .strip_prefix("__rssh_err__|")
                .unwrap();
            let error: Value = serde_json::from_str(wire).unwrap();
            assert_eq!(error["code"], "dynamic_discovery_sources_changed");
            assert_eq!(
                state.secret_store.get(&key).unwrap().as_deref(),
                Some("saved-grant")
            );
            let saved = crate::commands::discovery::list_dynamic_discovery_sources(&state).unwrap();
            assert_eq!(saved.len(), 2);
            assert!(saved.iter().any(|source| source.id == source_id));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discovery_save_rejects_foreign_or_unfinished_login_drafts() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let other = SessionOwner::Headless(uuid::Uuid::new_v4());
        let source_id = uuid::Uuid::new_v4().to_string();
        let (tx, _rx) = mpsc::unbounded_channel();
        let login = dispatch_async(
            &state,
            &owner,
            "aws_signin_start",
            json!({"sourceId":source_id,"region":"us-east-1"}),
            &tx,
        )
        .await
        .unwrap();
        let request = json!({
            "sources":[{"id":source_id,"name":"Draft AWS","enabled":true,
                "platform":"aws_native","region":"us-east-1","only_ssm_available":false}],
            "authCommit":{"source_id":source_id,"login_id":login["login_id"]}
        });
        let foreign = dispatch_async(
            &state,
            &other,
            "save_dynamic_discovery_sources",
            request.clone(),
            &tx,
        )
        .await
        .unwrap_err();
        assert!(foreign
            .as_str()
            .unwrap()
            .contains("aws_login_owner_mismatch"));
        assert!(dispatch_async(
            &state,
            &owner,
            "save_dynamic_discovery_sources",
            request,
            &tx,
        )
        .await
        .is_err());
        assert!(
            crate::commands::discovery::list_dynamic_discovery_sources(&state)
                .unwrap()
                .is_empty()
        );
        assert!(!state
            .secret_store
            .exists(&rssh_core::aws::auth::credential_key(&source_id))
            .unwrap());
        dispatch_async(
            &state,
            &owner,
            "aws_signin_cancel",
            json!({"sourceId":source_id,"loginId":login["login_id"]}),
            &tx,
        )
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discovery_save_waits_for_auth_lock_without_blocking_the_runtime() {
        let (state, _dir) = test_state();
        let lock_path = state.data_dir.join("aws-auth.lock");
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(lock_path)
                .unwrap();
            lock.lock().unwrap();
            ready_tx.send(()).unwrap();
            // A watchdog makes the broken synchronous implementation fail
            // rather than deadlocking the test runner forever.
            release_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .is_ok()
        });
        ready_rx.await.unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let _ = release_tx.send(());
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let sources = json!([{
            "id": "cli-source", "name": "CLI source", "enabled": false,
            "platform": "aws_ssm", "profile": "", "region": "us-east-1",
            "only_ssm_available": false
        }]);
        let saved = dispatch_async(
            &state,
            &owner,
            "save_dynamic_discovery_sources",
            json!({ "sources": sources }),
            &tx,
        )
        .await;
        let released_by_runtime = tokio::task::spawn_blocking(move || holder.join().unwrap())
            .await
            .unwrap();
        release.await.unwrap();
        assert!(
            released_by_runtime,
            "saving discovery sources blocked the current-thread runtime until the watchdog released the auth lock"
        );
        saved.unwrap();
        assert_eq!(
            crate::commands::discovery::list_dynamic_discovery_sources(&state)
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_discovery_tags_match_in_order_and_reject_stale_edits() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let run = |cmd, args| dispatch_async(&state, &owner, cmd, args, &tx);
        let tags = json!([{
            "id": "pay", "name": "Payments", "pattern": "^pay-(api|worker)-[0-9]+$",
            "color": "#AB2345", "terminal_waves_enabled": true
        }, {
            "id": "api", "name": "API", "pattern": "(?i)api",
            "color": "#45ABEF", "terminal_waves_enabled": false
        }]);
        assert_eq!(
            run("list_discovery_tags", json!({})).await.unwrap(),
            json!([])
        );
        run(
            "save_discovery_tags",
            json!({"tags": tags, "expectedTags": []}),
        )
        .await
        .unwrap();
        assert_eq!(
            run(
                "match_discovery_tags",
                json!({
                    "patterns": [tags[0]["pattern"], tags[1]["pattern"]],
                    "names": ["pay-api-01", "other-API", "db"]
                })
            )
            .await
            .unwrap(),
            json!([0, 1, null])
        );
        let stale = run(
            "save_discovery_tags",
            json!({"tags": [], "expectedTags": []}),
        )
        .await
        .unwrap_err();
        assert!(stale.as_str().unwrap().contains("discovery_tags_changed"));
        assert_eq!(run("list_discovery_tags", json!({})).await.unwrap(), tags);
        run(
            "save_discovery_tags",
            json!({"tags": [], "expectedTags": tags}),
        )
        .await
        .unwrap();
        assert_eq!(
            run("list_discovery_tags", json!({})).await.unwrap(),
            json!([])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_aws_connection_preference_checks_target_and_stale_edits() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let id = uuid::Uuid::new_v4().to_string();
        let source = json!({"id":id, "name":"Test", "enabled":true,
            "platform":"aws_native", "region":"us-east-1"});
        let save_sources = |sources: Value| {
            dispatch_async(
                &state,
                &owner,
                "save_dynamic_discovery_sources",
                json!({"sources": sources}),
                &tx,
            )
        };
        save_sources(json!([source])).await.unwrap();
        let login = || {
            state.secret_store.set(
                &rssh_core::aws::auth::credential_key(&id),
                &json!({"account_id":"123456789012", "signin_region":"us-east-1", "arn":"test",
                "access_key_id":"", "secret_access_key":"", "session_token":"", "expires_at":0,
                "refresh_token":"", "dpop_key":""})
                .to_string(),
            )
        };
        login().unwrap();
        let mut target = json!({"type":"aws_native", "source_id":id, "account_id":"123456789012",
            "region":"us-east-1", "instance_id":"i-0123456789abcdef0"});
        let ssh = json!({"credential_id":"ops", "document_name":"ssh-session-mgmt"});
        let save = |target: &Value, ssh: &Value| {
            dispatch_async(
                &state,
                &owner,
                "save_aws_connection_preference",
                json!({"target":target, "ssh":ssh}),
                &tx,
            )
        };
        let error = save(&target, &ssh).await.unwrap_err();
        assert!(
            error.as_str().unwrap().contains("credential_not_found"),
            "{error}"
        );
        crate::db::credential::insert(
            &state.db,
            &serde_json::from_value(json!({
                "id":"ops", "name":"Ops", "username":"ec2-user", "type":"agent"
            }))
            .unwrap(),
        )
        .unwrap();
        // CLI hex digits can differ in case from the discovered ID, even on reset.
        let set_cli = |instance, options| {
            crate::commands::discovery::set_aws_instance_connection(
                &state.db,
                &state.aws_auth,
                &state.data_dir,
                &id,
                instance,
                options,
            )
        };
        assert!(set_cli("i-1", None).is_err());
        let cli_id = "i-0123456789ABCDEF0";
        set_cli(cli_id, Some(serde_json::from_value(ssh.clone()).unwrap())).unwrap();
        let read = |targets: Value| {
            dispatch_async(
                &state,
                &owner,
                "get_aws_connection_preferences",
                json!({"targets":targets}),
                &tx,
            )
        };
        let mut batch = vec![target.clone()];
        for (field, value) in [
            ("source_id", json!(uuid::Uuid::new_v4())),
            ("account_id", json!("111111111111")),
            ("region", json!("us-west-2")),
            ("instance_id", json!("i-01234567")),
        ] {
            let mut other = target.clone();
            other[field] = value;
            batch.push(other);
        }
        batch.push(target.clone());
        assert_eq!(
            read(json!(batch)).await.unwrap(),
            json!([ssh, null, null, null, null, ssh])
        );
        let mut invalid = target.clone();
        invalid["instance_id"] = json!("i-1");
        assert!(read(json!([target, invalid])).await.is_err());
        invalid["type"] = json!("aws_ssm");
        invalid["profile"] = json!("default");
        invalid["instance_id"] = target["instance_id"].clone();
        assert!(read(json!([invalid])).await.is_err());
        let error = save(&target, &Value::Null).await.unwrap_err();
        assert!(error
            .as_str()
            .unwrap()
            .contains("dynamic_discovery_sources_changed"));
        let mut other = target.clone();
        other["account_id"] = json!("111111111111");
        let error = save(&other, &ssh).await.unwrap_err();
        assert!(error.as_str().unwrap().contains("aws_identity_mismatch"));
        target["ssh"] = ssh.clone();
        save(&target, &Value::Null).await.unwrap();
        target["ssh"] = Value::Null;
        save(&target, &ssh).await.unwrap();
        set_cli(cli_id, None).unwrap();
        let mut stale = target.clone();
        stale["ssh"] = ssh.clone();
        assert_eq!(read(json!([stale])).await.unwrap(), json!([null]));
        save(&target, &ssh).await.unwrap();
        save_sources(json!([])).await.unwrap();
        assert!(save(&target, &ssh).await.is_err());
        save_sources(json!([source])).await.unwrap();
        login().unwrap();
        // Reusing the source ID must not resurrect its old SSH preferences.
        save(&target, &Value::Null).await.unwrap();

        let save_both = |target: &Value, other: &Value, ssh: &Value| {
            dispatch_async(
                &state,
                &owner,
                "save_aws_connection_preference",
                json!({"target":target, "otherTargets":[other], "ssh":ssh}),
                &tx,
            )
        };
        let mut peer = target.clone();
        peer["instance_id"] = json!("i-01234567");
        for (field, value) in [
            ("source_id", "another"),
            ("account_id", "999999999999"),
            ("region", "us-west-2"),
            ("instance_id", "i-1"),
            ("instance_id", "i-0123456789abcdef0"),
        ] {
            let mut invalid = peer.clone();
            invalid[field] = json!(value);
            assert!(save_both(&target, &invalid, &ssh).await.is_err(), "{field}");
        }
        save_both(&target, &peer, &ssh).await.unwrap();
        target["ssh"] = ssh.clone();
        // The peer is stale. Clearing both must leave the first instance intact.
        let error = save_both(&target, &peer, &Value::Null).await.unwrap_err();
        assert!(error
            .as_str()
            .unwrap()
            .contains("dynamic_discovery_sources_changed"));
        peer["ssh"] = ssh;
        save_both(&target, &peer, &Value::Null).await.unwrap();
        target["ssh"] = Value::Null;
        peer["ssh"] = Value::Null;
        save_both(&target, &peer, &Value::Null).await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_dynamic_discovery_limits_refresh_to_the_requested_source() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        // Each enabled source would report a missing login without making a network request.
        let sources = ["one", "two", "disabled"].map(|name| {
            json!({
                "id": uuid::Uuid::new_v4(), "name": name, "enabled": name != "disabled",
                "platform": "aws_native", "region": "us-east-1"
            })
        });
        dispatch_async(
            &state,
            &owner,
            "save_dynamic_discovery_sources",
            json!({ "sources": sources }),
            &tx,
        )
        .await
        .unwrap();
        let discover = |args| dispatch_async(&state, &owner, "discover_dynamic_targets", args, &tx);
        let one = discover(json!({ "sourceId": sources[1]["id"] }))
            .await
            .unwrap();
        assert_eq!(one["errors"].as_array().unwrap().len(), 1);
        assert_eq!(one["errors"][0]["source_id"], sources[1]["id"]);
        for id in [sources[2]["id"].clone(), json!("removed")] {
            assert_eq!(
                discover(json!({ "sourceId": id })).await.unwrap(),
                json!({ "targets": [], "errors": [] }),
            );
        }
        let all = discover(json!({})).await.unwrap();
        assert_eq!(all["errors"].as_array().unwrap().len(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_dynamic_discovery_round_trips_sources_and_skips_disabled_sources() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let sources = json!([{
            "id": "docker-dev", "name": "Docker Dev", "enabled": false,
            "platform": "docker", "context": "local", "shell": "sh"
        }, {
            "id": "aws-prod", "name": "AWS Production", "enabled": false,
            "platform": "aws_ssm", "profile": "", "region": "ap-southeast-1",
            "only_ssm_available": true
        }]);
        let capabilities =
            dispatch_async(&state, &owner, "get_runtime_capabilities", json!({}), &tx)
                .await
                .unwrap();
        assert_eq!(capabilities["localDiscovery"], true);
        assert_eq!(
            dispatch_async(
                &state,
                &owner,
                "save_dynamic_discovery_sources",
                json!({ "sources": sources }),
                &tx,
            )
            .await
            .unwrap(),
            Value::Null,
        );
        assert_eq!(
            dispatch_async(
                &state,
                &owner,
                "list_dynamic_discovery_sources",
                json!({}),
                &tx
            )
            .await
            .unwrap(),
            sources,
        );
        assert_eq!(
            dispatch_async(&state, &owner, "discover_dynamic_targets", json!({}), &tx)
                .await
                .unwrap(),
            json!({ "targets": [], "errors": [] }),
        );

        let error = dispatch_async(
            &state,
            &owner,
            "save_dynamic_discovery_sources",
            json!({ "sources": [sources[0], sources[0]] }),
            &tx,
        )
        .await
        .unwrap_err();
        let payload = error
            .as_str()
            .unwrap()
            .strip_prefix("__rssh_err__|")
            .unwrap();
        let error: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(error["code"], "dynamic_discovery_duplicate_id");
        assert_eq!(
            dispatch_async(
                &state,
                &owner,
                "list_dynamic_discovery_sources",
                json!({}),
                &tx
            )
            .await
            .unwrap(),
            sources,
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_dynamic_discovery_tool_commands_validate_the_platform() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        for command in [
            "dynamic_discovery_tool_status",
            "list_dynamic_discovery_contexts",
        ] {
            let error = dispatch_async(
                &state,
                &owner,
                command,
                json!({ "platform": "unsupported" }),
                &tx,
            )
            .await
            .unwrap_err();
            assert!(error.as_str().unwrap().starts_with("bad arg 'platform':"));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_dynamic_connector_preserves_engine_validation_errors() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let spec = json!({
            "type": "aws_ssm", "profile": "", "region": "",
            "instance_id": "i-0123456789abcdef0", "account_id": "123456789012",
            "shell": "sh"
        });
        for (session_id, expected_code) in [
            ("invalid".to_owned(), "session_id_invalid"),
            (
                uuid::Uuid::new_v4().to_string(),
                "dynamic_discovery_connector_invalid",
            ),
        ] {
            let error = dispatch_async(
                &state,
                &owner,
                "pty_spawn_connector",
                json!({ "spec": spec, "sessionId": session_id, "cols": 80, "rows": 24 }),
                &tx,
            )
            .await
            .unwrap_err();
            let payload = error
                .as_str()
                .unwrap()
                .strip_prefix("__rssh_err__|")
                .unwrap();
            let error: Value = serde_json::from_str(payload).unwrap();
            assert_eq!(error["code"], expected_code);
            assert!(state.lifecycle_sessions.lock().unwrap().is_empty());
            assert!(state.pty_sessions.lock().unwrap().is_empty());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_system_prompt_edits_round_trip_as_settings() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let initial = dispatch_async(&state, &owner, "ai_settings_get", json!({}), &tx)
            .await
            .unwrap();
        assert_eq!(initial["system_prompt"], crate::ai::prompts::SYSTEM);
        let listed = dispatch_async(&state, &owner, "ai_list_skills", json!({}), &tx)
            .await
            .unwrap();
        assert!(listed.as_array().unwrap().is_empty());

        let content = "  先检查证据。\nExplain uncertainty clearly.  \n\n";
        assert_eq!(
            dispatch_async(
                &state,
                &owner,
                "ai_settings_set",
                json!({ "patch": { "systemPrompt": content } }),
                &tx,
            )
            .await
            .unwrap(),
            Value::Null,
        );
        let saved = dispatch_async(&state, &owner, "ai_settings_get", json!({}), &tx)
            .await
            .unwrap();
        assert_eq!(saved["system_prompt"], content);
        assert_eq!(
            crate::db::settings::get(&state.db, crate::ai::prompts::SYSTEM_PROMPT_KEY)
                .unwrap()
                .as_deref(),
            Some(content),
        );

        dispatch_async(
            &state,
            &owner,
            "ai_settings_set",
            json!({ "patch": { "autoRunCommand": false } }),
            &tx,
        )
        .await
        .unwrap();
        let saved = dispatch_async(&state, &owner, "ai_settings_get", json!({}), &tx)
            .await
            .unwrap();
        assert_eq!(saved["system_prompt"], content);
        assert_eq!(
            dispatch_async(
                &state,
                &owner,
                "ai_get_skill",
                json!({ "id": "general" }),
                &tx
            )
            .await
            .unwrap(),
            Value::Null,
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_mcp_commands_preserve_owner_isolation() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let other = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let initial = dispatch_async(&state, &owner, "mcp_status", json!({}), &tx)
            .await
            .unwrap();
        assert!(initial["endpoint"].is_null());
        let started = dispatch_async(&state, &owner, "mcp_start", json!({}), &tx)
            .await
            .unwrap();
        assert!(started["endpoint"]["url"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:"));
        assert_eq!(started["sessions"], json!([]));
        let isolated = dispatch_async(&state, &other, "mcp_status", json!({}), &tx)
            .await
            .unwrap();
        assert!(isolated["endpoint"].is_null());
        assert_eq!(initial["requests"], json!([]));
        assert!(dispatch_async(
            &state,
            &other,
            "mcp_register_session",
            json!({"sessionId":"missing", "tabId":"tab", "label":"test"}),
            &tx
        )
        .await
        .is_err());
        dispatch_async(&state, &other, "mcp_stop", json!({}), &tx)
            .await
            .unwrap();
        assert!(dispatch_async(&state, &owner, "mcp_status", json!({}), &tx)
            .await
            .unwrap()["endpoint"]
            .is_object());
        dispatch_async(&state, &owner, "mcp_stop", json!({}), &tx)
            .await
            .unwrap();
        assert!(dispatch_async(&state, &owner, "mcp_status", json!({}), &tx)
            .await
            .unwrap()["endpoint"]
            .is_null());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_import_yields_while_waiting_for_codex_auth_lock() {
        use crate::ai::codex_auth;

        let (state, _dir) = test_state();
        let provider_id = "codex-import-test";
        crate::db::ai_provider::upsert(
            &state.db,
            &crate::db::ai_provider::ProviderRow {
                id: provider_id.into(),
                name: "Codex".into(),
                protocol: codex_auth::PROTOCOL.into(),
                endpoint: codex_auth::ENDPOINT.into(),
                model: String::new(),
            },
        )
        .unwrap();
        let credential_key = codex_auth::credential_key(provider_id);
        state
            .secret_store
            .set(&credential_key, "test-grant")
            .unwrap();
        let lock = std::fs::File::create(state.data_dir.join("codex-auth.lock")).unwrap();
        lock.lock().unwrap();

        // Like a refresh awaiting HTTP, releasing the auth lock requires the
        // runtime to poll another task. An OS-thread watchdog releases it even
        // if import blocks the runtime, so the regression fails instead of hangs.
        let (release, released) = std::sync::mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            let progressed = released
                .recv_timeout(std::time::Duration::from_secs(3))
                .is_ok();
            lock.unlock().unwrap();
            progressed
        });
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        // spawn never polls synchronously; there is no yield before dispatch.
        let refresh_completion = tokio::spawn(async move { release.send(()).is_ok() });
        let result = dispatch_async(
            &state,
            &owner,
            "import_config",
            json!({"json": json!({"ai": {"providers": []}}).to_string()}),
            &tx,
        )
        .await;
        let completed = refresh_completion.await.unwrap();
        let progressed = watchdog.join().unwrap();
        assert!(
            progressed && completed,
            "import blocked the single-threaded runtime"
        );
        assert_eq!(result.unwrap(), Value::Null);
        assert!(crate::db::ai_provider::get(&state.db, provider_id)
            .unwrap()
            .is_none());
        assert!(!state.secret_store.exists(&credential_key).unwrap());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_import_preserves_coded_errors() {
        let (state, _dir) = test_state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::unbounded_channel();
        let error = dispatch_async(&state, &owner, "import_config", json!({"json": "{"}), &tx)
            .await
            .unwrap_err();
        let payload = error
            .as_str()
            .unwrap()
            .strip_prefix("__rssh_err__|")
            .unwrap();
        let error: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(error["code"], "json_parse_failed");
    }

    #[test]
    fn headless_timeline_target_arg_is_optional() {
        let target: Option<crate::ai::commands::AiTarget> =
            arg(&json!({ "id": "conversation" }), "target").unwrap();
        assert!(target.is_none());
    }

    #[test]
    fn ai_instance_mismatch_uses_the_coded_headless_wire_format() {
        assert_eq!(
            err_value(AppError::not_found("ai_session_not_found", json!({}))),
            json!(r#"__rssh_err__|{"code":"ai_session_not_found","params":{}}"#)
        );
    }

    #[test]
    fn headless_command_result_fields_match_tauri_types() {
        let valid = json!({ "exitCode": -1, "timedOut": false });
        assert_eq!(arg::<i32>(&valid, "exitCode").unwrap(), -1);
        assert!(!arg::<bool>(&valid, "timedOut").unwrap());
        assert_eq!(
            arg::<Option<bool>>(&valid, "earlyTerminated").unwrap(),
            None
        );

        let overflow = json!({ "exitCode": i64::from(i32::MAX) + 1 });
        assert!(arg::<i32>(&overflow, "exitCode").is_err());
        assert!(arg::<i32>(&json!({}), "exitCode").is_err());
        assert!(arg::<bool>(&json!({}), "timedOut").is_err());
    }

    async fn serve_one(
        state: Arc<AppState>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<ConnResult>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            handle_conn(stream, "test-launch-token".into(), state, None).await
        });
        (address, task)
    }

    #[tokio::test]
    async fn cli_control_tracks_the_existing_headless_connection_owner() {
        let (state, _directory) = test_state();
        let service = crate::mcp::control::ControlService::start(state.clone(), "headless")
            .await
            .unwrap();
        let descriptor = rssh_core::mcp_control::read_descriptors(&state.data_dir)
            .unwrap()
            .descriptors
            .remove(0);
        use rssh_core::mcp_control::{request, ControlRequest};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let control = service.control.clone();
        let host_state = state.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_conn(stream, "test-launch-token".into(), state, Some(control)).await
        });
        let stream = TcpStream::connect(address).await.unwrap();
        let (mut socket, _) = tokio_tungstenite::client_async(
            format!("ws://{address}/?token=test-launch-token"),
            stream,
        )
        .await
        .unwrap();
        socket
            .send(Message::Text(
                json!({"type":"invoke", "id":1, "cmd":"mcp_status", "args":{}}).to_string(),
            ))
            .await
            .unwrap();
        let reply: Value =
            serde_json::from_slice(&socket.next().await.unwrap().unwrap().into_data()).unwrap();
        assert_eq!(reply["ok"], true);
        let owner_id = reply["result"]["scope_id"].as_str().unwrap();
        let targets = request(&descriptor.endpoint, &ControlRequest::Targets)
            .await
            .unwrap();
        assert_eq!(targets["targets"][0]["owner_id"], owner_id);
        let owner =
            SessionOwner::Headless(owner_id.strip_prefix("headless-").unwrap().parse().unwrap());
        let pending = crate::commands::lifecycle::reserve_generated_resource(
            &host_state,
            SessionKind::Sftp,
            owner.clone(),
        )
        .unwrap();
        let query = ControlRequest::SessionStatus {
            owner_id: owner_id.into(),
        };
        let status = request(&descriptor.endpoint, &query).await.unwrap();
        assert_eq!(status["instance_id"], descriptor.instance_id);
        assert_eq!(status["owner_id"], owner_id);
        assert_eq!(status["sftp"][0]["sftp_id"], pending.id());
        assert!(host_state.agent_bridge.endpoint(&owner).unwrap().is_none());
        drop(pending);
        let started = request(
            &descriptor.endpoint,
            &ControlRequest::Start {
                owner_id: owner_id.into(),
            },
        )
        .await
        .unwrap();
        assert!(started.get("error").is_none(), "{started}");
        assert!(started["headers"]["Authorization"]
            .as_str()
            .unwrap()
            .starts_with("Bearer "));
        let event: Value =
            serde_json::from_slice(&socket.next().await.unwrap().unwrap().into_data()).unwrap();
        assert_eq!(event["event"], format!("mcp:changed:{owner_id}"));
        let stopped = request(
            &descriptor.endpoint,
            &ControlRequest::Stop {
                owner_id: owner_id.into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(stopped["running"], false);
        assert!(stopped["connection"].is_null());
        let event: Value =
            serde_json::from_slice(&socket.next().await.unwrap().unwrap().into_data()).unwrap();
        assert_eq!(event["event"], format!("mcp:changed:{owner_id}"));
        socket.close(None).await.unwrap();
        server.await.unwrap().unwrap();
        let targets = request(&descriptor.endpoint, &ControlRequest::Targets)
            .await
            .unwrap();
        assert_eq!(targets["targets"], json!([]));
        assert_eq!(
            request(&descriptor.endpoint, &query).await.unwrap()["error"]["code"],
            "mcp_owner_unavailable"
        );
        let gone = request(
            &descriptor.endpoint,
            &ControlRequest::Start {
                owner_id: owner_id.into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(gone["error"]["code"], "mcp_owner_unavailable");
    }

    #[tokio::test]
    async fn stopped_cli_control_does_not_block_headless_websocket_commands() {
        let (state, _directory) = test_state();
        let service = crate::mcp::control::ControlService::start(state.clone(), "headless")
            .await
            .unwrap();
        service.shutdown();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let control = service.control.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_conn(stream, "test-launch-token".into(), state, Some(control)).await
        });
        let stream = TcpStream::connect(address).await.unwrap();
        let (mut client, _) = tokio_tungstenite::client_async(
            format!("ws://{address}/?token=test-launch-token"),
            stream,
        )
        .await
        .unwrap();
        for (id, command) in [(1, "get_runtime_capabilities"), (2, "list_groups")] {
            client
                .send(Message::Text(
                    json!({"type":"invoke", "id":id, "cmd":command, "args":{}}).to_string(),
                ))
                .await
                .unwrap();
            let response = tokio::time::timeout(std::time::Duration::from_secs(5), client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let response: Value = serde_json::from_slice(&response.into_data()).unwrap();
            assert_eq!(response["type"], "response");
            assert_eq!(response["id"], id);
            assert_eq!(response["ok"], true);
            if command == "get_runtime_capabilities" {
                assert_eq!(response["result"]["cliInstall"], false);
            } else {
                assert!(response["result"].is_array());
            }
        }
        client.close(None).await.unwrap();
        drop(client);
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn standalone_server_serves_the_built_frontend() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (state, _directory) = test_state();
        let (address, server) = serve_one(state).await;
        let mut client = TcpStream::connect(address).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read_to_string(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("<html"));
        assert!(response.contains("/assets/"));
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn standalone_websocket_preserves_authentication_and_command_contract() {
        let (state, _directory) = test_state();
        let (address, server) = serve_one(state.clone()).await;
        let stream = TcpStream::connect(address).await.unwrap();
        let rejected =
            tokio_tungstenite::client_async(format!("ws://{address}/?token=wrong"), stream).await;
        assert!(
            matches!(rejected, Err(tokio_tungstenite::tungstenite::Error::Http(response))
            if response.status() == http::StatusCode::UNAUTHORIZED)
        );
        assert!(server.await.unwrap().is_err());

        let (address, server) = serve_one(state).await;
        let stream = TcpStream::connect(address).await.unwrap();
        let (mut client, _) = tokio_tungstenite::client_async(
            format!("ws://{address}/?token=test-launch-token"),
            stream,
        )
        .await
        .unwrap();
        for (id, command) in [(1, "list_groups"), (2, "get_runtime_capabilities")] {
            client
                .send(Message::Text(
                    json!({
                        "type": "invoke", "id": id, "cmd": command, "args": {}
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
            let response = tokio::time::timeout(std::time::Duration::from_secs(5), client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let response: Value = serde_json::from_slice(&response.into_data()).unwrap();
            assert_eq!(response["type"], "response");
            assert_eq!(response["id"], id);
            assert_eq!(response["ok"], true);
            if command == "list_groups" {
                assert!(response["result"].is_array());
            } else {
                assert_eq!(response["result"]["cliInstall"], false);
                assert_eq!(response["result"]["plugins"], false);
            }
        }
        client.close(None).await.unwrap();
        drop(client);
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
