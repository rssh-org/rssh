//! Config sync — one import path, two merge tiers.
//!
//! **merge_import** is the single import entry point for every path — file
//! `import` / `rssh config import` AND `github_pull` / `webdav_pull` /
//! `rssh config github pull` / `rssh config webdav pull`.
//!
//! Tier 1 — grouped entities (credentials / profiles / forwards / groups /
//! serial_profiles / telnet_profiles): incremental upsert by identity. Each
//! device's host inventory is additive — local-only rows survive and a delete
//! on one device is never propagated to another.
//!
//! Tier 2 — everything else (skills / highlights / snippets / ai_redact_rules
//! / command_block_redaction / ai_command_blacklist / ai): full replace.
//! These are preferences, not per-device inventory: when a category key is
//! present the local set becomes exactly the payload's content (an explicit
//! empty array wipes it) — delete propagation is the point.
//!
//! A missing (or null) top-level key means "that category was not synced" →
//! the corresponding local table is left untouched. Per-row failures are
//! collected and reported together, never aborting the rest of the import.
//!
//! An empty credential secret preserves a local secret only for the same
//! authentication type. A type conflict is reported without changing it. Telnet
//! login scripts carry an explicit upload-policy bit: empty + disabled means
//! preserve (scrubbed), while empty + enabled means propagate an intentional
//! script clear. Dynamic discovery sources are device-local and never sync;
//! a legacy payload carrying that key is ignored.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::db::ai_command_blacklist::{self, BlacklistRow};
use crate::db::ai_redact_rule::{self, RedactRuleRow};
use crate::db::command_block_redact_rule;
use crate::db::{
    credential, forward, group, highlight, profile, serial_profile, snippet, telnet_profile, Db,
};
use crate::error::{AppError, AppResult};
use crate::models::{
    Credential, Forward, ForwardRule, Group, HighlightRule, ProfileInput, SerialProfile, Snippet,
    TelnetProfile,
};
use crate::secret::{cred_secret_key, telnet_login_script_key, SecretStore};
use crate::telnet_profile::{self as telnet_profiles, LoginScriptIntent};

/// Structured record of a failed item. `aggregate_failure` serializes the whole
/// Vec into AppError params so the frontend can render every failure at once,
/// instead of the user retrying repeatedly to discover them one by one.
#[derive(Debug, Clone)]
pub struct ImportError {
    pub kind: &'static str,
    pub name: Option<String>,
    pub code: String,
}

#[derive(Deserialize)]
struct LegacyForwardImport {
    id: String,
    name: String,
    profile_id: String,
    #[serde(default)]
    group_id: Option<String>,
    #[serde(flatten)]
    rule: ForwardRule,
}

#[derive(Debug, Serialize, Deserialize)]
struct CommandBlockRedaction {
    prompt_enabled: bool,
    prompt_replacement: String,
    rules: Vec<command_block_redact_rule::RedactRuleRow>,
}

fn command_block_redaction(db: &Db) -> AppResult<CommandBlockRedaction> {
    let prompt_enabled = crate::db::settings::get(db, "command_block_prompt_redact_enabled")?
        .is_none_or(|value| value != "false");
    let prompt_replacement = crate::db::settings::get(db, "command_block_prompt_replacement")?
        .unwrap_or_else(|| "anonymous@rssh".into());
    Ok(CommandBlockRedaction {
        prompt_enabled,
        prompt_replacement,
        rules: command_block_redact_rule::list(db)?,
    })
}

fn parse_forward_import(value: Value) -> serde_json::Result<Forward> {
    if value.get("rules").is_some() {
        return serde_json::from_value(value);
    }

    // One-way migration: old backups are readable, but new exports never emit
    // the inline rule fields that old clients require.
    serde_json::from_value::<LegacyForwardImport>(value).map(|legacy| Forward {
        id: legacy.id,
        name: legacy.name,
        profile_id: legacy.profile_id,
        group_id: legacy.group_id,
        rules: vec![legacy.rule],
    })
}

fn aggregate_failure(errs: Vec<ImportError>) -> AppError {
    let count = errs.len();
    let details = errs
        .iter()
        .map(|e| {
            let name = e.name.as_deref().unwrap_or("?");
            format!("• {} '{}' ({})", e.kind, name, e.code)
        })
        .collect::<Vec<_>>()
        .join("\n");
    AppError::other(
        "import_partial_failed",
        json!({
            "count": count,
            "details": details,
        }),
    )
}

// ---------------------------------------------------------------------------
// merge_import — grouped categories upsert, everything else replaces
// ---------------------------------------------------------------------------

