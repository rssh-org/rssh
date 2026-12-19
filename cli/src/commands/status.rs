//! Human-readable view of the validated local control response.

use serde_json::Value;

use super::mcp;

pub fn run(selection: &mcp::Selection, json: bool) -> bool {
    let (output, success) = mcp::run_status(selection);
    if json {
        println!("{output}");
    } else if success {
        println!("{}", render(&output));
    } else {
        eprintln!("{}", render(&output));
    }
    success
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or("-").escape_debug().to_string()
}

fn connection(value: &Value) -> &'static str {
    match value["connected"].as_bool() {
        Some(true) => " connected",
        Some(false) => " disconnected",
        None => "",
    }
}

fn address(host: &Value, port: &Value) -> String {
    if host.is_null() {
        return String::new();
    }
    let host = text(host);
    if port.is_null() {
        return format!(" {host}");
    }
    if host.contains(':') {
        format!(" [{host}]:{port}")
    } else {
        format!(" {host}:{port}")
    }
}

pub(super) fn render(output: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(count) = output["ignored_instances"].as_u64() {
        lines.push(format!(
            "Warning: ignored {count} invalid or unreachable RSSH instance(s)."
        ));
    }
    if let Some(error) = output.get("error") {
        lines.push(format!(
            "error: {} ({})",
            text(&error["message"]),
            text(&error["code"])
        ));
        if let Some(candidates) = output["candidates"].as_array() {
            for c in candidates {
                lines.push(format!(
                    "  {}  --instance {} --owner {}",
                    text(&c["host"]),
                    text(&c["instance_id"]),
                    text(&c["owner_id"])
                ));
            }
        }
        return lines.join("\n");
    }
    lines.push(format!(
        "RSSH {}  instance={}  owner={}",
        text(&output["host"]),
        text(&output["instance_id"]),
        text(&output["owner_id"])
    ));
    for (field, title, id) in [
        ("ssh", "SSH", "session_id"),
        ("sftp", "SFTP", "sftp_id"),
        ("forwards", "Forwards", "active_id"),
    ] {
        let entries = output[field].as_array().expect("validated session list");
        lines.push(format!("{title} ({})", entries.len()));
        for entry in entries {
            let mut line = format!(
                "  {}  {}{}{}",
                text(&entry[id]),
                text(&entry["phase"]),
                connection(entry),
                address(&entry["host"], &entry["port"])
            );
            if !entry["parent_ssh_id"].is_null() {
                line.push_str(&format!(" parent={}", text(&entry["parent_ssh_id"])));
            }
            lines.push(line);
            if let Some(rules) = entry["rules"].as_array() {
                lines.extend(rules.iter().map(render_rule));
            }
        }
    }
    lines.join("\n")
}

fn render_rule(rule: &Value) -> String {
    let requested = &rule["requested_port"];
    let target = address(&rule["target_host"], &rule["target_port"]);
    let port = rule["effective_port"]
        .as_u64()
        .map_or_else(|| "-".to_string(), |p| p.to_string());
    let target = if target.is_empty() {
        target
    } else {
        format!(" ->{target}")
    };
    format!(
        "    #{} {} {}  listen={port} requested={requested}{target}",
        rule["index"],
        text(&rule["type"]),
        text(&rule["status"])
    )
}
