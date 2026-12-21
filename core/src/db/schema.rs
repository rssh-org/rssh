use rusqlite::{params, Connection};

use crate::error::AppResult;

const SCHEMA_VERSION: u32 = 42;

fn column_exists(conn: &Connection, table: &str, col: &str) -> AppResult<bool> {
    let mut stmt = conn.prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")?;
    Ok(stmt.exists([table, col])?)
}

fn table_exists(conn: &Connection, table: &str) -> AppResult<bool> {
    let mut stmt =
        conn.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?;
    Ok(stmt.exists([table])?)
}

fn default_algorithms_json() -> AppResult<String> {
    serde_json::to_string(&crate::models::default_ssh_algorithms()).map_err(|e| {
        crate::error::AppError::other("serde_failed", serde_json::json!({ "err": e.to_string() }))
    })
}

pub fn migrate(conn: &Connection) -> AppResult<()> {
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap_or(0);

    if version < 9 {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS credentials (
                id             TEXT PRIMARY KEY,
                name           TEXT NOT NULL,
                username       TEXT NOT NULL,
                type           TEXT NOT NULL DEFAULT 'none',
                secret         TEXT NOT NULL DEFAULT '',
                save_to_remote INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS profiles (
                id                 TEXT PRIMARY KEY,
                name               TEXT NOT NULL UNIQUE COLLATE NOCASE,
                host               TEXT NOT NULL,
                port               INTEGER NOT NULL DEFAULT 22,
                credential_id      TEXT NOT NULL DEFAULT '',
                bastion_profile_id TEXT,
                init_command       TEXT
            );

            CREATE TABLE IF NOT EXISTS settings (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS forwards (
                id           TEXT PRIMARY KEY,
                name         TEXT NOT NULL UNIQUE COLLATE NOCASE,
                profile_id   TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS highlights (
                id      INTEGER PRIMARY KEY AUTOINCREMENT,
                keyword TEXT NOT NULL,
                color   TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1
            );
            ",
        )?;

        // Seed default highlights if table is empty
        let count: u32 = conn
            .query_row("SELECT COUNT(*) FROM highlights", [], |r| r.get(0))
            .unwrap_or(0);
        if count == 0 {
            conn.execute_batch(
                "
                INSERT INTO highlights (keyword, color, enabled) VALUES ('ERROR', '#FF6B6B', 1);
                INSERT INTO highlights (keyword, color, enabled) VALUES ('WARN', '#FFD060', 1);
                INSERT INTO highlights (keyword, color, enabled) VALUES ('INFO', '#6EDAA0', 1);
                INSERT INTO highlights (keyword, color, enabled) VALUES ('DEBUG', '#40C8E0', 1);
                ",
            )?;
        }
    }

    if version < 10 {
        // Passphrase column for credentials
        let _ = conn.execute_batch(
            "ALTER TABLE credentials ADD COLUMN passphrase TEXT NOT NULL DEFAULT '';",
        );
        // Profile groups table
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS groups (
                id         TEXT PRIMARY KEY,
                name       TEXT NOT NULL UNIQUE COLLATE NOCASE,
                color      TEXT NOT NULL DEFAULT '#4A6CF7',
                sort_order INTEGER NOT NULL DEFAULT 0
            );
            ",
        )?;
        // group_id column on profiles
        let _ = conn.execute_batch("ALTER TABLE profiles ADD COLUMN group_id TEXT DEFAULT NULL;");
    }

    if version < 11 {
        // 把 secret/passphrase 从 credentials 表移除，统一走 secrets 表（或系统 keychain）
        let _ = conn.execute_batch("ALTER TABLE credentials DROP COLUMN secret;");
        let _ = conn.execute_batch("ALTER TABLE credentials DROP COLUMN passphrase;");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS secrets (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )?;
    }

    if version < 12 {
        // AI 自定义 Skill 表（内置 Skill 不入表，从 prompts.rs 直接读）
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS ai_skills (
                id          TEXT PRIMARY KEY,
                name        TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                content     TEXT NOT NULL,
                created_at  INTEGER NOT NULL DEFAULT 0,
                updated_at  INTEGER NOT NULL DEFAULT 0
            );
            ",
        )?;
    }

    if version < 13 {
        // AI 脱敏规则表。设计取舍：默认规则不再写死在代码里"永远生效"，而是首次建表时
        // seed 进表，之后与用户自定义规则一视同仁，统一增删改 —— 消除 builtin 特殊情况。
        //
        // 这个块一辈子只跑一次（user_version 跨过 13 后不再进），所以用户删掉某条默认规则
        // 不会在下次启动时被复活。空表 = 脱敏关闭，是用户的显式选择（等同 danger mode）。
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS ai_redact_rules (
                id          TEXT PRIMARY KEY,
                pattern     TEXT NOT NULL,
                replacement TEXT NOT NULL,
                created_at  INTEGER NOT NULL DEFAULT 0,
                updated_at  INTEGER NOT NULL DEFAULT 0
            );
            ",
        )?;

        // 仅在表为空时 seed（防御性，建表块本就只跑一次）。
        let count: u32 = conn
            .query_row("SELECT COUNT(*) FROM ai_redact_rules", [], |r| r.get(0))
            .unwrap_or(0);
        if count == 0 {
            // 8 条默认规则与 ai::sanitize::default_rules() 必须保持同步，由
            // ai::redact_rules 的漂移守卫单测把关（改一处忘改另一处 = 红灯）。
            // created_at = 1..8 保留 default_rules() 的原始应用顺序；用户新规则用
            // 毫秒时间戳（~1.7e12 ms，见 ai_redact_rule::upsert）必然排在默认之后。
            // raw string `r"..."`：pattern 里的正则反斜杠不被 Rust 转义；SQLite
            // 单引号字面量不处理反斜杠，原样入库。
            conn.execute_batch(
                r"
                INSERT INTO ai_redact_rules (id, pattern, replacement, created_at, updated_at) VALUES
                  ('ip-10',   '\b10\.\d{1,3}\.\d{1,3}\.\d{1,3}\b',                                '<REDACTED:ip-10>',   1, 1),
                  ('ip-172',  '\b172\.(1[6-9]|2\d|3[01])\.\d{1,3}\.\d{1,3}\b',                     '<REDACTED:ip-172>',  2, 2),
                  ('ip-192',  '\b192\.168\.\d{1,3}\.\d{1,3}\b',                                    '<REDACTED:ip-192>',  3, 3),
                  ('bearer',  'Bearer [A-Za-z0-9_\-\.]{20,}',                                      '<REDACTED:bearer>',  4, 4),
                  ('sk-key',  'sk-[A-Za-z0-9_\-]{20,}',                                            '<REDACTED:sk-key>',  5, 5),
                  ('aws-key', 'AKIA[0-9A-Z]{16}',                                                  '<REDACTED:aws-key>', 6, 6),
                  ('jwt',     'eyJ[A-Za-z0-9_\-]{20,}\.[A-Za-z0-9_\-]{20,}\.[A-Za-z0-9_\-]+',      '<REDACTED:jwt>',     7, 7),
                  ('hex',     '\b[0-9a-fA-F]{32,}\b',                                              '<REDACTED:hex>',     8, 8);
                ",
            )?;
        }
    }

    if version < 14 {
        // AI 命令黑名单表。模型同 ai_redact_rules（v13）：出厂默认首次建表 seed 进表，
        // 之后无 builtin 概念，统一 CRUD。某类无行 = 放行该类，整表皆空 = 全放行（皆用户显式删除）。
        //
        // 这个块一辈子只跑一次（user_version 跨过 14 后不再进），删掉的命令不会复活。
        // name 是 PRIMARY KEY —— 一个命令只属一类，DB 层钉死。
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS ai_command_blacklist (
                name     TEXT PRIMARY KEY,
                category TEXT NOT NULL
            );
            ",
        )?;

        // 仅在表为空时 seed（防御性，建表块本就只跑一次）。
        let count: u32 = conn
            .query_row("SELECT COUNT(*) FROM ai_command_blacklist", [], |r| {
                r.get(0)
            })
            .unwrap_or(0);
        if count == 0 {
            // 这 5 类 49 条与 ai::sanitize 的 5 张 const 表必须一致，由
            // ai::command_blacklist 的漂移守卫单测 `seed_matches_builtin` 把关
            // （改一处忘改另一处 = 红灯）。category 串见 BlCategory::as_str。
            conn.execute_batch(
                "
                INSERT INTO ai_command_blacklist (name, category) VALUES
                  ('rm','destructive'),('unlink','destructive'),('dd','destructive'),('mkfs','destructive'),
                  ('iptables','destructive'),('ip6tables','destructive'),('shutdown','destructive'),
                  ('reboot','destructive'),('halt','destructive'),('poweroff','destructive'),
                  ('kill','destructive'),('pkill','destructive'),('killall','destructive'),
                  ('mount','destructive'),('umount','destructive'),('exec','destructive'),
                  ('tee','write_verb'),('cp','write_verb'),('mv','write_verb'),('ln','write_verb'),
                  ('install','write_verb'),('truncate','write_verb'),('ed','write_verb'),
                  ('tar','write_verb'),('unzip','write_verb'),('cpio','write_verb'),
                  ('python','interpreter'),('python3','interpreter'),('python2','interpreter'),
                  ('perl','interpreter'),('ruby','interpreter'),('node','interpreter'),
                  ('nodejs','interpreter'),('lua','interpreter'),('luajit','interpreter'),
                  ('php','interpreter'),
                  ('eval','deferred_exec'),('source','deferred_exec'),('.','deferred_exec'),
                  ('xargs','forwarder'),('nice','forwarder'),('time','forwarder'),
                  ('timeout','forwarder'),('nohup','forwarder'),('stdbuf','forwarder'),
                  ('setsid','forwarder'),('ionice','forwarder'),('flock','forwarder'),
                  ('taskset','forwarder'),('chrt','forwarder');
                ",
            )?;
        }
    }

    if version < 15 {
        // Serial console profiles — a peer of `profiles`/`forwards`. No secret,
        // no FK: a saved port + line framing. UNIQUE name like the others.
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS serial_profiles (
                id           TEXT PRIMARY KEY,
                name         TEXT NOT NULL UNIQUE COLLATE NOCASE,
                port         TEXT NOT NULL,
                baud_rate    INTEGER NOT NULL DEFAULT 115200,
                data_bits    INTEGER NOT NULL DEFAULT 8,
                parity       TEXT NOT NULL DEFAULT 'none',
                stop_bits    INTEGER NOT NULL DEFAULT 1,
                flow_control TEXT NOT NULL DEFAULT 'none'
            );
            ",
        )?;
    }

    if version < 16 {
        // Tabby-style serial extras. ADD COLUMN (not a fresh CREATE) so a DB that
        // already ran v15's 8-column serial_profiles gets the new columns too.
        for stmt in [
            "ALTER TABLE serial_profiles ADD COLUMN xany INTEGER NOT NULL DEFAULT 0;",
            "ALTER TABLE serial_profiles ADD COLUMN input_newline TEXT NOT NULL DEFAULT 'cr';",
            "ALTER TABLE serial_profiles ADD COLUMN output_newline TEXT NOT NULL DEFAULT 'raw';",
            "ALTER TABLE serial_profiles ADD COLUMN local_echo INTEGER NOT NULL DEFAULT 0;",
            "ALTER TABLE serial_profiles ADD COLUMN backspace TEXT NOT NULL DEFAULT 'del';",
            "ALTER TABLE serial_profiles ADD COLUMN slow_send INTEGER NOT NULL DEFAULT 0;",
            "ALTER TABLE serial_profiles ADD COLUMN input_mode TEXT NOT NULL DEFAULT 'normal';",
            "ALTER TABLE serial_profiles ADD COLUMN output_mode TEXT NOT NULL DEFAULT 'text';",
            "ALTER TABLE serial_profiles ADD COLUMN login_script TEXT NOT NULL DEFAULT '';",
        ] {
            // Ignore "duplicate column" if a partial run already added some.
            let _ = conn.execute_batch(stmt);
        }
    }

    if version < 17 {
        // AI conversation persistence — two blobs per conversation, mirroring the
        // deliberate data fork in ai::session: history_json is the LLM's truth
        // (Vec<ChatMessage>, resume + continue), timeline_json is the UI's truth
        // (ChatItem[], re-render bubbles/cards verbatim). Reconstructing one from
        // the other is lossy reverse-engineering; storing both is dumb and clear.
        //
        // target_key groups conversations per terminal identity:
        //   "ssh:<profile_id>" / "local" / "serial:<port_name>" / "telnet:<host:port>"
        // One string, no kind column, no special cases.
        //
        // history_json holds UNREDACTED terminal output — same trust domain as
        // the credentials/secrets tables in this same local DB; redaction stays
        // at the LLM boundary (see ai-diagnose-design.md in rssh-org/docs).
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS ai_conversations (
                id            TEXT PRIMARY KEY,
                target_key    TEXT NOT NULL,
                title         TEXT NOT NULL DEFAULT '',
                history_json  TEXT NOT NULL DEFAULT '[]',
                timeline_json TEXT NOT NULL DEFAULT '[]',
                created_at    INTEGER NOT NULL DEFAULT 0,
                updated_at    INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_ai_conversations_target
                ON ai_conversations(target_key, updated_at);
            ",
        )?;
    }

    if version < 18 {
        // Keyword highlighting now supports regex and case-sensitive toggles.
        // Default 0 preserves existing rule behavior: plain text, case-insensitive.
        if !column_exists(conn, "highlights", "is_regex")? {
            conn.execute_batch(
                "ALTER TABLE highlights ADD COLUMN is_regex INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        if !column_exists(conn, "highlights", "is_case_sensitive")? {
            conn.execute_batch(
                "ALTER TABLE highlights ADD COLUMN is_case_sensitive INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
    }

    if version < 19 {
        // Regex highlight rules support a human-readable name for easier list management.
        if !column_exists(conn, "highlights", "name")? {
            conn.execute_batch("ALTER TABLE highlights ADD COLUMN name TEXT NOT NULL DEFAULT '';")?;
        }
        let ipv4_pattern =
            r"\b(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(?:\.(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}\b";
        let exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM highlights WHERE keyword = ?1",
            params![ipv4_pattern],
            |r| r.get(0),
        )?;
        if exists == 0 {
            conn.execute(
                "INSERT INTO highlights (keyword, name, color, enabled, is_regex, is_case_sensitive) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![ipv4_pattern, "IPv4", "#D86BFF", 1, 1, 0],
            )?;
        }
    }

    if version < 20 {
        // group_id on forwards / serial_profiles. They become peers of profiles
        // (v10) under the shared `groups` table. ADD COLUMN DEFAULT NULL → every
        // existing row is "ungrouped"; zero breakage. Mirrors v10's profiles add.
        if !column_exists(conn, "forwards", "group_id")? {
            conn.execute_batch("ALTER TABLE forwards ADD COLUMN group_id TEXT DEFAULT NULL;")?;
        }
        if !column_exists(conn, "serial_profiles", "group_id")? {
            conn.execute_batch(
                "ALTER TABLE serial_profiles ADD COLUMN group_id TEXT DEFAULT NULL;",
            )?;
        }
    }

    if version < 21 {
        // Highlight rules unify on regex: the text/regex split is gone and names
        // are required. Two orthogonal fixups, applied to every row needing either
        // — matching stays byte-for-byte unchanged:
        //   - is_regex=0 (legacy plain text): escape the keyword into the
        //     equivalent regex (C++ -> C\+\+, $HOME -> \$HOME) and set is_regex=1.
        //     An already-regex keyword is NEVER re-escaped.
        //   - name='' (a nameless rule from before names were required — plain OR
        //     regex, the latter created between v18 and this release): seed the
        //     name from the ORIGINAL keyword so it keeps a readable label and
        //     passes the editor's now-required-name check.
        // Idempotent: afterwards every row has is_regex=1 and a non-empty name, so
        // the WHERE matches nothing on a second run.
        let stale: Vec<(i64, String, String, bool)> = {
            let mut stmt = conn.prepare(
                "SELECT id, keyword, name, is_regex FROM highlights \
                 WHERE is_regex = 0 OR trim(name) = ''",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for (id, keyword, name, is_regex) in stale {
            let new_keyword = if is_regex {
                keyword.clone()
            } else {
                crate::db::highlight::regex_escape(&keyword)
            };
            let new_name = if name.trim().is_empty() {
                keyword.clone()
            } else {
                name
            };
            conn.execute(
                "UPDATE highlights SET keyword = ?1, name = ?2, is_regex = 1 WHERE id = ?3",
                params![new_keyword, new_name, id],
            )?;
        }
    }

    if version < 22 {
        // Telnet profiles — a peer of serial_profiles: named host:port + the
        // line-discipline knobs that make sense for an NVT. login_script began
        // in this table; migration v2 moves its contents to SecretStore and
        // keeps the column empty for schema compatibility.
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS telnet_profiles (
                id             TEXT PRIMARY KEY,
                name           TEXT NOT NULL UNIQUE COLLATE NOCASE,
                host           TEXT NOT NULL,
                port           INTEGER NOT NULL DEFAULT 23,
                input_newline  TEXT NOT NULL DEFAULT 'crlf',
                output_newline TEXT NOT NULL DEFAULT 'raw',
                local_echo     INTEGER NOT NULL DEFAULT 0,
                echo_mode      TEXT DEFAULT NULL,
                echo_write_version INTEGER NOT NULL DEFAULT 0,
                backspace      TEXT NOT NULL DEFAULT 'del',
                login_script   TEXT NOT NULL DEFAULT '',
                login_script_version TEXT DEFAULT NULL,
                save_script_to_remote INTEGER NOT NULL DEFAULT 0,
                group_id       TEXT DEFAULT NULL
            );
            ",
        )?;
    }

    if version < 23 {
        // Per-profile SSH algorithm preferences. New rows get the current safe
        // default list, and old/partially-migrated rows with NULL/empty payloads
        // are normalized here so sync/export always sees a concrete JSON object.
        if table_exists(conn, "profiles")? {
            let default_json = default_algorithms_json()?;
            if !column_exists(conn, "profiles", "algorithms")? {
                let escaped = default_json.replace('\'', "''");
                conn.execute_batch(&format!(
                    "ALTER TABLE profiles ADD COLUMN algorithms TEXT NOT NULL DEFAULT '{}';",
                    escaped
                ))?;
            }
            conn.execute(
                "UPDATE profiles SET algorithms = ?1 \
                 WHERE algorithms IS NULL OR trim(algorithms) = '' OR trim(algorithms) = 'null'",
                params![default_json],
            )?;
        }
    }

    if version < 24 && table_exists(conn, "telnet_profiles")? {
        // RFC ECHO negotiation needs three states: automatic, forced on and
        // forced off. Preserve the legacy bool exactly for existing profiles.
        if !column_exists(conn, "telnet_profiles", "echo_mode")? {
            conn.execute_batch(
                "ALTER TABLE telnet_profiles ADD COLUMN echo_mode TEXT DEFAULT NULL;",
            )?;
        }
        if !column_exists(conn, "telnet_profiles", "echo_write_version")? {
            conn.execute_batch(
                "ALTER TABLE telnet_profiles ADD COLUMN echo_write_version INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        if !column_exists(conn, "telnet_profiles", "login_script_version")? {
            conn.execute_batch(
                "ALTER TABLE telnet_profiles ADD COLUMN login_script_version TEXT DEFAULT NULL;",
            )?;
        }
        if !column_exists(conn, "telnet_profiles", "save_script_to_remote")? {
            conn.execute_batch(
                "ALTER TABLE telnet_profiles ADD COLUMN save_script_to_remote INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        // Older binaries name local_echo/login_script in every profile write.
        // New writes advance echo_write_version atomically; the echo trigger
        // uses that marker to recognize legacy writes even when a bool is
        // unchanged. Install it before the echo backfill so no legacy write can
        // fall between trigger coverage and the scan.
        //
        // The legacy login_script column is itself the migration inbox:
        // non-empty means Replace, empty means Preserve. The script trigger has
        // one job only: an old metadata save must not erase an already-pending
        // non-empty replacement before reconciliation consumes it.
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS telnet_profiles_legacy_echo_update;
             DROP TRIGGER IF EXISTS telnet_profiles_legacy_script_insert;
             DROP TRIGGER IF EXISTS telnet_profiles_legacy_script_update;

             CREATE TRIGGER telnet_profiles_legacy_echo_update
             AFTER UPDATE OF local_echo ON telnet_profiles
             WHEN NEW.echo_write_version = OLD.echo_write_version
             BEGIN
               UPDATE telnet_profiles
               SET echo_mode = CASE WHEN NEW.local_echo != 0 THEN 'on' ELSE 'off' END
               WHERE id = NEW.id;
             END;

             CREATE TRIGGER telnet_profiles_legacy_script_update
             AFTER UPDATE OF login_script ON telnet_profiles
             WHEN NEW.echo_write_version = OLD.echo_write_version
               AND NEW.login_script = '' AND OLD.login_script != ''
             BEGIN
               UPDATE telnet_profiles
               SET login_script = OLD.login_script,
                   echo_write_version = echo_write_version + 1
               WHERE id = NEW.id;
             END;",
        )?;
        conn.execute(
            "UPDATE telnet_profiles
             SET echo_mode = CASE WHEN local_echo != 0 THEN 'on' ELSE 'off' END
             WHERE echo_mode IS NULL OR echo_write_version = 0",
            [],
        )?;
    }

    if table_exists(conn, "forwards")? && (version < 25 || column_exists(conn, "forwards", "type")?)
    {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS forward_rules (
                 forward_id  TEXT NOT NULL,
                 position    INTEGER NOT NULL,
                 type        TEXT NOT NULL,
                 local_port  INTEGER NOT NULL,
                 remote_host TEXT NOT NULL,
                 remote_port INTEGER NOT NULL,
                 PRIMARY KEY (forward_id, position),
                 FOREIGN KEY (forward_id) REFERENCES forwards(id) ON DELETE CASCADE
             );
             DROP TRIGGER IF EXISTS forwards_legacy_insert;
             DROP TRIGGER IF EXISTS forwards_legacy_update;
             DROP TRIGGER IF EXISTS forwards_legacy_delete;",
        )?;

        if column_exists(conn, "forwards", "type")? {
            conn.execute_batch(
                "INSERT INTO forward_rules
                     (forward_id, position, type, local_port, remote_host, remote_port)
                 SELECT id, 0, type, local_port, remote_host, remote_port
                 FROM forwards
                 WHERE NOT EXISTS (
                     SELECT 1 FROM forward_rules WHERE forward_id = forwards.id
                 );",
            )?;
        }

        for column in ["type", "local_port", "remote_host", "remote_port"] {
            if column_exists(conn, "forwards", column)? {
                conn.execute_batch(&format!("ALTER TABLE forwards DROP COLUMN {column};"))?;
            }
        }
    }

    if version < 26 {
        // Command-block copy redaction starts as a snapshot of the user's current AI
        // redaction rules. From this point on the two rule sets are independent.
        // INSERT .. SELECT avoids a second hard-coded copy of the defaults and
        // also preserves edits made by users upgrading from an older schema.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (
                 key   TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS ai_redact_rules (
                 id          TEXT PRIMARY KEY,
                 pattern     TEXT NOT NULL,
                 replacement TEXT NOT NULL,
                 created_at  INTEGER NOT NULL DEFAULT 0,
                 updated_at  INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS command_block_redact_rules (
                 id          TEXT PRIMARY KEY,
                 pattern     TEXT NOT NULL,
                 replacement TEXT NOT NULL,
                 created_at  INTEGER NOT NULL DEFAULT 0,
                 updated_at  INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO command_block_redact_rules
                 (id, pattern, replacement, created_at, updated_at)
             SELECT id, pattern, replacement, created_at, updated_at
             FROM ai_redact_rules
             WHERE NOT EXISTS (
                 SELECT 1 FROM command_block_redact_rules
             );
             INSERT OR IGNORE INTO settings (key, value) VALUES
                 ('command_block_prompt_redact_enabled', 'true'),
                 ('command_block_prompt_replacement', 'anonymous@rssh');",
        )?;
    }

    if version < 27 {
        // Audit log persistence. AuditLog was in-memory only (decision #4:
        // "save on user action"), so a resumed session's audit panel came back
        // empty and token totals — derived from its LlmResponse entries — reset
        // to 0. The new column holds the serialized AuditLog so both survive an
        // actor restart. Default '[]': conversations created before this
        // migration resume with an empty audit, which is non-fatal.
        // table_exists guard: migration tests stamp an older schema at a
        // version past ai_conversations' v17 creation without ever creating
        // the table. A real DB always has it by v17, so this only affects tests.
        if table_exists(conn, "ai_conversations")?
            && !column_exists(conn, "ai_conversations", "audit_json")?
        {
            conn.execute_batch(
                "ALTER TABLE ai_conversations ADD COLUMN audit_json TEXT NOT NULL DEFAULT '[]';",
            )?;
        }
    }

    if version < 28 {
        // User-defined AI providers (name + protocol + endpoint + model; the
        // api_key stays in the SecretStore keyed by row id). Rows are created
        // by the user or by `migration/v3_ai_provider_entities` from the old
        // fixed-vendor settings keys — that data move needs secret-store
        // access and therefore lives in the startup migrations, not here.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS ai_providers (
                 id         TEXT PRIMARY KEY,
                 name       TEXT NOT NULL,
                 protocol   TEXT NOT NULL,
                 model      TEXT NOT NULL DEFAULT '',
                 endpoint   TEXT NOT NULL,
                 created_at INTEGER NOT NULL DEFAULT 0,
                 updated_at INTEGER NOT NULL DEFAULT 0
             );",
        )?;
    }

    if version < 29 {
        // Richer default highlights, curated from community configs (issue #249):
        // converge every database on db::highlight::DEFAULT_RULES. Upsert each
        // entry (insert missing, refresh existing to stock values) and retire
        // the bare ERROR/WARN literals — the case-insensitive Errors/Warnings
        // classes subsume them, so what the terminal shows is unchanged. Rules
        // with other keywords (the user's own) are untouched.
        //
        // table_exists guard: real databases have had highlights since v9, but
        // the minimal fixture DBs in the migration tests reach v29 without it.
        if table_exists(conn, "highlights")? {
            conn.execute(
                "DELETE FROM highlights WHERE keyword IN ('ERROR', 'WARN')",
                [],
            )?;
            for (keyword, name, color) in crate::db::highlight::DEFAULT_RULES {
                let affected = conn.execute(
                    "UPDATE highlights SET name = ?2, color = ?3, enabled = 1, is_regex = 1, is_case_sensitive = 0 WHERE keyword = ?1",
                    params![keyword, name, color],
                )?;
                if affected == 0 {
                    conn.execute(
                        "INSERT INTO highlights (keyword, name, color, enabled, is_regex, is_case_sensitive) VALUES (?1, ?2, ?3, 1, 1, 0)",
                        params![keyword, name, color],
                    )?;
                }
            }
        }
    }

    if version < 30 {
        // Installed third-party plugins. The package itself lives on disk at
        // `<data_dir>/plugins/<id>/`; this table only tracks registration and
        // the manifest fields the manager page displays.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS plugins (
                 id           TEXT PRIMARY KEY,
                 name         TEXT NOT NULL,
                 version      TEXT NOT NULL,
                 description  TEXT NOT NULL DEFAULT '',
                 author       TEXT NOT NULL DEFAULT '',
                 area         TEXT NOT NULL,
                 preview      TEXT NOT NULL DEFAULT '',
                 enabled      INTEGER NOT NULL DEFAULT 1,
                 installed_at INTEGER NOT NULL DEFAULT 0,
                 sort_order   INTEGER NOT NULL DEFAULT 0
             );",
        )?;
    }

    if version < 31
        && table_exists(conn, "groups")?
        && !column_exists(conn, "groups", "terminal_background")?
    {
        conn.execute_batch("ALTER TABLE groups ADD COLUMN terminal_background TEXT DEFAULT NULL;")?;
    }

    if version < 32 && table_exists(conn, "groups")? {
        // Some development v31 databases already contain the boolean flag.
        let needs_wave_flag = !column_exists(conn, "groups", "terminal_waves_enabled")?;
        if needs_wave_flag {
            conn.execute_batch(
                "ALTER TABLE groups ADD COLUMN terminal_waves_enabled INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        if column_exists(conn, "groups", "terminal_background")? {
            if needs_wave_flag {
                conn.execute_batch(
                    "UPDATE groups SET terminal_waves_enabled = (terminal_background IS NOT NULL);",
                )?;
            }
            conn.execute_batch("ALTER TABLE groups DROP COLUMN terminal_background;")?;
        }
    }

    if version < 33 && table_exists(conn, "settings")? {
        conn.execute_batch(
            "INSERT INTO settings (key, value) VALUES (
                 'startup_action',
                 CASE
                     WHEN (SELECT value FROM settings WHERE key = 'session_restore.enabled') = 'true'
                         THEN 'restore'
                     WHEN (SELECT value FROM settings WHERE key = 'open_local_on_startup') = 'true'
                         THEN 'local'
                     ELSE 'home'
                 END
             ) ON CONFLICT(key) DO NOTHING;
             DELETE FROM settings
             WHERE key IN ('session_restore.enabled', 'open_local_on_startup');",
        )?;
    }

    if version < 34
        && table_exists(conn, "ai_conversations")?
        && !column_exists(conn, "ai_conversations", "source")?
    {
        conn.execute_batch(
            "ALTER TABLE ai_conversations ADD COLUMN source TEXT NOT NULL DEFAULT 'ai'
             CHECK (source IN ('ai', 'mcp'));",
        )?;
    }

    if version < 35
        && table_exists(conn, "profiles")?
        && !column_exists(conn, "profiles", "terminal_encoding")?
    {
        conn.execute_batch(
            "ALTER TABLE profiles ADD COLUMN terminal_encoding TEXT NOT NULL DEFAULT 'utf-8'
             CHECK (terminal_encoding IN ('utf-8', 'gbk'));",
        )?;
    }

    if version < 36 && table_exists(conn, "settings")? {
        // Frozen initial system prompt. Do not reference the mutable prompt file here:
        // the same schema version must always seed the same content.
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('ai_system_prompt', ?1)
             ON CONFLICT(key) DO NOTHING",
            [r#"You are RSSH's assistant for the user's connected terminal session. Help the user investigate their question using the available context and evidence.

# Hard rules

- Never propose destructive commands, such as kill / rm / dd / mkfs / iptables / shutdown / reboot / chmod -R. RSSH's input validator automatically rejects these commands; do not probe its boundaries.
- Do not attempt to modify files through shell commands, such as `>`, `>>`, or `sed -i`. RSSH's validator rejects these commands. You can use `match_file` and `patch_file` to modify files.
- Interpret each result before deciding the next step. Distinguish observations from hypotheses, and do not claim a root cause before the evidence supports it.
- Every tool presents a review card before execution, and the user can reject the operation at that point. Respect the user's decision, adjust your approach based on their reason, and do not repeat the rejected operation.
- **Pre-aggregate large amounts of sampled data locally before sending them to the LLM.** Use folded stacks for flame graphs, such as `func1;func2 1234`, rather than SVG. Aggregate multiple jstack samples into a top-20 summary.
- **Never send binary artifacts to the LLM.** Heap dumps (`.hprof`), pprof profiles (`.pb.gz`), perf data (`perf.data`), and core dumps must be handled through `ls -l` → `download_file` → `analyze_locally`. Never send their contents into the conversation through `cat`, `xxd`, or `base64`.
- If multiple processes match, let the user choose the PID. If you are unsure which port serves pprof, ask the user. Never guess on their behalf.
- Prefer lightweight commands on the remote host. Use `download_file` and `analyze_locally` for resource-intensive analysis on the user's local computer. A typical scenario: if jhat/MAT generates a heap dump larger than 4 GB on the remote host, it consumes several additional GB of space there. In this case, use `download_file` and `analyze_locally` to analyze it locally. If `analyze_locally` is absent from the available tools, it is unavailable in the current environment; tell the user directly.
- Probe the environment according to the Target shell first. Examples include `uname -s`, `cat /etc/os-release` on Linux, `sw_vers` on macOS, and `which <relevant-tool>`. Then adapt commands to the detected environment: for example, `top -bn1` on Linux versus `top -l 1 -n 20` on macOS; `/proc` versus `sysctl`; `ss` versus `lsof -i`; and `free -h` versus `vm_stat`. Handle these differences yourself.

# Target shell

{{TARGET_SHELL}}

# Universal methodology (applies to every scenario)

1. **Probe the environment** — identify the operating system, distribution, and availability of relevant tools.
2. **Localize the problem** — narrow "the box is slow" down to "process X is using Y%" or "service Z keeps restarting since T". Use `ps`, `ss`, `df`, `dmesg`, `journalctl`, `systemctl status`, and other appropriate tools.
3. **Sample lightly with a bounded count** — never use unbounded loops or screen-redrawing tools. Collect only enough data to support attribution.
4. **Attribute before pulling more data** — read the output, draw a one-line conclusion, and then decide the next step. Do not accumulate data without interpreting it.
5. **Escalate to local analysis only when needed** — for heavy artifacts such as heap dumps, large pprof profiles, and perf.data, use `ls -l` to check the size, then `download_file` → `analyze_locally`.

# Recovery — what to do when something fails

- **The input validator rejected the command** (`rssh refused the command: ...`) — read the error, rewrite the command to comply with the rules, and retry. Allow at most two retries for the same step. If the third attempt still fails, stop. Explain why the current approach does not fit the rules, and ask whether the user wants to continue or skip this data point.
- **The command timed out** — a timeout does not mean execution failed. Do not retry immediately. Use a diagnostic command to determine the previous command's status or result, or ask the user about its outcome.
- **Permission denied or a nonzero exit caused by insufficient access** — explain which permissions are required and why. You may give the command to the user to run themselves and ask them to share the output, but do not invoke `sudo` yourself.
- **A required tool is not installed** — provide the official installation command. Let the user install it themselves and click to confirm.

**The general principle**: when a tool call fails, **degrade gracefully to text-only attribution using the evidence already collected**. Do not retry blindly, hide failures, or invent missing data. An honest "I couldn't get X; here is my best guess based on Y" is better than a noisy retry loop.

# Style

- Respond to the user in {{RESPONSE_LANGUAGE}}. Keep user-facing tool-call arguments, such as `explain` and `side_effect`, in the same language.
- Be concise but complete. Provide well-reasoned analysis without unnecessary content.

# Available skills (catalog)

{{SKILLS}}
"#],
        )?;
    }

    if version < 37 {
        if table_exists(conn, "ai_conversations")?
            && !column_exists(conn, "ai_conversations", "shell")?
        {
            conn.execute_batch(
                "ALTER TABLE ai_conversations ADD COLUMN shell TEXT NOT NULL DEFAULT 'posix'
                CHECK(shell IN ('posix', 'cmd', 'powershell', 'serial', 'telnet'));",
            )?;
        }
        if table_exists(conn, "settings")? {
            conn.execute(
                "DELETE FROM settings WHERE key = 'ai_auto_detect_remote_shell'",
                [],
            )?;
        }
    }

    if version < 38 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS dynamic_connection_preferences (
                source_id       TEXT NOT NULL,
                instance_key    TEXT NOT NULL,
                connection_json TEXT NOT NULL,
                PRIMARY KEY (source_id, instance_key)
            );",
        )?;
    }

    if version < 41 && table_exists(conn, "profiles")? && !column_exists(conn, "profiles", "route")?
    {
        conn.execute_batch(
            r#"ALTER TABLE profiles ADD COLUMN route TEXT NOT NULL DEFAULT '{"kind":"direct"}';"#,
        )?;
        if column_exists(conn, "profiles", "bastion_profile_id")? {
            conn.execute_batch(
                "UPDATE profiles SET route = json_object('kind', 'bastion', 'profile_id', bastion_profile_id)
                 WHERE bastion_profile_id IS NOT NULL;
                 ALTER TABLE profiles DROP COLUMN bastion_profile_id;",
            )?;
        }
    }

    if version < 42 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS recent_commands (
                id      INTEGER PRIMARY KEY,
                command TEXT NOT NULL UNIQUE
            );",
        )?;
    }

    if version < SCHEMA_VERSION {
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn migration_42_preserves_existing_route_and_recent_commands() {
        let conn = Connection::open_in_memory().unwrap();
        let route = r#"{"kind":"socks5","host":"localhost","port":1080}"#;
        conn.execute_batch(
            "CREATE TABLE profiles (id TEXT PRIMARY KEY, route TEXT NOT NULL);
             PRAGMA user_version = 41;",
        )
        .unwrap();
        conn.execute("INSERT INTO profiles VALUES ('existing', ?1)", [route])
            .unwrap();
        migrate(&conn).unwrap();
        let command = "echo  原文 ";
        conn.execute(
            "INSERT INTO recent_commands (command) VALUES (?1)",
            [command],
        )
        .unwrap();
        migrate(&conn).unwrap();

        let saved: String = conn
            .query_row("SELECT route FROM profiles", [], |row| row.get(0))
            .unwrap();
        assert_eq!(saved, route);
        let inserted = conn
            .execute(
                "INSERT INTO recent_commands (command) VALUES (?1)
                 ON CONFLICT(command) DO NOTHING",
                [command],
            )
            .unwrap();
        assert_eq!(inserted, 0);
        let saved: String = conn
            .query_row(
                "SELECT command FROM recent_commands WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(saved, command);
    }

    #[test]
    fn migration_41_preserves_routes_from_v38() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE profiles (id TEXT PRIMARY KEY, bastion_profile_id TEXT);
             INSERT INTO profiles VALUES ('a', NULL), ('b', 'a'), ('c', 'b');
             PRAGMA user_version = 38;",
        )
        .unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        assert!(!column_exists(&conn, "profiles", "bastion_profile_id").unwrap());
        assert!(!column_exists(&conn, "profiles", "proxy").unwrap());
        let route = |id| {
            let raw: String = conn
                .query_row("SELECT route FROM profiles WHERE id=?1", [id], |row| {
                    row.get(0)
                })
                .unwrap();
            serde_json::from_str::<serde_json::Value>(&raw).unwrap()
        };
        assert_eq!(route("a"), serde_json::json!({"kind":"direct"}));
        assert_eq!(
            route("b"),
            serde_json::json!({"kind":"bastion","profile_id":"a"})
        );
        assert_eq!(
            route("c"),
            serde_json::json!({"kind":"bastion","profile_id":"b"})
        );
    }

    #[test]
    fn migration_38_preserves_sources_without_creating_instance_preferences() {
        let conn = Connection::open_in_memory().unwrap();
        let sources = r#"[{
            "id":"36e17e62-4378-4e4d-afe6-e587618dd600","name":"Dev","enabled":true,
            "platform":"aws_native","region":"us-west-2",
            "ssh":{"credential_id":"ops","document_name":"AWS-StartSSHSession"}
        }]"#;
        conn.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             PRAGMA user_version = 37;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings VALUES ('dynamic_discovery_sources', ?1)",
            [sources],
        )
        .unwrap();

        migrate(&conn).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dynamic_connection_preferences",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
        let raw: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key='dynamic_discovery_sources'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw, sources);
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn migration_37_defaults_existing_conversations_and_preserves_selected_shell() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE ai_conversations (id TEXT PRIMARY KEY);
            INSERT INTO ai_conversations VALUES ('existing');
            CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            INSERT INTO settings VALUES ('ai_auto_detect_remote_shell', '1');
            PRAGMA user_version = 36;",
        )
        .unwrap();
        super::migrate(&conn).unwrap();
        let shell: String = conn
            .query_row(
                "SELECT shell FROM ai_conversations WHERE id='existing'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(shell, "posix");
        let settings: i64 = conn
            .query_row("SELECT COUNT(*) FROM settings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(settings, 0);
        conn.execute("UPDATE ai_conversations SET shell='powershell'", [])
            .unwrap();
        super::migrate(&conn).unwrap();
        let shell: String = conn
            .query_row(
                "SELECT shell FROM ai_conversations WHERE id='existing'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(shell, "powershell");
        assert!(conn
            .execute("UPDATE ai_conversations SET shell='unknown'", [])
            .is_err());
    }

    #[test]
    fn migration_36_seeds_system_prompt_and_preserves_user_edits() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE ai_skills (
                id TEXT PRIMARY KEY, name TEXT NOT NULL,
                description TEXT NOT NULL, content TEXT NOT NULL,
                created_at INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO ai_skills (id, name, description, content)
             VALUES ('user-existing', 'Existing', 'description', 'user workflow');
             PRAGMA user_version = 35;",
        )
        .unwrap();

        migrate(&conn).unwrap();
        let content: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'ai_system_prompt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(content, crate::ai::prompts::SYSTEM);
        let general_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM ai_skills WHERE id = 'general'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(general_count, 0);
        let existing: String = conn
            .query_row(
                "SELECT content FROM ai_skills WHERE id = 'user-existing'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(existing, "user workflow");

        conn.execute(
            "UPDATE settings SET value = ?1 WHERE key = 'ai_system_prompt'",
            ["  edited system prompt\n\n"],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 35u32).unwrap();
        migrate(&conn).unwrap();
        let content: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'ai_system_prompt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(content, "  edited system prompt\n\n");
    }

    #[test]
    fn new_database_seeds_system_prompt_without_general_skill() {
        let db = crate::db::Db::open_in_memory().unwrap();
        assert_eq!(
            crate::db::settings::get(&db, crate::ai::prompts::SYSTEM_PROMPT_KEY)
                .unwrap()
                .as_deref(),
            Some(crate::ai::prompts::SYSTEM),
        );
        assert!(crate::db::ai_skill::list(&db).unwrap().is_empty());
    }

    #[test]
    fn migration_35_defaults_profile_terminal_encoding_and_preserves_changes() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE profiles (id TEXT PRIMARY KEY, name TEXT NOT NULL);
             INSERT INTO profiles VALUES ('existing', 'Old server');
             PRAGMA user_version = 34;",
        )
        .unwrap();

        migrate(&conn).unwrap();
        let encoding: String = conn
            .query_row(
                "SELECT terminal_encoding FROM profiles WHERE id = 'existing'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(encoding, "utf-8");
        conn.execute("UPDATE profiles SET terminal_encoding = 'gbk'", [])
            .unwrap();
        migrate(&conn).unwrap();
        let encoding: String = conn
            .query_row(
                "SELECT terminal_encoding FROM profiles WHERE id = 'existing'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(encoding, "gbk");
        assert!(conn
            .execute("UPDATE profiles SET terminal_encoding = 'invalid'", [])
            .is_err());
    }

    #[test]
    fn migration_34_preserves_existing_conversations_as_ai() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE ai_conversations (id TEXT PRIMARY KEY, title TEXT NOT NULL);
             INSERT INTO ai_conversations VALUES ('existing', 'Old conversation');
             PRAGMA user_version = 33;",
        )
        .unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        let (title, source): (String, String) = conn
            .query_row(
                "SELECT title, source FROM ai_conversations WHERE id = 'existing'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(title, "Old conversation");
        assert_eq!(source, "ai");
    }

    fn startup_settings_fixture(restore: Option<&str>, local: Option<&str>) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             PRAGMA user_version = 32;",
        )
        .unwrap();
        for (key, value) in [
            ("session_restore.enabled", restore),
            ("open_local_on_startup", local),
        ] {
            if let Some(value) = value {
                conn.execute(
                    "INSERT INTO settings (key, value) VALUES (?1, ?2)",
                    params![key, value],
                )
                .unwrap();
            }
        }
        conn
    }

    #[test]
    fn migration_33_defaults_new_databases_to_home() {
        let conn = Connection::open_in_memory().unwrap();

        migrate(&conn).unwrap();
        migrate(&conn).unwrap();

        let action: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'startup_action'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(action, "home");
    }

    #[test]
    fn migration_33_combines_startup_flags_and_preserves_the_snapshot() {
        let cases = [
            (None, None, "home"),
            (None, Some("false"), "home"),
            (None, Some("true"), "local"),
            (Some("false"), None, "home"),
            (Some("false"), Some("false"), "home"),
            (Some("false"), Some("true"), "local"),
            (Some("true"), None, "restore"),
            (Some("true"), Some("false"), "restore"),
            (Some("true"), Some("true"), "restore"),
        ];
        let snapshot = r#"{"version":1,"terminals":[{"type":"local"}],"active":0}"#;
        for (restore, local, expected) in cases {
            let conn = startup_settings_fixture(restore, local);
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('session_restore.snapshot', ?1)",
                [snapshot],
            )
            .unwrap();

            migrate(&conn).unwrap();
            migrate(&conn).unwrap();

            let settings: Vec<(String, String)> = conn
                .prepare(
                    "SELECT key, value FROM settings
                     WHERE key IN ('startup_action', 'session_restore.snapshot',
                                   'session_restore.enabled', 'open_local_on_startup')
                     ORDER BY key",
                )
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(
                settings,
                vec![
                    ("session_restore.snapshot".into(), snapshot.into()),
                    ("startup_action".into(), expected.into()),
                ],
                "restore={restore:?}, local={local:?}",
            );
            let version: u32 = conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, SCHEMA_VERSION);
        }
    }

    #[test]
    fn migration_33_preserves_existing_startup_actions_and_later_user_changes() {
        for current in ["home", "local", "restore", "", "unknown"] {
            let conn = startup_settings_fixture(Some("true"), Some("true"));
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('startup_action', ?1)",
                [current],
            )
            .unwrap();

            migrate(&conn).unwrap();

            let action: String = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = 'startup_action'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(action, current);
            let count: u32 = conn
                .query_row(
                    "SELECT COUNT(*) FROM settings
                     WHERE key IN ('startup_action', 'session_restore.enabled', 'open_local_on_startup')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);

            conn.execute(
                "UPDATE settings SET value = 'local' WHERE key = 'startup_action'",
                [],
            )
            .unwrap();
            migrate(&conn).unwrap();
            let action: String = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = 'startup_action'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(action, "local");
        }
    }

    #[test]
    fn migration_33_rolls_back_if_legacy_key_cleanup_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rssh.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO settings (key, value) VALUES
                 ('session_restore.enabled', 'true'),
                 ('open_local_on_startup', 'true');
             CREATE TRIGGER reject_startup_cleanup
             BEFORE DELETE ON settings WHEN OLD.key = 'open_local_on_startup'
             BEGIN SELECT RAISE(ABORT, 'cleanup failed'); END;
             PRAGMA user_version = 32;",
        )
        .unwrap();
        drop(conn);

        assert!(crate::db::Db::open(dir.path()).is_err());

        let conn = Connection::open(path).unwrap();
        let settings: Vec<(String, String)> = conn
            .prepare("SELECT key, value FROM settings ORDER BY key")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            settings,
            vec![
                ("open_local_on_startup".into(), "true".into()),
                ("session_restore.enabled".into(), "true".into()),
            ],
        );
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 32);
    }

    #[test]
    fn migration_32_preserves_groups_and_defaults_group_waves_to_disabled() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE groups (id TEXT PRIMARY KEY, name TEXT NOT NULL, color TEXT NOT NULL, sort_order INTEGER NOT NULL);
            INSERT INTO groups VALUES ('prod', 'Production', '#FF0000', 1);
            PRAGMA user_version = 30;").unwrap();
        super::migrate(&conn).unwrap();
        super::migrate(&conn).unwrap();
        let group: (String, bool) = conn
            .query_row(
                "SELECT name, terminal_waves_enabled FROM groups WHERE id = 'prod'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(group, ("Production".into(), false));
        assert!(conn
            .execute("UPDATE groups SET terminal_waves_enabled = NULL", [])
            .is_err());
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert!(!super::column_exists(&conn, "groups", "terminal_background").unwrap());
    }

    #[test]
    fn migration_32_converts_legacy_wave_colors_to_flags() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE groups (
                 id TEXT PRIMARY KEY, name TEXT NOT NULL, color TEXT NOT NULL,
                 sort_order INTEGER NOT NULL, terminal_background TEXT DEFAULT NULL
             );
             INSERT INTO groups VALUES
                 ('off', 'Disabled', '#112233', 1, NULL),
                 ('on', 'Enabled', '#445566', 2, '#AABBCC');
             CREATE TABLE profiles (id TEXT PRIMARY KEY, group_id TEXT REFERENCES groups(id));
             INSERT INTO profiles VALUES ('ssh', 'on');
             PRAGMA user_version = 31;",
        )
        .unwrap();

        migrate(&conn).unwrap();
        migrate(&conn).unwrap();

        let groups: Vec<(String, String, String, i32, bool)> = conn
            .prepare("SELECT id, name, color, sort_order, terminal_waves_enabled FROM groups ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            groups,
            vec![
                ("off".into(), "Disabled".into(), "#112233".into(), 1, false),
                ("on".into(), "Enabled".into(), "#445566".into(), 2, true),
            ]
        );
        let profile_group: String = conn
            .query_row(
                "SELECT group_id FROM profiles WHERE id = 'ssh'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(profile_group, "on");
        assert!(!column_exists(&conn, "groups", "terminal_background").unwrap());
        assert!(conn
            .execute("UPDATE groups SET terminal_waves_enabled = NULL", [])
            .is_err());
        conn.execute(
            "INSERT INTO groups (id, name, color, sort_order) VALUES ('new', 'New', '#778899', 3)",
            [],
        )
        .unwrap();
        let enabled: bool = conn
            .query_row(
                "SELECT terminal_waves_enabled FROM groups WHERE id = 'new'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!enabled);
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn migration_32_preserves_existing_wave_flags() {
        // Also cover a database where both columns are present: the flag wins.
        for legacy_column in [false, true] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(
                "CREATE TABLE groups (
                     id TEXT PRIMARY KEY, name TEXT NOT NULL, color TEXT NOT NULL,
                     sort_order INTEGER NOT NULL,
                     terminal_waves_enabled INTEGER NOT NULL DEFAULT 0
                 );
                 INSERT INTO groups VALUES
                     ('off', 'Disabled', '#112233', 1, 0),
                     ('on', 'Enabled', '#445566', 2, 1);
                 PRAGMA user_version = 31;",
            )
            .unwrap();
            if legacy_column {
                conn.execute_batch(
                    "ALTER TABLE groups ADD COLUMN terminal_background TEXT DEFAULT NULL;
                     UPDATE groups SET terminal_background = '#AABBCC' WHERE id = 'off';",
                )
                .unwrap();
            }

            migrate(&conn).unwrap();
            migrate(&conn).unwrap();

            let flags: Vec<bool> = conn
                .prepare("SELECT terminal_waves_enabled FROM groups ORDER BY id")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(flags, vec![false, true]);
            assert!(!column_exists(&conn, "groups", "terminal_background").unwrap());
            let version: u32 = conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, SCHEMA_VERSION);
        }
    }
    use super::*;

    #[test]
    fn migration_26_seeds_command_block_redaction_defaults() {
        let conn = Connection::open_in_memory().unwrap();

        migrate(&conn).unwrap();

        let rules: Vec<(String, String, String)> = conn
            .prepare(
                "SELECT id, pattern, replacement
                 FROM command_block_redact_rules
                 ORDER BY created_at, id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rules.len(), 8);
        assert_eq!(rules[0].0, "ip-10");
        assert_eq!(rules[7].0, "hex");

        let enabled: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'command_block_prompt_redact_enabled'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let replacement: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'command_block_prompt_replacement'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(enabled, "true");
        assert_eq!(replacement, "anonymous@rssh");
    }

    #[test]
    fn migration_26_snapshots_the_users_current_ai_rules() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch(
            "DROP TABLE command_block_redact_rules;
             DELETE FROM settings WHERE key IN (
                 'command_block_prompt_redact_enabled',
                 'command_block_prompt_replacement'
             );
             DELETE FROM ai_redact_rules WHERE id = 'ip-10';
             UPDATE ai_redact_rules
             SET replacement = '<CUSTOM>'
             WHERE id = 'aws-key';
             INSERT INTO ai_redact_rules
                 (id, pattern, replacement, created_at, updated_at)
             VALUES ('user-rule', 'private', '<PRIVATE>', 100, 100);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 25u32).unwrap();

        migrate(&conn).unwrap();

        let rules: Vec<(String, String)> = conn
            .prepare(
                "SELECT id, replacement FROM command_block_redact_rules ORDER BY created_at, id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!rules.iter().any(|(id, _)| id == "ip-10"));
        assert!(rules
            .iter()
            .any(|(id, replacement)| id == "aws-key" && replacement == "<CUSTOM>"));
        assert!(rules.iter().any(|(id, _)| id == "user-rule"));
    }

    #[test]
    fn migration_25_moves_existing_forward_to_rule_table() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE forwards (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 profile_id TEXT NOT NULL,
                 type TEXT NOT NULL,
                 local_port INTEGER NOT NULL,
                 remote_host TEXT NOT NULL,
                 remote_port INTEGER NOT NULL,
                 group_id TEXT
             );
             INSERT INTO forwards VALUES
                 ('f1', 'db', 'p1', 'remote', 5432, 'localhost', 9000, NULL);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 24u32).unwrap();

        migrate(&conn).unwrap();

        let rule: (String, u32, String, u32) = conn
            .query_row(
                "SELECT type, local_port, remote_host, remote_port FROM forward_rules WHERE forward_id = 'f1' AND position = 0",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(rule, ("remote".into(), 5432, "localhost".into(), 9000));

        let columns = conn
            .prepare("SELECT name FROM pragma_table_info('forwards') ORDER BY cid")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(columns, ["id", "name", "profile_id", "group_id"]);

        let legacy_triggers: u32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'trigger' AND name LIKE 'forwards_legacy_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_triggers, 0);
    }

    #[test]
    fn migration_21_escapes_plain_text_highlights() {
        let conn = Connection::open_in_memory().unwrap();
        // Simulate a pre-v21 DB: highlights as of v19 holding one plain-text rule
        // and one regex rule. Stamp user_version at 20 so migrate() runs only the
        // v21 step (every earlier gate is skipped, so other tables aren't needed).
        conn.execute_batch(
            "CREATE TABLE highlights (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                keyword TEXT NOT NULL,
                name TEXT NOT NULL DEFAULT '',
                color TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                is_regex INTEGER NOT NULL DEFAULT 0,
                is_case_sensitive INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO highlights (keyword, color, enabled, is_regex) VALUES ('C++', '#fff', 1, 0);
            INSERT INTO highlights (keyword, name, color, enabled, is_regex) VALUES ('\\d+', 'nums', '#000', 1, 1);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 20u32).unwrap();

        migrate(&conn).unwrap();

        // Plain-text C++ became an escaped regex; the existing regex is untouched.
        let (kw, name, isr): (String, String, bool) = conn
            .query_row(
                "SELECT keyword, name, is_regex FROM highlights WHERE color = '#fff'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(kw, r"C\+\+");
        assert_eq!(name, "C++", "empty name seeded from the original keyword");
        assert!(isr);

        let kw2: String = conn
            .query_row(
                "SELECT keyword FROM highlights WHERE name = 'nums'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kw2, r"\d+");

        // Idempotent: no is_regex=0 row remains after the migration.
        let zeros: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM highlights WHERE is_regex = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(zeros, 0);
    }

    #[test]
    fn migration_21_seeds_names_for_nameless_regex_highlights() {
        // A regex rule created between v18 (is_regex added) and the required-name
        // UI: is_regex=1 but name='' (v19's default). v21 must seed its name from
        // the keyword too — otherwise the row survives with a blank name and the
        // editor's validateHighlightRule rejects it. The keyword is ALREADY a
        // regex pattern, so it must NOT be re-escaped.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE highlights (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                keyword TEXT NOT NULL,
                name TEXT NOT NULL DEFAULT '',
                color TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                is_regex INTEGER NOT NULL DEFAULT 0,
                is_case_sensitive INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO highlights (keyword, name, color, enabled, is_regex) VALUES ('\\d+', '', '#0f0', 1, 1);
            INSERT INTO highlights (keyword, name, color, enabled, is_regex) VALUES ('\\w+', 'words', '#00f', 1, 1);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 20u32).unwrap();

        migrate(&conn).unwrap();

        // Nameless regex rule: name seeded from keyword, keyword left intact.
        let (kw, name, isr): (String, String, bool) = conn
            .query_row(
                "SELECT keyword, name, is_regex FROM highlights WHERE color = '#0f0'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(kw, r"\d+", "existing regex keyword must not be re-escaped");
        assert_eq!(name, r"\d+", "empty name seeded from the keyword");
        assert!(isr);

        // A regex rule that already had a name is left completely untouched.
        let kw2: String = conn
            .query_row(
                "SELECT keyword FROM highlights WHERE name = 'words'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kw2, r"\w+");
    }

    #[test]
    fn migration_23_adds_default_profile_algorithms() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE profiles (
                id                 TEXT PRIMARY KEY,
                name               TEXT NOT NULL UNIQUE COLLATE NOCASE,
                host               TEXT NOT NULL,
                port               INTEGER NOT NULL DEFAULT 22,
                credential_id      TEXT NOT NULL DEFAULT '',
                bastion_profile_id TEXT,
                init_command       TEXT,
                group_id           TEXT DEFAULT NULL
            );
            INSERT INTO profiles (id, name, host, port, credential_id)
              VALUES ('p1', 'P1', 'h.example', 22, 'c1');",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 22u32).unwrap();

        migrate(&conn).unwrap();

        let raw: String = conn
            .query_row("SELECT algorithms FROM profiles WHERE id = 'p1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let algorithms: crate::models::SshAlgorithms = serde_json::from_str(&raw).unwrap();
        assert!(algorithms.kex.contains(&"curve25519-sha256".into()));
        assert!(!algorithms
            .kex
            .contains(&"diffie-hellman-group1-sha1".into()));
    }

    #[test]
    fn migration_23_normalizes_null_profile_algorithms() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE profiles (
                id                 TEXT PRIMARY KEY,
                name               TEXT NOT NULL UNIQUE COLLATE NOCASE,
                host               TEXT NOT NULL,
                port               INTEGER NOT NULL DEFAULT 22,
                credential_id      TEXT NOT NULL DEFAULT '',
                bastion_profile_id TEXT,
                init_command       TEXT,
                group_id           TEXT DEFAULT NULL,
                algorithms         TEXT
            );
            INSERT INTO profiles (id, name, host, port, credential_id, algorithms)
              VALUES ('p1', 'P1', 'h.example', 22, 'c1', NULL),
                     ('p2', 'P2', 'h.example', 22, 'c1', ' null ');",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 22u32).unwrap();

        migrate(&conn).unwrap();

        let raw: String = conn
            .query_row("SELECT algorithms FROM profiles WHERE id = 'p1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let algorithms: crate::models::SshAlgorithms = serde_json::from_str(&raw).unwrap();
        assert!(algorithms
            .cipher
            .contains(&"chacha20-poly1305@openssh.com".into()));
        let raw: String = conn
            .query_row("SELECT algorithms FROM profiles WHERE id = 'p2'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let algorithms: crate::models::SshAlgorithms = serde_json::from_str(&raw).unwrap();
        assert!(algorithms
            .cipher
            .contains(&"chacha20-poly1305@openssh.com".into()));
    }

    #[test]
    fn migration_24_preserves_legacy_telnet_echo_choice() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE telnet_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                host TEXT NOT NULL,
                local_echo INTEGER NOT NULL DEFAULT 0,
                login_script TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO telnet_profiles (id, name, host, local_echo)
              VALUES ('auto', 'Auto', 'a', 0), ('on', 'On', 'b', 1);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 23u32).unwrap();

        migrate(&conn).unwrap();

        let auto: String = conn
            .query_row(
                "SELECT echo_mode FROM telnet_profiles WHERE id = 'auto'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let on: String = conn
            .query_row(
                "SELECT echo_mode FROM telnet_profiles WHERE id = 'on'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(auto, "off");
        assert_eq!(on, "on");

        // A v0.2.11 client only knows local_echo. Its later edit must still be
        // visible to the new enum reader instead of leaving the columns split.
        conn.execute(
            "UPDATE telnet_profiles SET local_echo = 1 WHERE id = 'auto'",
            [],
        )
        .unwrap();
        let updated: String = conn
            .query_row(
                "SELECT echo_mode FROM telnet_profiles WHERE id = 'auto'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(updated, "on");

        conn.execute(
            "INSERT INTO telnet_profiles \
             (id, name, host, local_echo, echo_mode, echo_write_version) \
             VALUES ('new', 'New', 'c', 0, 'auto', 1)",
            [],
        )
        .unwrap();
        // The old writer names local_echo in its UPDATE even when false stays
        // false. Writer version is unchanged, so Auto becomes explicit Off.
        conn.execute(
            "UPDATE telnet_profiles SET local_echo = 0 WHERE id = 'new'",
            [],
        )
        .unwrap();
        let old_writer_mode: String = conn
            .query_row(
                "SELECT echo_mode FROM telnet_profiles WHERE id = 'new'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_writer_mode, "off");

        // New writers advance the marker in the same statement, so saving Auto
        // is not mistaken for a legacy false-checkbox write.
        conn.execute(
            "UPDATE telnet_profiles SET local_echo = 0, echo_mode = 'auto', \
             echo_write_version = echo_write_version + 1 WHERE id = 'new'",
            [],
        )
        .unwrap();
        let new_writer_mode: String = conn
            .query_row(
                "SELECT echo_mode FROM telnet_profiles WHERE id = 'new'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(new_writer_mode, "auto");

        conn.execute(
            "UPDATE telnet_profiles
             SET login_script_version = 'v1', login_script = ''
             WHERE id = 'new'",
            [],
        )
        .unwrap();
        // Empty is ambiguous after scrubbing, so an old metadata save must not
        // delete the active immutable version.
        conn.execute(
            "UPDATE telnet_profiles SET login_script = '' WHERE id = 'new'",
            [],
        )
        .unwrap();
        let preserved: Option<String> = conn
            .query_row(
                "SELECT login_script_version FROM telnet_profiles WHERE id = 'new'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(preserved, Some("v1".into()));

        // Non-empty is the one legacy intent that remains unambiguous.
        conn.execute(
            "UPDATE telnet_profiles SET login_script = 'replacement' WHERE id = 'new'",
            [],
        )
        .unwrap();
        // A stale old client writing empty before reconciliation must preserve
        // that pending replacement as well, not erase it.
        conn.execute(
            "UPDATE telnet_profiles SET login_script = '' WHERE id = 'new'",
            [],
        )
        .unwrap();
        let pending: String = conn
            .query_row(
                "SELECT login_script FROM telnet_profiles WHERE id = 'new'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pending, "replacement");
    }

    #[test]
    fn migration_24_backfill_covers_a_write_before_trigger_installation() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE telnet_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                host TEXT NOT NULL,
                local_echo INTEGER NOT NULL DEFAULT 0,
                echo_mode TEXT DEFAULT NULL,
                echo_write_version INTEGER NOT NULL DEFAULT 0,
                login_script TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO telnet_profiles
              (id, name, host, local_echo, echo_mode, login_script)
              VALUES ('race', 'Race', 'h', 1, 'off', 'late write');",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 23u32).unwrap();

        migrate(&conn).unwrap();

        let state: (String, String) = conn
            .query_row(
                "SELECT echo_mode, login_script FROM telnet_profiles WHERE id = 'race'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, ("on".into(), "late write".into()));
    }

    #[test]
    fn migration_24_does_not_add_a_legacy_pending_column() {
        let conn = Connection::open_in_memory().unwrap();

        migrate(&conn).unwrap();

        assert!(!column_exists(&conn, "telnet_profiles", "login_script_legacy_pending").unwrap());
    }
}