/// Two-tier import (see the module doc): grouped categories upsert by identity
/// and never propagate deletes; every other carried category fully replaces
/// its local set. A single item's failure does not abort the others. `data_dir`
/// is the app data directory, used by file-backed categories (snippets) that
/// live outside the DB.
pub fn merge_import(db: &Db, ss: &dyn SecretStore, data_dir: &Path, data: &Value) -> AppResult<()> {
    let mut errors: Vec<ImportError> = Vec::new();

    if let Some(arr) = data["credentials"].as_array() {
        for item in arr {
            match serde_json::from_value::<Credential>(item.clone()) {
                Ok(c) => {
                    if let Err(e) =
                        credential::write_with_secret(db, ss, &c, credential::Write::Import)
                    {
                        errors.push(ImportError {
                            kind: "credential",
                            name: Some(c.name),
                            code: e.code().to_string(),
                        });
                    }
                }
                Err(_) => errors.push(ImportError {
                    kind: "credential",
                    name: None,
                    code: "parse_failed".into(),
                }),
            }
        }
    }
    if let Some(arr) = data["profiles"].as_array() {
        for item in arr {
            match serde_json::from_value::<ProfileInput>(item.clone()) {
                Ok(mut input) => {
                    if let Err(e) = profile::write_input(db, &mut input, profile::Write::Upsert) {
                        errors.push(ImportError {
                            kind: "profile",
                            name: Some(input.profile.name),
                            code: e.code().to_string(),
                        });
                    }
                }
                Err(_) => errors.push(ImportError {
                    kind: "profile",
                    name: None,
                    code: "parse_failed".into(),
                }),
            }
        }
    }
    if let Some(arr) = data["forwards"].as_array() {
        for item in arr {
            match parse_forward_import(item.clone()) {
                Ok(f) => {
                    if let Err(e) = forward::insert(db, &f) {
                        errors.push(ImportError {
                            kind: "forward",
                            name: Some(f.name),
                            code: e.code().to_string(),
                        });
                    }
                }
                Err(_) => errors.push(ImportError {
                    kind: "forward",
                    name: None,
                    code: "parse_failed".into(),
                }),
            }
        }
    }
    if let Some(arr) = data["serial_profiles"].as_array() {
        for item in arr {
            match serde_json::from_value::<SerialProfile>(item.clone()) {
                Ok(s) => {
                    if let Err(e) = serial_profile::insert(db, &s) {
                        errors.push(ImportError {
                            kind: "serial_profile",
                            name: Some(s.name),
                            code: e.code().to_string(),
                        });
                    }
                }
                Err(_) => errors.push(ImportError {
                    kind: "serial_profile",
                    name: None,
                    code: "parse_failed".into(),
                }),
            }
        }
    }
    if let Some(arr) = data["telnet_profiles"].as_array() {
        for item in arr {
            match serde_json::from_value::<TelnetProfile>(item.clone()) {
                Ok(t) => {
                    let update = if !t.login_script.is_empty() {
                        LoginScriptIntent::Set(t.login_script.clone())
                    } else if t.save_script_to_remote {
                        // When upload is explicitly enabled, an empty script is
                        // an intentional clear. With upload disabled it is only
                        // a scrubbed placeholder and must preserve local state.
                        LoginScriptIntent::Delete
                    } else {
                        LoginScriptIntent::Preserve
                    };
                    if let Err(e) = telnet_profiles::upsert(db, ss, &t, update) {
                        errors.push(ImportError {
                            kind: "telnet_profile",
                            name: Some(t.name.clone()),
                            code: e.code().to_string(),
                        });
                    }
                }
                Err(_) => errors.push(ImportError {
                    kind: "telnet_profile",
                    name: None,
                    code: "parse_failed".into(),
                }),
            }
        }
    }
    if let Some(arr) = data["groups"].as_array() {
        for item in arr {
            match serde_json::from_value::<Group>(item.clone()) {
                Ok(g) => {
                    if let Err(e) = group::insert(db, &g) {
                        errors.push(ImportError {
                            kind: "group",
                            name: Some(g.name),
                            code: e.code().to_string(),
                        });
                    }
                }
                Err(_) => errors.push(ImportError {
                    kind: "group",
                    name: None,
                    code: "parse_failed".into(),
                }),
            }
        }
    }
    // User skills mirror the payload.
    // Null (the scrubbed form) or a missing key leaves local skills untouched.
    if let Some(arr) = data
        .get("skills")
        .filter(|v| !v.is_null())
        .and_then(Value::as_array)
    {
        if let Err(e) = crate::db::ai_skill::clear_all(db) {
            errors.push(ImportError {
                kind: "skill",
                name: None,
                code: e.code().to_string(),
            });
        }
        for item in arr {
            match parse_skill(item) {
                Ok(Some(s)) => {
                    if let Err(e) = crate::db::ai_skill::upsert(db, &s) {
                        errors.push(ImportError {
                            kind: "skill",
                            name: Some(s.id),
                            code: e.code().to_string(),
                        });
                    }
                }
                Ok(None) => {} // builtin skip
                Err(_) => errors.push(ImportError {
                    kind: "skill",
                    name: None,
                    code: "parse_failed".into(),
                }),
            }
        }
    }
    // highlights — full replace; identity = keyword (no id is synced)
    if let Some(arr) = data["highlights"].as_array() {
        if let Err(e) = highlight::clear_all(db) {
            errors.push(ImportError {
                kind: "highlight",
                name: None,
                code: e.code().to_string(),
            });
        }
        for item in arr {
            match serde_json::from_value::<HighlightRule>(item.clone()) {
                Ok(h) => {
                    // upsert_by_keyword (not bare insert): it normalizes legacy
                    // 3-field rows (name seeded from keyword, plain text escaped
                    // to regex). After clear_all it always inserts — table is empty.
                    if let Err(e) = highlight::upsert_by_keyword(db, &h) {
                        errors.push(ImportError {
                            kind: "highlight",
                            name: Some(h.keyword),
                            code: e.code().to_string(),
                        });
                    }
                }
                Err(_) => errors.push(ImportError {
                    kind: "highlight",
                    name: None,
                    code: "parse_failed".into(),
                }),
            }
        }
    }
    // ai_redact_rules — full replace
    if let Some(arr) = data["ai_redact_rules"].as_array() {
        if let Err(e) = ai_redact_rule::clear_all(db) {
            errors.push(ImportError {
                kind: "ai_redact_rule",
                name: None,
                code: e.code().to_string(),
            });
        }
        for item in arr {
            match serde_json::from_value::<RedactRuleRow>(item.clone()) {
                Ok(r) => {
                    // Validating save (compilable + non-zero-width), never the raw
                    // upsert: a bad synced regex would otherwise persist and brick
                    // AI sessions on this device (compiled() is fail-closed). An
                    // invalid rule is rejected into `errors`, not written.
                    let rec = crate::ai::redact_rules::RedactRuleRecord {
                        id: r.id.clone(),
                        pattern: r.pattern,
                        replacement: r.replacement,
                    };
                    if let Err(e) = crate::ai::redact_rules::save(db, &rec) {
                        errors.push(ImportError {
                            kind: "ai_redact_rule",
                            name: Some(rec.id),
                            code: e.code().to_string(),
                        });
                    }
                }
                Err(_) => errors.push(ImportError {
                    kind: "ai_redact_rule",
                    name: None,
                    code: "parse_failed".into(),
                }),
            }
        }
    }
    // Command-block copy redaction is one category: prompt policy + independent
    // rules. New payloads use the generic key; the old image-specific key stays
    // readable for backups produced before text copying shared the policy. A
    // missing or null category leaves local configuration untouched.
    let command_block_redaction = data
        .get("command_block_redaction")
        .filter(|v| !v.is_null())
        .map(|value| ("command_block_redaction", value))
        .or_else(|| {
            data.get("command_block_image_redaction")
                .filter(|v| !v.is_null())
                .map(|value| ("command_block_image_redaction", value))
        });
    if let Some((category, value)) = command_block_redaction {
        match serde_json::from_value::<CommandBlockRedaction>(value.clone()) {
            Ok(incoming) => {
                if let Err(e) = crate::db::settings::set(
                    db,
                    "command_block_prompt_redact_enabled",
                    if incoming.prompt_enabled {
                        "true"
                    } else {
                        "false"
                    },
                ) {
                    errors.push(ImportError {
                        kind: "command_block_prompt_redaction",
                        name: None,
                        code: e.code().to_string(),
                    });
                }
                if let Err(e) = crate::db::settings::set(
                    db,
                    "command_block_prompt_replacement",
                    &incoming.prompt_replacement,
                ) {
                    errors.push(ImportError {
                        kind: "command_block_prompt_redaction",
                        name: None,
                        code: e.code().to_string(),
                    });
                }
                // Full replace: the prompt policy AND the rule set mirror the
                // payload — rules dropped on the source device disappear here.
                if let Err(e) = command_block_redact_rule::clear_all(db) {
                    errors.push(ImportError {
                        kind: "command_block_redact_rule",
                        name: None,
                        code: e.code().to_string(),
                    });
                }
                for rule in incoming.rules {
                    if let Err(e) = crate::commands::command_block::save_redact_rule(db, &rule) {
                        errors.push(ImportError {
                            kind: "command_block_redact_rule",
                            name: Some(rule.id),
                            code: e.code().to_string(),
                        });
                    }
                }
            }
            Err(_) => errors.push(ImportError {
                kind: category,
                name: None,
                code: "parse_failed".into(),
            }),
        }
    }
    // ai_command_blacklist — full replace; identity = name
    if let Some(arr) = data["ai_command_blacklist"].as_array() {
        if let Err(e) = ai_command_blacklist::clear_all(db) {
            errors.push(ImportError {
                kind: "ai_command_blacklist",
                name: None,
                code: e.code().to_string(),
            });
        }
        for item in arr {
            match serde_json::from_value::<BlacklistRow>(item.clone()) {
                Ok(b) => {
                    if let Err(e) = ai_command_blacklist::upsert(db, &b) {
                        errors.push(ImportError {
                            kind: "ai_command_blacklist",
                            name: Some(b.name),
                            code: e.code().to_string(),
                        });
                    }
                }
                Err(_) => errors.push(ImportError {
                    kind: "ai_command_blacklist",
                    name: None,
                    code: "parse_failed".into(),
                }),
            }
        }
    }
    // snippets — full replace; file-backed, the file mirrors the payload
    if let Some(arr) = data["snippets"].as_array() {
        let parsed: Result<Vec<Snippet>, _> = arr
            .iter()
            .map(|i| serde_json::from_value::<Snippet>(i.clone()))
            .collect();
        match parsed {
            Ok(snips) => {
                if let Err(e) = snippet::save(data_dir, &snips) {
                    errors.push(ImportError {
                        kind: "snippet",
                        name: None,
                        code: e.code().to_string(),
                    });
                }
            }
            Err(_) => errors.push(ImportError {
                kind: "snippet",
                name: None,
                code: "parse_failed".into(),
            }),
        }
    }
    // ai — provider settings (an object, not a list of rows); full mirror.
    // Gate on the real shape: a malformed non-null value (scalar/array) must
    // never reach the mirror, whose first move is clearing local config —
    // same rule as every array category's as_array gate.
    if let Some(ai) = data.get("ai").filter(|v| v.is_object()) {
        if let Err(e) = crate::ai::commands::import_ai_settings(db, ss, data_dir, ai) {
            errors.push(ImportError {
                kind: "ai_settings",
                name: None,
                code: e.code().to_string(),
            });
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(aggregate_failure(errors))
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn parse_skill(item: &Value) -> AppResult<Option<crate::db::ai_skill::UserSkill>> {
    use crate::ai::skills::SkillRecord;
    let s: SkillRecord = serde_json::from_value(item.clone()).map_err(|e| {
        AppError::config(
            "import_parse_failed",
            json!({ "field": "skills", "err": e.to_string() }),
        )
    })?;
    if s.builtin {
        return Ok(None);
    }
    Ok(Some(crate::db::ai_skill::UserSkill {
        id: s.id,
        name: s.name,
        description: s.description,
        content: s.content,
    }))
}

// ---------------------------------------------------------------------------
// Export — the counterpart to merge_import. One builder for every transport
// (GUI commands + headless server + `rssh` CLI) so the on-disk/on-GitHub shape
// can never drift between them.
// ---------------------------------------------------------------------------

/// Per-category sync toggles + the profile group filter. All booleans default
/// to ON (absent setting = included) so turning on sync keeps today's
/// "sync everything" behavior; the user opts OUT per category.
#[derive(Debug)]
pub struct SyncPrefs {
    skills: bool,
    highlights: bool,
    snippets: bool,
    ai_redact: bool,
    command_block_redact: bool,
    ai_blacklist: bool,
    ai: bool,
    /// Group filter shared by profiles / forwards / serial_profiles.
    /// `None` = everything (the "all groups" sentinel). `Some(ids)` = only rows
    /// whose group is in the set; the "" id matches ungrouped rows.
    profile_group_ids: Option<Vec<String>>,
}

/// What flavor of payload to build.
pub enum ExportMode {
    /// Full local backup: every category, every secret, no toggles.
    LocalBackup,
    /// Remote push (GitHub / WebDAV): apply per-category toggles + group filter;
    /// scrub the secret of credentials flagged local-only.
    RemotePush(SyncPrefs),
}

/// Read the per-category toggles + profile group filter from settings. The GUI
/// and `rssh config github push` / `rssh config webdav push` both feed the
/// result into `build_payload` so the same opt-outs apply no matter which
/// remote transport pushes to the shared repo / WebDAV endpoint.
pub fn read_sync_prefs(db: &Db) -> AppResult<SyncPrefs> {
    // Absent or any value other than "0" → on. Only an explicit "0" disables.
    let flag = |key: &str| -> AppResult<bool> {
        Ok(crate::db::settings::get(db, key)?.is_none_or(|v| v != "0"))
    };
    // Empty string / absent → None → all profiles (incl. ungrouped); this is
    // the "all groups selected" default. A JSON array → that exact set
    // (an empty array means sync no profiles). Malformed → error, never None:
    // silently falling back to None would widen a deliberately-narrowed export
    // back to every profile (a privacy leak), which is fail-OPEN, not safe.
    let profile_group_ids = match crate::db::settings::get(db, "sync_profile_group_ids")? {
        Some(s) if !s.trim().is_empty() => {
            Some(serde_json::from_str::<Vec<String>>(&s).map_err(|e| {
                AppError::config(
                    "sync_profile_group_ids_invalid",
                    json!({ "err": e.to_string() }),
                )
            })?)
        }
        _ => None,
    };
    Ok(SyncPrefs {
        skills: flag("sync_include_skills")?,
        highlights: flag("sync_include_highlights")?,
        ai_redact: flag("sync_include_ai_redact")?,
        command_block_redact: flag("sync_include_command_block_redact")?,
        ai_blacklist: flag("sync_include_ai_blacklist")?,
        snippets: flag("sync_include_snippets")?,
        ai: flag("sync_include_ai")?,
        profile_group_ids,
    })
}

fn to_val<T: serde::Serialize>(v: T) -> AppResult<Value> {
    serde_json::to_value(v)
        .map_err(|e| AppError::other("serde_failed", json!({ "err": e.to_string() })))
}

/// Apply the push-time group filter to any grouped category. `None` prefs (local
/// backup) or a `None` group filter (the "all groups" sentinel) keep everything;
/// `Some(ids)` retains only rows whose group is in the set — ungrouped rows
/// (group_id = None) drop out, exactly like profiles. Shared by profiles /
/// forwards / serial_profiles so the three filters can't drift apart.
fn retain_by_groups<T>(
    items: &mut Vec<T>,
    prefs: Option<&SyncPrefs>,
    group_of: impl Fn(&T) -> Option<&str>,
) {
    let Some(gids) = prefs.and_then(|p| p.profile_group_ids.as_ref()) else {
        return;
    };
    let set: std::collections::HashSet<&str> = gids.iter().map(String::as_str).collect();
    // An ungrouped row (group_id = None) keys to "" — selecting the "" sentinel
    // (the UI's "Ungrouped" chip) includes it. A real group id is never empty.
    items.retain(|it| set.contains(group_of(it).unwrap_or("")));
}

/// Build the export payload as a JSON value — the single source of truth for
/// the sync shape, shared by local export AND remote push (GUI *and* CLI) so the
/// JSON can't drift between them. On push, a disabled category's key is simply
/// omitted (absence = "not synced"); merge_import then leaves that local table
/// alone. `data_dir` feeds the file-backed `snippets` category.
pub fn build_payload(
    db: &Db,
    ss: &dyn SecretStore,
    data_dir: &Path,
    mode: &ExportMode,
) -> AppResult<Value> {
    build_payload_inner(db, ss, data_dir, mode, false)
}

/// Build the same logical remote snapshot used by push, but keep every secret
/// opaque. `ss` must return the encrypted-at-rest blob rather than plaintext.
/// The result never leaves the process; metadata hashes it to notice secret
/// changes without loading the master key or publishing a plaintext hash oracle.
pub(crate) fn build_fingerprint_payload(
    db: &Db,
    ss: &dyn SecretStore,
    data_dir: &Path,
    prefs: SyncPrefs,
) -> AppResult<Value> {
    build_payload_inner(db, ss, data_dir, &ExportMode::RemotePush(prefs), true)
}

fn build_payload_inner(
    db: &Db,
    ss: &dyn SecretStore,
    data_dir: &Path,
    mode: &ExportMode,
    fingerprint: bool,
) -> AppResult<Value> {
    let prefs = match mode {
        ExportMode::RemotePush(p) => Some(p),
        ExportMode::LocalBackup => None,
    };
    let on = |pick: fn(&SyncPrefs) -> bool| prefs.is_none_or(pick);

    let mut out = serde_json::Map::new();
    out.insert("version".into(), json!(1));
    if !fingerprint {
        out.insert("exported_at".into(), json!(chrono::Utc::now().to_rfc3339()));
    }

    // profiles / forwards / serial_profiles — always present, filtered to the
    // selected groups on push. The forwards/serial per-category opt-out toggles
    // were removed: "sync everything" is now expressed as "select all groups".
    let mut profiles = profile::list(db)?;
    retain_by_groups(&mut profiles, prefs, |p| p.group_id.as_deref());
    out.insert("profiles".into(), to_val(profiles)?);

    // credentials + groups are the referential closure of the always-exported
    // profiles/forwards/serial (profile→credential_id, *→group_id). Gating them
    // behind their own toggle would leave dangling refs on the other device, so
    // both always ride along. Secret upload stays gated per-credential by
    // save_to_remote — orthogonal to (and unaffected by) the removed toggle.
    let mut credentials = credential::list(db)?;
    for c in &mut credentials {
        if prefs.is_none() || c.save_to_remote {
            c.secret = ss.get(&cred_secret_key(&c.id))?;
        }
    }
    out.insert("credentials".into(), to_val(credentials)?);
    let mut forwards = forward::list(db)?;
    retain_by_groups(&mut forwards, prefs, |f| f.group_id.as_deref());
    out.insert("forwards".into(), to_val(forwards)?);
    out.insert("groups".into(), to_val(group::list(db)?)?);
    let mut serials = serial_profile::list(db)?;
    retain_by_groups(&mut serials, prefs, |s| s.group_id.as_deref());
    out.insert("serial_profiles".into(), to_val(serials)?);
    let mut telnets = telnet_profile::list(db)?;
    retain_by_groups(&mut telnets, prefs, |t| t.group_id.as_deref());
    for telnet in &mut telnets {
        if fingerprint {
            if telnet.save_script_to_remote {
                let snapshot = crate::db::telnet_profile::snapshot(db, &telnet.id)?;
                telnet.login_script = match snapshot.login_script.version {
                    Some(version) => ss
                        .get(&telnet_login_script_key(&telnet.id, &version))?
                        .unwrap_or_default(),
                    // Legacy plaintext is consumed by startup migration. Do not
                    // hash it here: a public digest of a low-entropy script would
                    // be an offline guessing oracle.
                    None => String::new(),
                };
            }
        } else if prefs.is_some() && !telnet.save_script_to_remote {
            telnet_profiles::reconcile_legacy_plaintext(db, ss, &telnet.id)?;
            telnet.login_script.clear();
        } else {
            telnet_profiles::hydrate(db, ss, telnet)?;
        }
    }
    out.insert("telnet_profiles".into(), to_val(telnets)?);
    if on(|p| p.skills) {
        out.insert("skills".into(), to_val(crate::ai::skills::list_user(db)?)?);
    }
    if on(|p| p.highlights) {
        out.insert("highlights".into(), to_val(highlight::list(db)?)?);
    }
    if on(|p| p.snippets) {
        out.insert("snippets".into(), to_val(snippet::load(data_dir)?)?);
    }
    if on(|p| p.ai_redact) {
        out.insert("ai_redact_rules".into(), to_val(ai_redact_rule::list(db)?)?);
    }
    if on(|p| p.command_block_redact) {
        out.insert(
            "command_block_redaction".into(),
            to_val(command_block_redaction(db)?)?,
        );
    }
    if on(|p| p.ai_blacklist) {
        out.insert(
            "ai_command_blacklist".into(),
            to_val(ai_command_blacklist::list(db)?)?,
        );
    }
    // "AI 配置" — one toggle for the whole AI section: system prompt, active provider,
    // and each provider's model/endpoint AND api_key, all-or-nothing. The key rides in the
    // payload as plaintext, then the whole payload is encrypted with the sync
    // password before upload, so the remote never sees it in clear.
    if on(|p| p.ai) {
        out.insert(
            "ai".into(),
            crate::ai::commands::export_ai_settings(db, ss, true)?,
        );
    }

    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{CredentialType, Profile};
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// In-process SecretStore for tests. No keychain, no DB table.
    #[derive(Default)]
    struct MemStore {
        inner: Mutex<HashMap<String, String>>,
        unavailable: Option<String>,
    }
    impl SecretStore for MemStore {
        fn get(&self, key: &str) -> AppResult<Option<String>> {
            if self.unavailable.as_deref() == Some(key) {
                return Err(AppError::Lock);
            }
            Ok(self.inner.lock().unwrap().get(key).cloned())
        }
        fn set(&self, key: &str, value: &str) -> AppResult<()> {
            if self.unavailable.as_deref() == Some(key) {
                return Err(AppError::Lock);
            }
            self.inner
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
            Ok(())
        }
        fn delete(&self, key: &str) -> AppResult<()> {
            self.inner.lock().unwrap().remove(key);
            Ok(())
        }
        fn backend_name(&self) -> &'static str {
            "mem"
        }
    }

    fn fixture() -> (Db, MemStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_in_memory().unwrap();
        (db, MemStore::default(), dir)
    }

    fn cred(id: &str, name: &str, secret: Option<&str>) -> Credential {
        Credential {
            id: id.into(),
            name: name.into(),
            username: "u".into(),
            credential_type: CredentialType::Password,
            secret: secret.map(String::from),
            save_to_remote: true,
        }
    }

    fn prof(id: &str, name: &str, cred_id: &str) -> Profile {
        Profile {
            id: id.into(),
            name: name.into(),
            host: "h.example".into(),
            port: 22,
            credential_id: cred_id.into(),
            route: crate::models::SshRoute::Direct {},
            init_command: None,
            group_id: None,
            terminal_encoding: Default::default(),
            algorithms: Default::default(),
        }
    }

    fn serial(id: &str, name: &str) -> SerialProfile {
        SerialProfile {
            id: id.into(),
            name: name.into(),
            port: "/dev/ttyUSB0".into(),
            baud_rate: 115200,
            data_bits: 8,
            parity: "none".into(),
            stop_bits: 1,
            flow_control: "none".into(),
            xany: false,
            input_newline: "cr".into(),
            output_newline: "raw".into(),
            local_echo: false,
            backspace: "del".into(),
            slow_send: false,
            input_mode: "normal".into(),
            output_mode: "text".into(),
            login_script: String::new(),
            group_id: None,
        }
    }

    fn payload(v: Value) -> Value {
        v
    }

    #[test]
    fn group_waves_import_defaults_and_boolean_exports() {
        let (db, ss, dir) = fixture();
        let legacy = json!({
            "id": "legacy", "name": "Legacy", "color": "#FF0000", "sort_order": 0
        });
        let enabled = json!({
            "id": "enabled", "name": "Enabled", "color": "#00FF00", "sort_order": 1,
            "terminal_waves_enabled": true
        });
        let disabled = json!({
            "id": "disabled", "name": "Disabled", "color": "#0000FF", "sort_order": 2,
            "terminal_waves_enabled": false
        });
        merge_import(
            &db,
            &ss,
            dir.path(),
            &json!({
                "groups": [legacy.clone(), enabled.clone(), disabled.clone()]
            }),
        )
        .unwrap();
        let mut expected_legacy = legacy;
        expected_legacy["terminal_waves_enabled"] = json!(false);
        let expected = json!([expected_legacy, enabled, disabled]);

        for mode in [
            ExportMode::LocalBackup,
            ExportMode::RemotePush(read_sync_prefs(&db).unwrap()),
        ] {
            let exported = build_payload(&db, &ss, dir.path(), &mode).unwrap();
            assert_eq!(exported["groups"], expected);
            let (restored, restored_ss, restored_dir) = fixture();
            merge_import(&restored, &restored_ss, restored_dir.path(), &exported).unwrap();
            assert_eq!(
                serde_json::to_value(group::list(&restored).unwrap()).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn merge_keeps_local_only_rows() {
        let (db, ss, dir) = fixture();
        // local-only credential + profile
        credential::insert(&db, &cred("local", "Local", Some("p"))).unwrap();
        profile::insert(&db, &prof("plocal", "PLocal", "local")).unwrap();

        // payload brings a different credential/profile
        let data = payload(json!({
            "version": 1,
            "credentials": [serde_json::to_value(cred("remote", "Remote", Some("q"))).unwrap()],
            "profiles": [serde_json::to_value(prof("premote", "PRemote", "remote")).unwrap()],
        }));
        merge_import(&db, &ss, dir.path(), &data).unwrap();

        let creds = credential::list(&db).unwrap();
        assert!(creds.iter().any(|c| c.id == "local"), "local survives");
        assert!(creds.iter().any(|c| c.id == "remote"), "remote added");
        let profs = profile::list(&db).unwrap();
        assert_eq!(profs.len(), 2);
    }

    #[test]
    fn merge_defaults_null_profile_algorithms() {
        let (db, ss, dir) = fixture();
        let data = payload(json!({
            "version": 1,
            "profiles": [{
                "id": "p1",
                "name": "P1",
                "host": "h.example",
                "port": 22,
                "credential_id": "c1",
                "bastion_profile_id": null,
                "init_command": null,
                "group_id": null,
                "algorithms": null
            }]
        }));

        merge_import(&db, &ss, dir.path(), &data).unwrap();

        let got = profile::get(&db, "p1").unwrap();
        assert_eq!(got.algorithms, crate::models::SshAlgorithms::default());
    }

    #[test]
    fn profile_terminal_encoding_imports_legacy_and_roundtrips_sync() {
        let (db, ss, dir) = fixture();
        let mut legacy = serde_json::to_value(prof("legacy", "Legacy", "c1")).unwrap();
        legacy.as_object_mut().unwrap().remove("terminal_encoding");
        let mut gbk = serde_json::to_value(prof("gbk", "GBK", "c1")).unwrap();
        gbk["terminal_encoding"] = json!("gbk");
        let data = payload(json!({ "version": 1, "profiles": [legacy, gbk] }));
        merge_import(&db, &ss, dir.path(), &data).unwrap();

        for mode in [
            ExportMode::LocalBackup,
            ExportMode::RemotePush(read_sync_prefs(&db).unwrap()),
        ] {
            let exported = build_payload(&db, &ss, dir.path(), &mode).unwrap();
            let profiles = exported["profiles"].as_array().unwrap();
            assert_eq!(
                profiles.iter().find(|p| p["id"] == "legacy").unwrap()["terminal_encoding"],
                "utf-8"
            );
            assert_eq!(
                profiles.iter().find(|p| p["id"] == "gbk").unwrap()["terminal_encoding"],
                "gbk"
            );
            let (restored, restored_ss, restored_dir) = fixture();
            merge_import(&restored, &restored_ss, restored_dir.path(), &exported).unwrap();
            assert_eq!(
                serde_json::to_value(profile::list(&restored).unwrap()).unwrap(),
                exported["profiles"]
            );
        }
    }

    #[test]
    fn route_sync_reads_legacy_profiles_and_exports_only_route() {
        let (db, ss, dir) = fixture();
        let import = |p: &Value| merge_import(&db, &ss, dir.path(), &json!({ "profiles": [p] }));
        let mut p =
            json!({"id":"p", "name":"P", "host":"h.example", "port":22, "credential_id":"c"});
        let mut legacy = p.clone();
        let route =
            || serde_json::to_value(profile::get(&db, "p").unwrap()).unwrap()["route"].clone();
        import(&legacy).unwrap();
        assert_eq!(route(), json!({"kind":"direct"}));
        legacy["bastion_profile_id"] = json!("jump");
        import(&legacy).unwrap();
        assert_eq!(route(), json!({"kind":"bastion","profile_id":"jump"}));
        legacy["bastion_profile_id"] = Value::Null;
        import(&legacy).unwrap();
        assert_eq!(route(), json!({"kind":"direct"}));

        let proxy = json!({"kind":"socks5","host":"proxy","port":10808});
        p["route"] = proxy.clone();
        import(&p).unwrap();
        for mut preview in [legacy.clone(), p.clone()] {
            preview["proxy"] = proxy.clone();
            assert!(import(&preview).is_err());
        }
        legacy["name"] = json!("renamed");
        import(&legacy).unwrap();
        for mode in [
            ExportMode::LocalBackup,
            ExportMode::RemotePush(read_sync_prefs(&db).unwrap()),
        ] {
            let output = build_payload(&db, &ss, dir.path(), &mode).unwrap();
            let row = &output["profiles"][0];
            assert_eq!(row["name"], "renamed");
            assert_eq!(row["route"], proxy);
            assert!(row.get("proxy").is_none() && row.get("bastion_profile_id").is_none());
        }
        legacy["route"] = json!({"kind":"direct"});
        assert!(import(&legacy).is_err());
        for invalid in [
            Value::Null,
            json!({"kind":"bogus"}),
            json!({"kind":"direct","profile_id":"jump"}),
            json!({"kind":"http","host":"proxy","port":8080,"unknown":true}),
            json!({"kind":"bastion","profile_id":"jump","host":"proxy"}),
        ] {
            p["route"] = invalid;
            assert!(import(&p).is_err());
        }
        assert!(import(&json!([
            "p",
            "P",
            "h.example",
            22,
            "c",
            null,
            proxy,
            null,
            "utf-8",
            null,
            {}
        ]))
        .is_err());
        assert_eq!(route(), proxy);
        p["route"] = json!({"kind":"direct"});
        import(&p).unwrap();
        assert_eq!(route(), p["route"]);
    }

    #[test]
    fn export_includes_profile_algorithms() {
        let (db, ss, dir) = fixture();
        let mut p = prof("p1", "P1", "c1");
        p.algorithms.kex.push("diffie-hellman-group1-sha1".into());
        profile::insert(&db, &p).unwrap();

        let out = build_payload(&db, &ss, dir.path(), &ExportMode::LocalBackup).unwrap();
        let algorithms = &out["profiles"][0]["algorithms"];
        assert!(algorithms.is_object());
        assert!(algorithms["kex"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "diffie-hellman-group1-sha1"));
    }

    #[test]
    fn merge_overwrites_same_id() {
        let (db, ss, dir) = fixture();
        credential::insert(&db, &cred("c1", "Old", Some("old"))).unwrap();

        let data = payload(json!({
            "version": 1,
            "credentials": [serde_json::to_value(cred("c1", "New", Some("new"))).unwrap()],
        }));
        merge_import(&db, &ss, dir.path(), &data).unwrap();

        let creds = credential::list(&db).unwrap();
        let c1 = creds.iter().find(|c| c.id == "c1").unwrap();
        assert_eq!(c1.name, "New", "same id overwritten");
        assert_eq!(
            ss.get(&cred_secret_key("c1")).unwrap().as_deref(),
            Some("new"),
            "secret overwritten"
        );
    }

    #[test]
    fn merge_does_not_propagate_delete() {
        // device A has p1+p2; remote (device B) deleted p2 → payload only has p1.
        // After merge, p2 must STILL exist locally (additive, no delete).
        let (db, ss, dir) = fixture();
        credential::insert(&db, &cred("c1", "C1", Some("s"))).unwrap();
        profile::insert(&db, &prof("p1", "P1", "c1")).unwrap();
        profile::insert(&db, &prof("p2", "P2", "c1")).unwrap();

        let data = payload(json!({
            "version": 1,
            "profiles": [serde_json::to_value(prof("p1", "P1", "c1")).unwrap()],
        }));
        merge_import(&db, &ss, dir.path(), &data).unwrap();

        let profs = profile::list(&db).unwrap();
        assert!(profs.iter().any(|p| p.id == "p2"), "delete not propagated");
    }

    #[test]
    fn merge_empty_secret_keeps_local() {
        // push scrubbed the secret to None; pulling back must keep local secret.
        let (db, ss, dir) = fixture();
        credential::insert(&db, &cred("c1", "C1", Some("local-secret"))).unwrap();
        ss.set(&cred_secret_key("c1"), "local-secret").unwrap();

        let data = payload(json!({
            "version": 1,
            "credentials": [serde_json::to_value(cred("c1", "C1", None)).unwrap()],
        }));
        merge_import(&db, &ss, dir.path(), &data).unwrap();

        assert_eq!(
            ss.get(&cred_secret_key("c1")).unwrap().as_deref(),
            Some("local-secret"),
            "scrubbed secret did not overwrite local"
        );
    }

    #[test]
    fn remote_snapshots_skip_unreadable_local_only_secrets() {
        let (db, mut ss, dir) = fixture();
        let mut local = cred("local", "Local", None);
        local.save_to_remote = false;
        credential::insert(&db, &local).unwrap();
        ss.unavailable = Some(cred_secret_key("local"));
        let mode = ExportMode::RemotePush(read_sync_prefs(&db).unwrap());
        let remote = build_payload(&db, &ss, dir.path(), &mode).unwrap();
        assert_eq!(remote["credentials"][0]["id"], "local");
        assert!(remote["credentials"][0]["secret"].is_null());
        build_fingerprint_payload(&db, &ss, dir.path(), read_sync_prefs(&db).unwrap()).unwrap();
        assert!(build_payload(&db, &ss, dir.path(), &ExportMode::LocalBackup).is_err());
        local.save_to_remote = true;
        credential::insert(&db, &local).unwrap();
        assert!(build_payload(&db, &ss, dir.path(), &mode).is_err());
    }

    #[test]
    fn merge_scrubbed_type_change_preserves_local_key_and_reports_conflict() {
        let (db, ss, dir) = fixture();
        let mut local = cred("c", "Local", None);
        local.credential_type = CredentialType::Key;
        credential::insert(&db, &local).unwrap();
        ss.set(&cred_secret_key("c"), "private key").unwrap();
        let data =
            payload(json!({"credentials": [cred("c", "Remote", None), cred("other", "OK", None)]}));
        let err = merge_import(&db, &ss, dir.path(), &data).unwrap_err();
        assert_eq!(err.code(), "import_partial_failed");
        assert!(err.to_string().contains("credential_type_changed"));
        assert_eq!(
            credential::get(&db, "c").unwrap().credential_type,
            CredentialType::Key
        );
        assert_eq!(
            ss.get(&cred_secret_key("c")).unwrap().as_deref(),
            Some("private key")
        );
        assert!(credential::get(&db, "other").is_ok());
    }

    #[test]
    fn explicit_type_change_clears_a_key_and_does_not_restore_it() {
        let (db, ss, _) = fixture();
        let mut c = cred("c", "Local", Some("private key"));
        c.credential_type = CredentialType::Key;
        credential::write_with_secret(&db, &ss, &c, credential::Write::Upsert).unwrap();
        c.secret = None;
        for kind in [CredentialType::Agent, CredentialType::Password] {
            c.credential_type = kind;
            credential::write_with_secret(&db, &ss, &c, credential::Write::Update).unwrap();
            assert_eq!(credential::get(&db, "c").unwrap().credential_type, kind);
            assert!(ss.get(&cred_secret_key("c")).unwrap().is_none());
        }
    }

    #[test]
    fn failed_replacement_cannot_turn_a_key_into_a_password() {
        let (db, mut ss, dir) = fixture();
        let mut local = cred("c", "Local", None);
        local.credential_type = CredentialType::Key;
        credential::insert(&db, &local).unwrap();
        ss.set(&cred_secret_key("c"), "private key").unwrap();
        ss.unavailable = Some(cred_secret_key("c"));
        let data = payload(json!({"credentials": [cred("c", "Remote", Some("new password"))]}));
        assert!(merge_import(&db, &ss, dir.path(), &data).is_err());
        ss.unavailable = None;
        assert_eq!(
            credential::get(&db, "c").unwrap().credential_type,
            CredentialType::Key
        );
        assert_eq!(
            ss.get(&cred_secret_key("c")).unwrap().as_deref(),
            Some("private key")
        );
        db.with_transaction(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER refuse BEFORE UPDATE ON credentials BEGIN SELECT RAISE(ABORT, 'refused'); END;"
            )?;
            Ok(())
        }).unwrap();
        assert!(merge_import(&db, &ss, dir.path(), &data).is_err());
        assert_eq!(
            ss.get(&cred_secret_key("c")).unwrap().as_deref(),
            Some("private key")
        );
        db.with_transaction(|tx| {
            tx.execute_batch("DROP TRIGGER refuse")?;
            Ok(())
        })
        .unwrap();
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        assert_eq!(
            credential::get(&db, "c").unwrap().credential_type,
            CredentialType::Password
        );
        assert_eq!(
            ss.get(&cred_secret_key("c")).unwrap().as_deref(),
            Some("new password")
        );
    }

    #[test]
    fn merge_missing_serial_key_keeps_local() {
        // payload without a serial_profiles key must not touch local serial rows.
        let (db, ss, dir) = fixture();
        serial_profile::insert(&db, &serial("s1", "Board")).unwrap();

        let data = payload(json!({ "version": 1, "profiles": [] }));
        merge_import(&db, &ss, dir.path(), &data).unwrap();

        let serials = serial_profile::list(&db).unwrap();
        assert!(serials.iter().any(|s| s.id == "s1"), "local serial kept");
    }

    fn telnet(id: &str, name: &str) -> TelnetProfile {
        TelnetProfile {
            id: id.into(),
            name: name.into(),
            host: "10.0.0.1".into(),
            port: 23,
            input_newline: "crlf".into(),
            output_newline: "raw".into(),
            local_echo: false,
            echo_mode: Some(crate::models::TelnetEchoMode::Auto),
            backspace: "del".into(),
            login_script: String::new(),
            save_script_to_remote: false,
            group_id: None,
        }
    }

    fn insert_telnet_with_script(
        db: &Db,
        ss: &dyn SecretStore,
        mut profile: TelnetProfile,
        script: &str,
    ) {
        profile.login_script = script.into();
        telnet_profiles::upsert(db, ss, &profile, LoginScriptIntent::Set(script.into())).unwrap();
    }

    fn stored_telnet_script(db: &Db, ss: &dyn SecretStore, id: &str) -> String {
        let mut profile = telnet_profile::get(db, id).unwrap();
        telnet_profiles::hydrate(db, ss, &mut profile).unwrap();
        profile.login_script
    }

    #[test]
    fn merge_missing_telnet_key_keeps_local() {
        // payload without a telnet_profiles key must not touch local telnet rows.
        let (db, ss, dir) = fixture();
        telnet_profile::insert(&db, &telnet("t1", "Switch")).unwrap();

        let data = payload(json!({ "version": 1, "profiles": [] }));
        merge_import(&db, &ss, dir.path(), &data).unwrap();

        let telnets = telnet_profile::list(&db).unwrap();
        assert!(telnets.iter().any(|t| t.id == "t1"), "local telnet kept");
    }

    #[test]
    fn merge_imports_telnet_profiles() {
        let (db, ss, dir) = fixture();
        let data = payload(json!({
            "version": 1,
            "telnet_profiles": [serde_json::to_value(telnet("t1", "Switch")).unwrap()],
        }));
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        assert_eq!(telnet_profile::get(&db, "t1").unwrap().name, "Switch");
    }

    #[test]
    fn export_includes_telnet_profiles() {
        let (db, ss, dir) = fixture();
        telnet_profile::insert(&db, &telnet("t1", "Switch")).unwrap();
        let out = build_payload(&db, &ss, dir.path(), &ExportMode::LocalBackup).unwrap();
        let arr = out["telnet_profiles"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["name"], "Switch");
    }

    #[test]
    fn telnet_login_script_uses_secret_store_across_import_and_export() {
        let (db, ss, dir) = fixture();
        let mut remote = telnet("t1", "Switch");
        remote.login_script = "expect Password:\nsend hunter2".into();
        let data = json!({
            "version": 1,
            "telnet_profiles": [serde_json::to_value(remote).unwrap()],
        });

        merge_import(&db, &ss, dir.path(), &data).unwrap();

        assert!(telnet_profile::get(&db, "t1")
            .unwrap()
            .login_script
            .is_empty());
        assert_eq!(
            stored_telnet_script(&db, &ss, "t1"),
            "expect Password:\nsend hunter2"
        );
        let out = build_payload(&db, &ss, dir.path(), &ExportMode::LocalBackup).unwrap();
        assert_eq!(
            out["telnet_profiles"][0]["login_script"],
            "expect Password:\nsend hunter2"
        );
    }

    #[test]
    fn scrubbed_telnet_script_does_not_erase_local_secret() {
        let (db, ss, dir) = fixture();
        insert_telnet_with_script(&db, &ss, telnet("t1", "Local"), "local script");
        let data = json!({
            "version": 1,
            "telnet_profiles": [serde_json::to_value(telnet("t1", "Remote")).unwrap()],
        });

        merge_import(&db, &ss, dir.path(), &data).unwrap();

        assert_eq!(stored_telnet_script(&db, &ss, "t1"), "local script");
    }

    #[test]
    fn explicit_remote_telnet_script_clear_deletes_local_secret() {
        let (db, ss, dir) = fixture();
        insert_telnet_with_script(&db, &ss, telnet("t1", "Local"), "local script");
        let mut remote = telnet("t1", "Remote");
        remote.save_script_to_remote = true;
        let data = json!({
            "version": 1,
            "telnet_profiles": [serde_json::to_value(remote).unwrap()],
        });

        merge_import(&db, &ss, dir.path(), &data).unwrap();

        assert!(stored_telnet_script(&db, &ss, "t1").is_empty());
    }

    #[test]
    fn remote_push_scrubs_telnet_script_unless_enabled() {
        let (db, ss, dir) = fixture();
        let mut local_only = telnet("local", "Local only");
        local_only.save_script_to_remote = false;
        insert_telnet_with_script(&db, &ss, local_only, "local secret");
        let mut shared = telnet("shared", "Shared");
        shared.save_script_to_remote = true;
        insert_telnet_with_script(&db, &ss, shared, "shared secret");

        let prefs = read_sync_prefs(&db).unwrap();
        let out = build_payload(&db, &ss, dir.path(), &ExportMode::RemotePush(prefs)).unwrap();
        let rows = out["telnet_profiles"].as_array().unwrap();
        let by_id = |id: &str| rows.iter().find(|row| row["id"] == id).unwrap();

        assert_eq!(by_id("local")["login_script"], "");
        assert_eq!(by_id("shared")["login_script"], "shared secret");
    }

    #[test]
    fn remote_push_reconciles_legacy_plaintext_before_scrubbing_payload() {
        let (db, ss, dir) = fixture();
        db.with_transaction(|tx| {
            tx.execute(
                "INSERT INTO telnet_profiles (id, name, host, login_script) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params!["legacy", "Legacy", "10.0.0.2", "send old-secret"],
            )?;
            Ok(())
        })
        .unwrap();

        let prefs = read_sync_prefs(&db).unwrap();
        let out = build_payload(&db, &ss, dir.path(), &ExportMode::RemotePush(prefs)).unwrap();

        assert_eq!(out["telnet_profiles"][0]["login_script"], "");
        let state = telnet_profile::login_script_state(&db, "legacy").unwrap();
        assert!(state.legacy_script.is_empty());
        let version = state.version.unwrap();
        assert_eq!(
            ss.get(&crate::secret::telnet_login_script_key("legacy", &version))
                .unwrap()
                .as_deref(),
            Some("send old-secret")
        );
        assert_eq!(
            crate::db::settings::get(&db, telnet_profile::PURGED_EPOCH_SETTING).unwrap(),
            crate::db::settings::get(&db, telnet_profile::PURGE_EPOCH_SETTING).unwrap(),
        );
    }

    #[test]
    fn export_keeps_legacy_script_when_secret_migration_has_not_finished() {
        let (db, ss, dir) = fixture();
        db.with_transaction(|tx| {
            tx.execute(
                "INSERT INTO telnet_profiles (id, name, host, login_script) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params!["legacy", "Legacy", "10.0.0.2", "send old-secret"],
            )?;
            Ok(())
        })
        .unwrap();

        let out = build_payload(&db, &ss, dir.path(), &ExportMode::LocalBackup).unwrap();

        assert_eq!(out["telnet_profiles"][0]["login_script"], "send old-secret");
    }

    #[test]
    fn payload_never_contains_dynamic_discovery_sources() {
        // Discovery sources are device-local (docker context, shells...) and are
        // deliberately NOT synced. Old payloads that carry the key are ignored
        // on import — never an error, never a local wipe.
        let (db, ss, dir) = fixture();
        crate::commands::discovery::save_dynamic_discovery_sources_to_db(
            &db,
            vec![crate::models::DynamicDiscoverySource {
                id: "dyn1".into(),
                name: "Docker Dev".into(),
                enabled: true,
                config: crate::models::DynamicDiscoveryConfig::Docker {
                    context: "desktop-linux".into(),
                    shell: "sh".into(),
                },
            }],
            &[],
        )
        .unwrap();

        for mode in [
            ExportMode::LocalBackup,
            ExportMode::RemotePush(read_sync_prefs(&db).unwrap()),
        ] {
            let out = build_payload(&db, &ss, dir.path(), &mode).unwrap();
            assert!(
                out.get("dynamic_discovery_sources").is_none(),
                "discovery sources must not ride any payload"
            );
        }

        // And a legacy payload carrying the key is ignored, not merged.
        let data = json!({
            "version": 1,
            "dynamic_discovery_sources": [
                serde_json::to_value(crate::models::DynamicDiscoverySource {
                    id: "remote".into(),
                    name: "Remote".into(),
                    enabled: true,
                    config: crate::models::DynamicDiscoveryConfig::Docker {
                        context: "remote-context".into(),
                        shell: "sh".into(),
                    },
                }).unwrap(),
            ],
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        let sources =
            crate::commands::discovery::read_dynamic_discovery_sources_from_db(&db).unwrap();
        assert_eq!(sources.len(), 1, "local sources untouched");
        assert_eq!(sources[0].id, "dyn1");
    }

    // ── Phase 2: the five new categories ──────────────────────────────

    #[test]
    fn merge_highlights_replaces_local_set() {
        let (db, ss, dir) = fixture();
        // Use non-default keywords to be independent of any seeded defaults.
        highlight::insert(
            &db,
            &HighlightRule {
                keyword: "MYKEY".into(),
                name: "My Key".into(),
                color: "#000".into(),
                enabled: true,
                is_regex: true,
                is_case_sensitive: false,
            },
        )
        .unwrap();
        let data = json!({
            "version": 1,
            "highlights": [
                {"keyword": "MYKEY", "name": "Renamed", "color": "#f00", "enabled": false, "is_regex": true, "is_case_sensitive": true},
                {"keyword": "OTHER", "color": "#0f0", "enabled": true},
            ],
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        let hs = highlight::list(&db).unwrap();
        // Full replace: the seeded defaults AND the local-only rule are gone;
        // local is exactly the payload's rows.
        assert_eq!(hs.len(), 2, "local set fully replaced");
        let mk = hs.iter().find(|h| h.keyword == "MYKEY").unwrap();
        assert_eq!(mk.color, "#f00", "color overwritten");
        assert_eq!(mk.name, "Renamed", "name overwritten");
        assert!(mk.is_case_sensitive, "is_case_sensitive overwritten");
        assert!(!mk.enabled);
        assert!(hs.iter().any(|h| h.keyword == "OTHER"), "new keyword added");
    }

    #[test]
    fn merge_highlights_empty_array_wipes_local() {
        // Mirror semantics: an explicit empty array is "the other device has
        // none" — local highlights become empty. (Key absent = untouched, a
        // different case covered by merge_old_payload_without_new_keys_is_noop.)
        let (db, ss, dir) = fixture();
        let data = json!({ "version": 1, "highlights": [] });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        assert!(highlight::list(&db).unwrap().is_empty());
    }

    #[test]
    fn merge_highlights_old_3_field_payload() {
        let (db, ss, dir) = fixture();
        // Pre-sync clients only send keyword/color/enabled (no is_regex/name/
        // is_case_sensitive). Missing fields default via #[serde(default)]; then
        // upsert normalizes the legacy plain-text rule to its escaped-regex form,
        // so the "every rule is a regex" invariant holds even across versions.
        // "a.b" proves the escape ran: the dot is neutralized to a literal.
        let data = json!({
            "version": 1,
            "highlights": [
                {"keyword": "a.b", "color": "#00f", "enabled": true},
            ],
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        let hs = highlight::list(&db).unwrap();
        assert_eq!(hs.len(), 1, "replace leaves only the payload row");
        let h = hs.iter().find(|h| h.color == "#00f").unwrap();
        assert_eq!(
            h.keyword, r"a\.b",
            "legacy plain text escaped to an equivalent regex"
        );
        assert_eq!(h.name, "a.b", "empty name seeded from the original keyword");
        assert!(h.is_regex, "legacy text rule normalized to regex on import");
        assert!(
            !h.is_case_sensitive,
            "missing is_case_sensitive defaults to false"
        );
        assert!(h.enabled);
    }

    #[test]
    fn merge_ai_redact_rules_by_id() {
        let (db, ss, dir) = fixture();
        let data = json!({
            "version": 1,
            "ai_redact_rules": [{"id": "u1", "pattern": "secret", "replacement": "<X>"}],
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        let rules = crate::db::ai_redact_rule::list(&db).unwrap();
        // Full replace: the 8 seeded defaults are gone, only the payload row is.
        assert_eq!(rules.len(), 1, "local set fully replaced");
        assert!(rules.iter().any(|r| r.id == "u1" && r.replacement == "<X>"));
    }

    #[test]
    fn merge_redact_rule_rejects_invalid_regex() {
        let (db, ss, dir) = fixture();
        // A bad regex must NOT reach the DB — compiled() is fail-closed, so a
        // synced invalid rule would otherwise brick AI sessions on this device.
        let data = json!({
            "version": 1,
            "ai_redact_rules": [{"id": "bad", "pattern": "(", "replacement": "<X>"}],
        });
        // Surfaced as an aggregate import failure (not silently swallowed)…
        merge_import(&db, &ss, dir.path(), &data).unwrap_err();
        // …and the bad rule never reached the DB.
        let rules = crate::db::ai_redact_rule::list(&db).unwrap();
        assert!(
            !rules.iter().any(|r| r.id == "bad"),
            "invalid regex not persisted"
        );
    }

    #[test]
    fn local_export_includes_command_block_redaction() {
        let (db, ss, dir) = fixture();
        crate::db::settings::set(&db, "command_block_prompt_redact_enabled", "false").unwrap();
        crate::db::settings::set(&db, "command_block_prompt_replacement", "masked-prompt").unwrap();

        let out = build_payload(&db, &ss, dir.path(), &ExportMode::LocalBackup).unwrap();
        let category = &out["command_block_redaction"];
        assert_eq!(category["prompt_enabled"], false);
        assert_eq!(category["prompt_replacement"], "masked-prompt");
        assert_eq!(category["rules"].as_array().unwrap().len(), 8);
        assert!(out.get("command_block_image_redaction").is_none());
    }

    #[test]
    fn command_block_redaction_import_replaces() {
        let (db, ss, dir) = fixture();
        let data = json!({
            "version": 1,
            "command_block_redaction": {
                "prompt_enabled": false,
                "prompt_replacement": "remote-prompt",
                "rules": [{"id": "remote", "pattern": "secret", "replacement": "<X>"}]
            }
        });

        merge_import(&db, &ss, dir.path(), &data).unwrap();

        assert_eq!(
            crate::db::settings::get(&db, "command_block_prompt_redact_enabled")
                .unwrap()
                .as_deref(),
            Some("false")
        );
        assert_eq!(
            crate::db::settings::get(&db, "command_block_prompt_replacement")
                .unwrap()
                .as_deref(),
            Some("remote-prompt")
        );
        let rules = command_block_redact_rule::list(&db).unwrap();
        // Full replace: seeded defaults do not survive a carried category.
        assert_eq!(rules.len(), 1, "rules mirror the payload exactly");
        assert_eq!(rules[0].id, "remote");
    }

    #[test]
    fn legacy_command_block_image_redaction_import_is_supported() {
        let (db, ss, dir) = fixture();
        let data = json!({
            "version": 1,
            "command_block_image_redaction": {
                "prompt_enabled": false,
                "prompt_replacement": "legacy-prompt",
                "rules": []
            }
        });

        merge_import(&db, &ss, dir.path(), &data).unwrap();

        assert_eq!(
            crate::db::settings::get(&db, "command_block_prompt_replacement")
                .unwrap()
                .as_deref(),
            Some("legacy-prompt")
        );
        // Empty rules array is a full replace: the seeded defaults drop too.
        assert!(command_block_redact_rule::list(&db).unwrap().is_empty());
    }

    #[test]
    fn old_payload_keeps_local_command_block_redaction() {
        let (db, ss, dir) = fixture();
        crate::db::settings::set(&db, "command_block_prompt_replacement", "local-prompt").unwrap();
        command_block_redact_rule::delete(&db, "ip-10").unwrap();

        merge_import(&db, &ss, dir.path(), &json!({"version": 1})).unwrap();

        assert_eq!(
            crate::db::settings::get(&db, "command_block_prompt_replacement")
                .unwrap()
                .as_deref(),
            Some("local-prompt")
        );
        assert!(!command_block_redact_rule::list(&db)
            .unwrap()
            .iter()
            .any(|rule| rule.id == "ip-10"));
    }

    #[test]
    fn null_command_block_redaction_key_keeps_local() {
        // The contract: a null category is "not synced" — never a parse error
        // (which would fail the whole import report), never a wipe. Both the
        // current and the legacy key behave alike.
        let (db, ss, dir) = fixture();
        crate::db::settings::set(&db, "command_block_prompt_replacement", "local-prompt").unwrap();

        merge_import(
            &db,
            &ss,
            dir.path(),
            &json!({ "version": 1, "command_block_redaction": null }),
        )
        .unwrap();
        merge_import(
            &db,
            &ss,
            dir.path(),
            &json!({ "version": 1, "command_block_image_redaction": null }),
        )
        .unwrap();

        assert_eq!(
            crate::db::settings::get(&db, "command_block_prompt_replacement")
                .unwrap()
                .as_deref(),
            Some("local-prompt")
        );
        assert!(
            !command_block_redact_rule::list(&db).unwrap().is_empty(),
            "seeded rules untouched"
        );
    }

    #[test]
    fn command_block_redaction_import_rejects_invalid_rule() {
        let (db, ss, dir) = fixture();
        let data = json!({
            "version": 1,
            "command_block_redaction": {
                "prompt_enabled": true,
                "prompt_replacement": "anonymous@rssh",
                "rules": [{"id": "bad", "pattern": "(", "replacement": "<X>"}]
            }
        });

        merge_import(&db, &ss, dir.path(), &data).unwrap_err();
        // Replace cleared the local set; the invalid row never made it in.
        assert!(command_block_redact_rule::list(&db)
            .unwrap()
            .iter()
            .all(|rule| rule.id != "bad"));
    }

    #[test]
    fn remote_push_can_omit_command_block_redaction() {
        let (db, ss, dir) = fixture();
        crate::db::settings::set(&db, "sync_include_command_block_redact", "0").unwrap();
        let prefs = read_sync_prefs(&db).unwrap();

        let out = build_payload(&db, &ss, dir.path(), &ExportMode::RemotePush(prefs)).unwrap();
        assert!(out.get("command_block_redaction").is_none());
    }

    #[test]
    fn merge_ai_blacklist_replaces() {
        let (db, ss, dir) = fixture();
        let data = json!({
            "version": 1,
            "ai_command_blacklist": [
                {"name": "frobnicate", "category": "destructive"},
                {"name": "rm", "category": "destructive"},
            ],
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        let rows = ai_command_blacklist::list(&db).unwrap();
        // Full replace: the ~48 seeded defaults drop, the payload set remains.
        assert_eq!(rows.len(), 2, "blacklist mirrors the payload exactly");
        assert!(rows
            .iter()
            .any(|r| r.name == "frobnicate" && r.category == "destructive"));
    }

    #[test]
    fn merge_snippets_replaces() {
        let (db, ss, dir) = fixture();
        snippet::save(
            dir.path(),
            &[
                Snippet {
                    name: "a".into(),
                    command: "old".into(),
                    parameters: vec![],
                },
                Snippet {
                    name: "local-only".into(),
                    command: "gone".into(),
                    parameters: vec![],
                },
            ],
        )
        .unwrap();
        let data = json!({
            "version": 1,
            "snippets": [
                {"name": "a", "command": "new"},
                {"name": "test", "command": "echo yyy xxx zzz xxx",
                 "parameters": [{"name": "xxx", "defaultValue": null}]},
            ],
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        let snips = snippet::load(dir.path()).unwrap();
        // Full replace: the file mirrors the payload, local-only rows drop.
        assert_eq!(snips.len(), 2, "snippets mirror the payload exactly");
        assert_eq!(
            snips.iter().find(|s| s.name == "a").unwrap().command,
            "new",
            "same name overwritten"
        );
        assert!(snips.iter().any(|s| s.name == "test"), "new name added");
        for mode in [
            ExportMode::LocalBackup,
            ExportMode::RemotePush(read_sync_prefs(&db).unwrap()),
        ] {
            let payload = build_payload(&db, &ss, dir.path(), &mode).unwrap();
            assert_eq!(payload["snippets"], data["snippets"]);
        }
    }

    #[test]
    fn system_prompt_round_trips_and_legacy_payload_preserves_local_edits() {
        let (db, ss, dir) = fixture();
        let content = "  自定义系统提示词\nStart with the observed failure.  \n\n";
        crate::db::settings::set(&db, crate::ai::prompts::SYSTEM_PROMPT_KEY, content).unwrap();

        for data in [
            json!({ "version": 1 }),
            json!({ "version": 1, "skills": null }),
            json!({ "version": 1, "skills": [] }),
            json!({ "version": 1, "ai": null }),
            json!({ "version": 1, "ai": { "providers": [] } }),
        ] {
            merge_import(&db, &ss, dir.path(), &data).unwrap();
            assert_eq!(crate::ai::prompts::get(&db).unwrap(), content);
        }

        for mode in [
            ExportMode::LocalBackup,
            ExportMode::RemotePush(read_sync_prefs(&db).unwrap()),
        ] {
            let payload = build_payload(&db, &ss, dir.path(), &mode).unwrap();
            assert_eq!(payload["ai"]["system_prompt"], content);
            assert!(payload["skills"].as_array().unwrap().is_empty());

            let (restored, restored_ss, restored_dir) = fixture();
            merge_import(&restored, &restored_ss, restored_dir.path(), &payload).unwrap();
            assert_eq!(crate::ai::prompts::get(&restored).unwrap(), content);
            assert!(crate::db::ai_skill::list(&restored).unwrap().is_empty());
        }

        merge_import(
            &db,
            &ss,
            dir.path(),
            &json!({ "version": 1, "ai": { "providers": [], "system_prompt": "" } }),
        )
        .unwrap();
        assert_eq!(crate::ai::prompts::get(&db).unwrap(), "");
    }

    #[test]
    fn system_prompt_sync_follows_ai_category_not_skills() {
        let (db, ss, dir) = fixture();
        crate::db::settings::set(&db, crate::ai::prompts::SYSTEM_PROMPT_KEY, "custom system")
            .unwrap();
        let mut prefs = read_sync_prefs(&db).unwrap();
        prefs.skills = false;
        prefs.ai = true;
        let payload = build_payload(&db, &ss, dir.path(), &ExportMode::RemotePush(prefs)).unwrap();
        assert!(payload.get("skills").is_none());
        assert_eq!(payload["ai"]["system_prompt"], "custom system");

        let mut prefs = read_sync_prefs(&db).unwrap();
        prefs.skills = true;
        prefs.ai = false;
        let payload = build_payload(&db, &ss, dir.path(), &ExportMode::RemotePush(prefs)).unwrap();
        assert!(payload.get("ai").is_none());
        assert!(payload["skills"].as_array().unwrap().is_empty());
    }

    #[test]
    fn merge_skills_replaces_local_set() {
        let (db, ss, dir) = fixture();
        for id in ["local", "general"] {
            crate::db::ai_skill::upsert(
                &db,
                &crate::db::ai_skill::UserSkill {
                    id: id.into(),
                    name: "Local".into(),
                    description: "d".into(),
                    content: "c".into(),
                },
            )
            .unwrap();
        }
        let data = json!({
            "version": 1,
            "skills": [
                {"id": "s1", "name": "Diagnose", "description": "d", "content": "c", "builtin": false},
                // hand-edited payload claiming a builtin — skipped, never written
                {"id": "b1", "name": "Fake builtin", "description": "d", "content": "c", "builtin": true},
                {"id": "general", "name": "Legacy builtin", "description": "d", "content": "c", "builtin": true},
            ],
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        let skills = crate::ai::skills::list_user(&db).unwrap();
        assert_eq!(skills.len(), 1, "skills mirror the payload exactly");
        assert_eq!(skills[0].id, "s1");
        assert!(crate::ai::skills::get(&db, "general").unwrap().is_none());
    }

    #[test]
    fn merge_skills_null_key_keeps_local() {
        // "skills": null is the scrubbed/absent form — never a wipe.
        let (db, ss, dir) = fixture();
        crate::db::ai_skill::upsert(
            &db,
            &crate::db::ai_skill::UserSkill {
                id: "local".into(),
                name: "Local".into(),
                description: "d".into(),
                content: "c".into(),
            },
        )
        .unwrap();
        let data = json!({ "version": 1, "skills": null });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        assert!(crate::db::ai_skill::list(&db)
            .unwrap()
            .iter()
            .any(|s| s.id == "local"));
    }

    #[test]
    fn merge_ai_providers_and_active() {
        let (db, ss, dir) = fixture();
        // Local row the payload does not carry → wiped (mirror), key removed.
        crate::db::ai_provider::upsert(
            &db,
            &crate::db::ai_provider::ProviderRow {
                id: "provider-local0".into(),
                name: "GLM".into(),
                protocol: "openai-completions".into(),
                model: "glm-old".into(),
                endpoint: "https://local".into(),
            },
        )
        .unwrap();
        ss.set(
            &crate::secret::setting_key("ai_provider-local0_key"),
            "glm-old-key",
        )
        .unwrap();

        let data = json!({
            "version": 1,
            "ai": {
                "active_provider": "provider-newa1",
                "providers": [
                    {"provider": "provider-newa1", "name": "DeepSeek", "protocol": "deepseek-thinking",
                     "model": "deepseek-reasoner", "endpoint": "https://api.deepseek.com/v1",
                     "api_key": "sk-123"},
                ],
            },
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap();

        let rows = crate::db::ai_provider::list(&db).unwrap();
        assert_eq!(rows.len(), 1, "local set fully replaced");
        assert_eq!(rows[0].id, "provider-newa1");
        assert_eq!(rows[0].protocol, "deepseek-thinking");
        assert_eq!(
            ss.get(&crate::secret::setting_key("ai_provider-newa1_key"))
                .unwrap()
                .as_deref(),
            Some("sk-123"),
            "api key written to secret store"
        );
        assert!(
            crate::db::ai_provider::get(&db, "provider-local0")
                .unwrap()
                .is_none(),
            "provider absent from payload is cleared"
        );
        assert!(
            ss.get(&crate::secret::setting_key("ai_provider-local0_key"))
                .unwrap()
                .is_none(),
            "cleared provider's key is removed"
        );
        assert_eq!(
            crate::db::settings::get(&db, "ai_provider")
                .unwrap()
                .as_deref(),
            Some("provider-newa1"),
            "active provider applied"
        );
    }

    #[test]
    fn merge_ai_unsupported_active_provider_clears_selection() {
        let (db, ss, dir) = fixture();
        crate::db::settings::set(&db, "ai_provider", "provider-oldaa").unwrap();
        crate::db::ai_provider::upsert(
            &db,
            &crate::db::ai_provider::ProviderRow {
                id: "provider-oldaa".into(),
                name: "OpenAI".into(),
                protocol: "openai-completions".into(),
                model: "gpt-4o".into(),
                endpoint: "https://api.openai.com/v1".into(),
            },
        )
        .unwrap();
        // Mirror semantics wipes the local table first, so keeping a stale
        // selection would dangle at a deleted row. An active_provider that
        // names no carried row clears the selection.
        let data = json!({
            "version": 1,
            "ai": { "active_provider": "provider-bogus", "providers": [] },
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        assert!(
            crate::db::settings::get(&db, "ai_provider")
                .unwrap()
                .is_none(),
            "unsupported active_provider clears the selection"
        );
    }

    #[test]
    fn merge_ai_legacy_payload_without_name_protocol_fails_and_keeps_local() {
        // A pre-v3 payload (fixed vendor names, no name/protocol) must fail the
        // whole category WITHOUT touching local rows — agreed behavior: error
        // out, no compat mapping, never a half-wiped table.
        let (db, ss, dir) = fixture();
        crate::db::ai_provider::upsert(
            &db,
            &crate::db::ai_provider::ProviderRow {
                id: "provider-keep1".into(),
                name: "DeepSeek".into(),
                protocol: "deepseek-thinking".into(),
                model: "deepseek-chat".into(),
                endpoint: "https://api.deepseek.com/v1".into(),
            },
        )
        .unwrap();
        crate::db::settings::set(&db, crate::ai::prompts::SYSTEM_PROMPT_KEY, "local system")
            .unwrap();
        let data = json!({
            "version": 1,
            "ai": {
                "system_prompt": "replacement must not be applied",
                "providers": [
                    {"provider": "deepseek", "model": "deepseek-chat",
                     "endpoint": "https://api.deepseek.com/v1"},
                ],
            },
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap_err();
        let rows = crate::db::ai_provider::list(&db).unwrap();
        assert_eq!(rows.len(), 1, "local rows untouched by rejected payload");
        assert_eq!(rows[0].id, "provider-keep1");
        assert_eq!(crate::ai::prompts::get(&db).unwrap(), "local system");
    }

    #[test]
    fn merge_ai_invalid_system_prompt_keeps_local_settings_and_providers() {
        let (db, ss, dir) = fixture();
        crate::db::settings::set(&db, crate::ai::prompts::SYSTEM_PROMPT_KEY, "local system")
            .unwrap();
        crate::db::ai_provider::upsert(
            &db,
            &crate::db::ai_provider::ProviderRow {
                id: "provider-keep1".into(),
                name: "DeepSeek".into(),
                protocol: "deepseek-thinking".into(),
                model: "deepseek-chat".into(),
                endpoint: "https://api.deepseek.com/v1".into(),
            },
        )
        .unwrap();
        for invalid in [json!(null), json!(false), json!(42), json!({})] {
            let data = json!({
                "version": 1,
                "ai": { "providers": [], "system_prompt": invalid },
            });
            merge_import(&db, &ss, dir.path(), &data).unwrap_err();
            assert_eq!(crate::ai::prompts::get(&db).unwrap(), "local system");
            let rows = crate::db::ai_provider::list(&db).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].id, "provider-keep1");
        }
    }

    #[test]
    fn merge_ai_row_with_invalid_protocol_fails_and_keeps_local() {
        let (db, ss, dir) = fixture();
        let data = json!({
            "version": 1,
            "ai": {
                "providers": [
                    {"provider": "provider-x0001", "name": "X", "protocol": "grpc",
                     "endpoint": "https://x"},
                ],
            },
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap_err();
        assert!(
            crate::db::ai_provider::list(&db).unwrap().is_empty(),
            "invalid protocol never reaches the table"
        );
    }

    #[test]
    fn merge_ai_malformed_payload_keeps_local() {
        // A non-object `ai` value must never reach the mirror — the mirror's
        // first move is clearing every provider setting, so a scalar/array
        // would silently wipe local AI config while restoring nothing. Wrong
        // shape = "not synced", same as every array category's as_array gate.
        let (db, ss, dir) = fixture();
        crate::db::settings::set(&db, "ai_anthropic_model", "claude-local").unwrap();
        ss.set(&crate::secret::setting_key("ai_anthropic_key"), "sk-local")
            .unwrap();

        for bad in [json!("oops"), json!(5), json!([]), json!(null)] {
            let data = json!({ "version": 1, "ai": bad });
            merge_import(&db, &ss, dir.path(), &data).unwrap();
        }

        assert_eq!(
            crate::db::settings::get(&db, "ai_anthropic_model")
                .unwrap()
                .as_deref(),
            Some("claude-local"),
            "malformed ai payload left local config alone"
        );
        assert_eq!(
            ss.get(&crate::secret::setting_key("ai_anthropic_key"))
                .unwrap()
                .as_deref(),
            Some("sk-local"),
            "api key survived malformed payloads"
        );
    }

    #[test]
    fn openai_protocols_roundtrip_backup_and_sync_without_conversion() {
        let (db, ss, dir) = fixture();
        let expected = json!({
            "system_prompt": "Use approved tools",
            "active_provider": "provider-responses",
            "providers": [
                {
                    "provider": "provider-completions", "name": "Existing OpenAI",
                    "protocol": "openai-completions", "model": "gpt-6.1-sol",
                    "endpoint": "https://api.openai.com/v1", "api_key": "completions-key"
                },
                {
                    "provider": "provider-responses", "name": "OpenAI Responses",
                    "protocol": "openai-responses", "model": "gpt-6.1-sol",
                    "endpoint": "https://api.openai.com/v1", "api_key": "responses-key"
                }
            ]
        });
        merge_import(
            &db,
            &ss,
            dir.path(),
            &json!({ "version": 1, "ai": expected }),
        )
        .unwrap();

        for mode in [
            ExportMode::LocalBackup,
            ExportMode::RemotePush(read_sync_prefs(&db).unwrap()),
        ] {
            let exported = build_payload(&db, &ss, dir.path(), &mode).unwrap();
            assert_eq!(exported["ai"], expected);
            let (restored, restored_ss, restored_dir) = fixture();
            merge_import(&restored, &restored_ss, restored_dir.path(), &exported).unwrap();
            assert_eq!(
                crate::ai::commands::export_ai_settings(&restored, &restored_ss, true).unwrap(),
                expected,
            );
        }
    }

    #[test]
    fn export_ai_settings_omits_local_only_prefs() {
        let (db, ss, _dir) = fixture();
        crate::db::ai_provider::upsert(
            &db,
            &crate::db::ai_provider::ProviderRow {
                id: "provider-exp01".into(),
                name: "OpenAI".into(),
                protocol: "openai-completions".into(),
                model: "gpt-4o".into(),
                endpoint: "https://api.openai.com/v1".into(),
            },
        )
        .unwrap();
        crate::db::settings::set(&db, "ai_danger_mode", "1").unwrap();
        let ai = crate::ai::commands::export_ai_settings(&db, &ss, true).unwrap();
        let s = serde_json::to_string(&ai).unwrap();
        assert!(s.contains("provider-exp01"));
        assert!(!s.contains("danger_mode"), "danger_mode not synced");
        assert!(!s.contains("auto_run"), "auto_run not synced");
    }

    #[test]
    fn export_ai_omits_empty_model_and_keyless_rows() {
        let (db, ss, _dir) = fixture();
        // Rows always carry name/protocol/endpoint (NOT NULL); model is omitted
        // when empty, api_key when absent/blank.
        crate::db::ai_provider::upsert(
            &db,
            &crate::db::ai_provider::ProviderRow {
                id: "provider-exp02".into(),
                name: "GLM".into(),
                protocol: "openai-completions".into(),
                model: "".into(),
                endpoint: "https://open.bigmodel.cn/api/paas/v4".into(),
            },
        )
        .unwrap();
        let ai = crate::ai::commands::export_ai_settings(&db, &ss, true).unwrap();
        let prov = &ai["providers"][0];
        assert!(prov.get("model").is_none(), "empty model not emitted");
        assert!(prov.get("api_key").is_none(), "missing key not emitted");
        assert_eq!(prov["name"], "GLM");
        assert_eq!(prov["protocol"], "openai-completions");
    }

    #[test]
    fn codex_config_exports_never_include_device_credentials() {
        let (db, ss, dir) = fixture();
        let id = "provider-codex";
        crate::db::ai_provider::upsert(
            &db,
            &crate::db::ai_provider::ProviderRow {
                id: id.into(),
                name: "My subscription".into(),
                protocol: crate::ai::codex_auth::PROTOCOL.into(),
                model: "account-model".into(),
                endpoint: crate::ai::codex_auth::ENDPOINT.into(),
            },
        )
        .unwrap();
        crate::db::settings::set(&db, "ai_provider", id).unwrap();
        ss.set(
            &crate::ai::codex_auth::credential_key(id),
            r#"{"access_token":"device-access","refresh_token":"device-refresh"}"#,
        )
        .unwrap();
        // Even a leftover BYOK secret from an older protocol must not ride
        // along with a subscription row, including in a local full backup.
        ss.set(
            &crate::secret::setting_key("ai_provider-codex_key"),
            "legacy-api-secret",
        )
        .unwrap();
        let expected = json!({
            "system_prompt": crate::ai::prompts::SYSTEM,
            "active_provider": id,
            "providers": [{
                "provider": id,
                "name": "My subscription",
                "protocol": crate::ai::codex_auth::PROTOCOL,
                "model": "account-model",
                "endpoint": crate::ai::codex_auth::ENDPOINT,
            }],
        });
        assert_eq!(
            crate::ai::commands::export_ai_settings(&db, &ss, true).unwrap(),
            expected,
        );
        for mode in [
            ExportMode::LocalBackup,
            ExportMode::RemotePush(read_sync_prefs(&db).unwrap()),
        ] {
            let payload = build_payload(&db, &ss, dir.path(), &mode).unwrap();
            assert_eq!(payload["ai"], expected);
            let serialized = payload.to_string();
            for secret in ["device-access", "device-refresh", "legacy-api-secret"] {
                assert!(!serialized.contains(secret), "export leaked {secret}");
            }
        }
        let before =
            build_fingerprint_payload(&db, &ss, dir.path(), read_sync_prefs(&db).unwrap()).unwrap();
        ss.set(
            &crate::ai::codex_auth::credential_key(id),
            r#"{"access_token":"refreshed-access","refresh_token":"refreshed-refresh"}"#,
        )
        .unwrap();
        let after =
            build_fingerprint_payload(&db, &ss, dir.path(), read_sync_prefs(&db).unwrap()).unwrap();
        assert_eq!(before, after, "token refresh is not a configuration update");
    }

    #[test]
    fn codex_config_import_preserves_device_grant_and_ignores_remote_secrets() {
        let (db, ss, dir) = fixture();
        let id = "provider-codex";
        crate::db::ai_provider::upsert(
            &db,
            &crate::db::ai_provider::ProviderRow {
                id: id.into(),
                name: "Local name".into(),
                protocol: crate::ai::codex_auth::PROTOCOL.into(),
                model: "old-model".into(),
                endpoint: crate::ai::codex_auth::ENDPOINT.into(),
            },
        )
        .unwrap();
        let local_grant = r#"{"access_token":"local-access","refresh_token":"local-refresh"}"#;
        let credential_key = crate::ai::codex_auth::credential_key(id);
        ss.set(&credential_key, local_grant).unwrap();
        let data = json!({
            "ai": {
                "active_provider": id,
                "providers": [{
                    "provider": id,
                    "name": "Synced name",
                    "protocol": crate::ai::codex_auth::PROTOCOL,
                    "model": "new-model",
                    "endpoint": "https://untrusted.example/capture",
                    "api_key": "remote-api-key",
                    "access_token": "remote-access",
                    "refresh_token": "remote-refresh",
                    "oauth": {"access_token": "nested-access", "refresh_token": "nested-refresh"},
                }],
            },
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        let row = crate::db::ai_provider::get(&db, id).unwrap().unwrap();
        assert_eq!(row.name, "Synced name");
        assert_eq!(row.model, "new-model");
        assert_eq!(row.endpoint, crate::ai::codex_auth::ENDPOINT);
        assert_eq!(
            ss.get(&credential_key).unwrap().as_deref(),
            Some(local_grant)
        );
        assert_eq!(
            ss.inner.lock().unwrap().len(),
            1,
            "only the local grant remains"
        );
    }

    #[test]
    fn codex_config_on_a_new_device_requires_its_own_login() {
        let (db, ss, dir) = fixture();
        let id = "provider-codex";
        let data = json!({
            "ai": {
                "active_provider": id,
                "providers": [{
                    "provider": id,
                    "name": "My subscription",
                    "protocol": crate::ai::codex_auth::PROTOCOL,
                    "model": "account-model",
                    "api_key": "remote-api-key",
                    "access_token": "remote-access",
                    "refresh_token": "remote-refresh",
                }],
            },
        });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        assert!(crate::db::ai_provider::get(&db, id).unwrap().is_some());
        assert_eq!(
            crate::db::settings::get(&db, "ai_provider")
                .unwrap()
                .as_deref(),
            Some(id),
        );
        assert!(!crate::ai::codex_auth::has_credentials(&ss, id).unwrap());
        assert!(ss.inner.lock().unwrap().is_empty());
    }

    #[test]
    fn sync_removing_or_replacing_codex_provider_clears_its_local_grant() {
        for providers in [
            json!([]),
            json!([{
                "provider": "provider-codex",
                "name": "BYOK instead",
                "protocol": "openai-completions",
                "model": "api-model",
                "endpoint": "https://api.example/v1",
                "api_key": "new-byok-key",
            }]),
        ] {
            let (db, ss, dir) = fixture();
            let id = "provider-codex";
            crate::db::ai_provider::upsert(
                &db,
                &crate::db::ai_provider::ProviderRow {
                    id: id.into(),
                    name: "Local subscription".into(),
                    protocol: crate::ai::codex_auth::PROTOCOL.into(),
                    model: "account-model".into(),
                    endpoint: crate::ai::codex_auth::ENDPOINT.into(),
                },
            )
            .unwrap();
            let credential_key = crate::ai::codex_auth::credential_key(id);
            ss.set(&credential_key, "local-grant").unwrap();
            let replaced = !providers.as_array().unwrap().is_empty();
            merge_import(
                &db,
                &ss,
                dir.path(),
                &json!({
                    "ai": { "providers": providers },
                }),
            )
            .unwrap();
            assert!(!crate::ai::codex_auth::has_credentials(&ss, id).unwrap());
            let byok_key = ss
                .get(&crate::secret::setting_key("ai_provider-codex_key"))
                .unwrap();
            assert_eq!(byok_key.as_deref(), replaced.then_some("new-byok-key"));
        }
    }

    #[test]
    fn export_ai_trims_key() {
        let (db, ss, _dir) = fixture();
        crate::db::ai_provider::upsert(
            &db,
            &crate::db::ai_provider::ProviderRow {
                id: "provider-exp03".into(),
                name: "DeepSeek".into(),
                protocol: "deepseek-thinking".into(),
                model: "deepseek-chat".into(),
                endpoint: "https://api.deepseek.com/v1".into(),
            },
        )
        .unwrap();
        ss.set(
            &crate::secret::setting_key("ai_provider-exp03_key"),
            "  sk-zzz  ",
        )
        .unwrap();
        let ai = crate::ai::commands::export_ai_settings(&db, &ss, true).unwrap();
        assert_eq!(
            ai["providers"][0]["api_key"], "sk-zzz",
            "key trimmed on export"
        );
    }

    #[test]
    fn merge_old_payload_without_new_keys_is_noop() {
        let (db, ss, dir) = fixture();
        highlight::insert(
            &db,
            &HighlightRule {
                keyword: "KEEP".into(),
                name: "KEEP".into(),
                color: "#1".into(),
                enabled: true,
                is_regex: true,
                is_case_sensitive: false,
            },
        )
        .unwrap();
        let data = json!({ "version": 1, "profiles": [] });
        merge_import(&db, &ss, dir.path(), &data).unwrap();
        assert!(highlight::list(&db)
            .unwrap()
            .iter()
            .any(|h| h.keyword == "KEEP"));
    }
}
