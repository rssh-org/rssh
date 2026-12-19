//! Read-only snapshot of one frontend's registered transports. Only these
//! fields cross local IPC, never credentials, terminal output or diagnostics.

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::{locked, AppError, AppResult};
use crate::models::ForwardType;
use crate::ssh::forward::{ForwardRuleStats, ForwardRuleStatus};
use crate::state::{AppState, SessionKind, SessionOwner, SessionPhase};

#[derive(Default, Serialize, Deserialize)]
pub struct SessionStatus {
    pub ssh: Vec<SshStatus>,
    pub sftp: Vec<SftpStatus>,
    pub forwards: Vec<ForwardStatus>,
}

#[derive(Serialize, Deserialize)]
pub struct SshStatus {
    pub session_id: String,
    pub phase: SessionPhase,
    pub profile_id: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub connected: Option<bool>,
}

#[derive(Serialize, Deserialize)]
pub struct SftpStatus {
    pub sftp_id: String,
    pub phase: SessionPhase,
    pub parent_ssh_id: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
}

#[derive(Serialize, Deserialize)]
pub struct ForwardStatus {
    pub active_id: String,
    pub phase: SessionPhase,
    pub forward_id: Option<String>,
    pub connected: Option<bool>,
    pub rules: Vec<RuleStatus>,
}

#[derive(Serialize, Deserialize)]
pub struct RuleStatus {
    pub index: usize,
    #[serde(rename = "type")]
    pub forward_type: ForwardType,
    pub status: ForwardRuleStatus,
    pub requested_port: u16,
    pub effective_port: Option<u32>,
    pub target_host: Option<String>,
    pub target_port: Option<u16>,
}

fn rule_status(stats: ForwardRuleStats) -> RuleStatus {
    let rule = stats.rule;
    let (requested_port, target_port) = match rule.forward_type {
        ForwardType::Local => (rule.local_port, Some(rule.remote_port)),
        ForwardType::Remote => (rule.remote_port, Some(rule.local_port)),
        ForwardType::Dynamic => (rule.local_port, None),
    };
    // Forward targets are free-form configuration. Do not publish URL
    // userinfo, query strings or the unused host on a SOCKS rule.
    let host = rule.remote_host;
    let plain_host = host
        .chars()
        .all(|c| c.is_alphanumeric() || ".-_:%[]".contains(c));
    RuleStatus {
        index: stats.index,
        forward_type: rule.forward_type,
        status: stats.status,
        requested_port,
        effective_port: stats.effective_port.filter(|p| (1..=65535).contains(p)),
        target_host: (target_port.is_some() && plain_host).then_some(host),
        target_port,
    }
}

fn ready_handle<'a, T>(
    id: &str,
    phase: SessionPhase,
    handle: Option<&'a T>,
) -> AppResult<Option<&'a T>> {
    if (phase == SessionPhase::Ready) != handle.is_some() {
        return Err(AppError::other(
            "session_registry_inconsistent",
            json!({"id":id}),
        ));
    }
    Ok(handle)
}

pub fn session_status(state: &AppState, owner: &SessionOwner) -> AppResult<SessionStatus> {
    let mut result = SessionStatus::default();
    // Same lock order as activation and close. Pending and closing resources
    // have no live handle, and a closed tombstone must never be listed.
    let registry = locked(&state.lifecycle_sessions)?;
    for (id, record) in registry.iter().filter(|(_, r)| &r.owner == owner) {
        let phase = record.phase();
        if phase == SessionPhase::Closed {
            continue;
        }
        match record.kind {
            SessionKind::Ssh => {
                let sessions = locked(&state.sessions)?;
                let handle = ready_handle(id, phase, sessions.get(id))?;
                result.ssh.push(SshStatus {
                    session_id: id.clone(),
                    phase,
                    // SSM uses a synthetic conversation key containing the credential ID.
                    profile_id: handle
                        .filter(|h| h.tunnel_cleanup.is_none())
                        .map(|h| h.profile_id().to_owned()),
                    host: handle.map(|h| h.identity().host.clone()),
                    port: handle.and_then(|h| h.target_port),
                    connected: handle.map(|h| !h.output.is_closed()),
                });
            }
            SessionKind::Sftp => {
                let sessions = locked(&state.sftp_sessions)?;
                let handle = ready_handle(id, phase, sessions.get(id))?;
                let target = handle.and_then(|h| h.direct_target());
                result.sftp.push(SftpStatus {
                    sftp_id: id.clone(),
                    phase,
                    parent_ssh_id: record.parent.clone(),
                    host: target.map(|(host, _)| host.to_owned()),
                    port: target.map(|(_, port)| port),
                });
            }
            SessionKind::Forward => {
                let forwards = locked(&state.active_forwards)?;
                let handle = ready_handle(id, phase, forwards.get(id))?;
                let stats = handle.map(|h| h.stats());
                result.forwards.push(ForwardStatus {
                    active_id: id.clone(),
                    phase,
                    forward_id: handle.map(|h| h.forward_id.clone()),
                    connected: stats.as_ref().map(|s| s.connected),
                    rules: stats
                        .into_iter()
                        .flat_map(|s| s.rules)
                        .map(rule_status)
                        .collect(),
                });
            }
            _ => {}
        }
    }
    drop(registry);
    result.ssh.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    result.sftp.sort_by(|a, b| a.sftp_id.cmp(&b.sftp_id));
    result
        .forwards
        .sort_by(|a, b| a.active_id.cmp(&b.active_id));
    Ok(result)
}
