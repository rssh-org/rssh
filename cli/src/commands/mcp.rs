//! Local control of a running frontend and its optional MCP service.

use std::io::ErrorKind;

use clap::{Args, Subcommand};
use rssh_core::error::AppError;
use rssh_core::mcp_control::{self, ControlDescriptor, ControlRequest};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const NO_TARGET: &str = "Run an updated RSSH desktop GUI or a local headless/JetBrains frontend, then retry. The GUI/server and CLI must both support MCP control.";

pub const HELP_EXAMPLES: &str = r#"Examples:
  Keep an RSSH desktop GUI or local headless/JetBrains frontend running,
  with the terminal you want to control already connected.

  1. Start MCP:
       rssh mcp start

  2. Connect your MCP client using Streamable HTTP and the returned JSON:
       URL:                  url
       Authorization header: headers.Authorization (the full Bearer value)

  3. Call the MCP tool list_sessions with {} to list all connected sessions
     in the selected frontend. Copy the desired session_id from the result.

  4. Call the MCP tool open_session to request access to that session:
       {"session_id":"<session_id>","title":"Inspect the terminal"}
     Wait for the user to accept the request in RSSH before continuing.

  5. Call the MCP tool run_command to execute a command in that session:
       {"session_id":"<session_id>","cmd":"echo hello","explain":"Print a greeting","side_effect":"read-only"}

  Steps 3-5 are MCP tool calls made by your MCP client.
  If multiple frontends match, use the returned candidates to select one:
    rssh mcp start --instance <instance_id> --owner <owner_id>"#;

#[derive(Subcommand)]
pub enum McpCmd {
    /// Enable MCP and print its Streamable HTTP connection JSON
    Start(Selection),
    /// Stop the selected frontend's MCP service and print its stopped status
    Stop(Selection),
    /// Print the selected MCP service's running state and connection information
    Status(Selection),
}

#[derive(Args, Default)]
pub struct Selection {
    /// Instance UUID from an ambiguous-target error's candidates
    #[arg(long)]
    instance: Option<uuid::Uuid>,
    /// Frontend owner ID from an ambiguous-target error's candidates
    #[arg(long)]
    owner: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Target {
    owner_id: String,
    label: String,
}

#[derive(Deserialize)]
struct Targets {
    instance_id: String,
    targets: Vec<Target>,
}

struct Instance {
    descriptor: ControlDescriptor,
    targets: Vec<Target>,
}

#[derive(Debug)]
struct Failure {
    code: String,
    message: String,
    candidates: Vec<Value>,
    stale_endpoint: bool,
}

impl Failure {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            candidates: Vec::new(),
            stale_endpoint: false,
        }
    }

    fn json(&self) -> Value {
        let mut value = json!({"error": {"code": self.code, "message": self.message}});
        if !self.candidates.is_empty() {
            value["candidates"] = json!(self.candidates);
        }
        value
    }
}

impl From<AppError> for Failure {
    fn from(error: AppError) -> Self {
        Self::new(error.code(), crate::format_lib_error(&error))
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        let code = match error.kind() {
            ErrorKind::InvalidData => "mcp_control_response",
            _ => "mcp_control_unreachable",
        };
        Self {
            stale_endpoint: matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ),
            ..Self::new(code, error.to_string())
        }
    }
}

async fn request(
    descriptor: &ControlDescriptor,
    command: &ControlRequest,
) -> Result<Value, Failure> {
    let value = mcp_control::request(&descriptor.endpoint, command).await?;
    if let Some(error) = value.get("error") {
        return Err(Failure::new(
            error["code"].as_str().unwrap_or("mcp_control_response"),
            error["message"]
                .as_str()
                .unwrap_or("Local MCP control request failed"),
        ));
    }
    Ok(value)
}

async fn discover(
    descriptors: Vec<ControlDescriptor>,
    report_stale: bool,
) -> Result<(Vec<Instance>, Vec<Value>), Failure> {
    let mut live = Vec::new();
    let mut ignored = Vec::new();
    for descriptor in descriptors {
        let result = request(&descriptor, &ControlRequest::Targets)
            .await
            .and_then(|value| {
                let targets: Targets = serde_json::from_value(value)
                    .map_err(|_| Failure::new("mcp_control_response", "Invalid target listing"))?;
                if targets.instance_id != descriptor.instance_id
                    || targets
                        .targets
                        .iter()
                        .any(|target| target.owner_id.is_empty())
                {
                    return Err(Failure::new(
                        "mcp_control_response",
                        "Control instance or owner identity did not match",
                    ));
                }
                Ok(targets.targets)
            });
        match result {
            Ok(targets) => live.push(Instance {
                descriptor,
                targets,
            }),
            // Hosts killed before shutdown can leave a descriptor and a dead
            // socket. Only skip these during discovery, never on a selected host.
            Err(error) if error.stale_endpoint && !report_stale => continue,
            Err(error) => ignored.push(
                json!({"instance_id": descriptor.instance_id, "error": error.json()["error"]}),
            ),
        }
    }
    Ok((live, ignored))
}

fn select<'a>(
    instances: &'a [Instance],
    selection: &Selection,
    mcp: bool,
) -> Result<(&'a Instance, &'a Target), Failure> {
    let targets = || {
        instances.iter().flat_map(|instance| {
            instance
                .targets
                .iter()
                .map(move |target| (instance, target))
        })
    };
    let instance_id = selection.instance.map(|id| id.to_string());
    let mut matches: Vec<_> = targets()
        .filter(|(instance, target)| {
            instance_id
                .as_ref()
                .is_none_or(|id| id == &instance.descriptor.instance_id)
                && selection
                    .owner
                    .as_ref()
                    .is_none_or(|id| id == &target.owner_id)
        })
        .collect();
    if let [selected] = matches.as_slice() {
        return Ok(*selected);
    }
    let mut error = if matches.is_empty() {
        matches = targets().collect();
        let message = if mcp {
            format!("No matching live RSSH frontend. {NO_TARGET}")
        } else {
            "No matching RSSH frontend. Open a desktop window or connect a local headless/JetBrains frontend.".into()
        };
        Failure::new("mcp_target_not_found", message)
    } else {
        Failure::new("mcp_target_ambiguous", "Multiple RSSH frontends match. Select --instance and --owner using the candidates below.")
    };
    for (instance, target) in matches {
        let mut candidate = json!({
            "instance_id": instance.descriptor.instance_id,
            "host": instance.descriptor.host,
            "owner_id": target.owner_id,
        });
        // Only MCP exposes window titles, which can contain terminal text.
        if mcp {
            candidate["label"] = json!(target.label);
        }
        error.candidates.push(candidate);
    }
    Err(error)
}

fn validate_connection(value: &Value, instance: &Instance, target: &Target) -> Result<(), Failure> {
    let endpoint = value["url"].as_str().and_then(|s| url::Url::parse(s).ok());
    if value["instance_id"] != instance.descriptor.instance_id
        || value["owner_id"] != target.owner_id
        || value["transport"] != "streamable-http"
        || !value["headers"]["Authorization"]
            .as_str()
            .is_some_and(|header| {
                header.starts_with("Bearer ") && header.len() > 7 && !header.contains(['\r', '\n'])
            })
        || !endpoint.is_some_and(|url| {
            url.scheme() == "http"
                && url.host_str() == Some("127.0.0.1")
                && url.port().is_some_and(|port| port > 0)
                && url.path() == "/mcp"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        })
    {
        return Err(Failure::new(
            "mcp_control_response",
            "Invalid MCP connection information",
        ));
    }
    Ok(())
}

async fn execute(action: &McpCmd, instances: &[Instance]) -> Result<Value, Failure> {
    let selection = match action {
        McpCmd::Start(selection) | McpCmd::Status(selection) | McpCmd::Stop(selection) => selection,
    };
    let (instance, target) = select(instances, selection, true)?;
    let owner_id = target.owner_id.clone();
    let command = match action {
        McpCmd::Start(_) => ControlRequest::Start { owner_id },
        McpCmd::Stop(_) => ControlRequest::Stop { owner_id },
        McpCmd::Status(_) => ControlRequest::Status { owner_id },
    };
    let value = request(&instance.descriptor, &command).await?;
    if matches!(action, McpCmd::Start(_)) {
        validate_connection(&value, instance, target)?;
    } else {
        if value["instance_id"] != instance.descriptor.instance_id
            || value["owner_id"] != target.owner_id
            || !value["running"].is_boolean()
        {
            return Err(Failure::new(
                "mcp_control_response",
                "Invalid MCP status identity",
            ));
        }
        if matches!(action, McpCmd::Stop(_)) && value["running"] != false {
            return Err(Failure::new(
                "mcp_control_response",
                "MCP stop response reports the service is still running",
            ));
        }
        if value["running"] == true {
            validate_connection(&value["connection"], instance, target)?;
        } else if value.get("connection") != Some(&Value::Null) {
            return Err(Failure::new(
                "mcp_control_response",
                "Stopped MCP status included a connection",
            ));
        }
    }
    Ok(value)
}

pub fn run(action: &McpCmd) -> (Value, bool) {
    let (mut output, success, warnings) =
        run_control(true, async |instances| execute(action, instances).await);
    if !warnings.is_empty() {
        output["warnings"] = json!(warnings);
    }
    (output, success)
}

async fn session_status(selection: &Selection, instances: &[Instance]) -> Result<Value, Failure> {
    use rssh_core::commands::status::SessionStatus;
    let (instance, target) = select(instances, selection, false)?;
    let command = ControlRequest::SessionStatus {
        owner_id: target.owner_id.clone(),
    };
    let invalid = || {
        Failure::new(
            "mcp_control_response",
            "Invalid RSSH session status response",
        )
    };
    let value = request(&instance.descriptor, &command)
        .await
        .map_err(|error| {
            let message = match error.code.as_str() {
                "invalid_request" => "Update the selected RSSH host to support session status.",
                "mcp_owner_unavailable" => "The selected RSSH frontend closed.",
                "session_status_too_large" => "Session status exceeds the local IPC limit.",
                "mcp_control_stopped" | "mcp_control_unreachable" => {
                    "Cannot reach the selected RSSH host."
                }
                "session_registry_inconsistent" | "lock_poisoned" => {
                    "Failed to read RSSH session status."
                }
                _ => return invalid(),
            };
            Failure::new(error.code, message)
        })?;
    if value["instance_id"] != instance.descriptor.instance_id
        || value["owner_id"] != target.owner_id
    {
        return Err(invalid());
    }
    // Never echo a raw IPC response: other control methods may carry credentials.
    let status: SessionStatus = serde_json::from_value(value).map_err(|_| invalid())?;
    let mut result = json!(status);
    result["instance_id"] = json!(instance.descriptor.instance_id);
    result["owner_id"] = json!(target.owner_id);
    result["host"] = json!(instance.descriptor.host);
    Ok(result)
}

pub fn run_status(selection: &Selection) -> (Value, bool) {
    let (mut output, success, warnings) = run_control(false, async |instances| {
        session_status(selection, instances).await
    });
    // Discovery warnings may contain filenames or raw peer diagnostics.
    if !warnings.is_empty() {
        output["ignored_instances"] = json!(warnings.len());
    }
    (output, success)
}

fn run_control(
    report_stale: bool,
    action: impl AsyncFnOnce(&[Instance]) -> Result<Value, Failure>,
) -> (Value, bool, Vec<Value>) {
    let mut warnings = Vec::new();
    let result = (|| -> Result<Value, Failure> {
        let data_dir = rssh_core::db::data_dir()?;
        let scan = mcp_control::read_descriptors(&data_dir)?;
        warnings.extend(scan.ignored.into_iter().map(|message| json!({"error": {"code": "mcp_control_descriptor_invalid", "message": message}})));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| Failure::new("mcp_control_runtime", error.to_string()))?;
        runtime.block_on(async {
            let (instances, ignored) = discover(scan.descriptors, report_stale).await?;
            warnings.extend(ignored);
            action(&instances).await
        })
    })();
    match result {
        Ok(output) => (output, true, warnings),
        Err(error) => (error.json(), false, warnings),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};
    use mcp_control::{native_transport, read_json, write_json, REQUEST_LIMIT, RESPONSE_LIMIT};
    use tokio::io::AsyncWriteExt;

    fn instance() -> Instance {
        let instance_id = uuid::Uuid::new_v4().to_string();
        Instance {
            descriptor: ControlDescriptor {
                version: mcp_control::CONTROL_VERSION,
                endpoint: native_transport().endpoint(&instance_id).unwrap(),
                instance_id,
                pid: 1,
                host: "desktop".into(),
            },
            targets: vec![Target {
                owner_id: "window:main".into(),
                label: "Main".into(),
            }],
        }
    }

    fn connection(instance: &Instance) -> Value {
        json!({
            "url": "http://127.0.0.1:12345/mcp",
            "headers": {"Authorization": "Bearer endpoint-token"},
            "transport": "streamable-http",
            "instance_id": instance.descriptor.instance_id,
            "owner_id": "window:main",
        })
    }

    async fn serve(
        instance: &Instance,
        exchanges: Vec<(ControlRequest, Value)>,
    ) -> tokio::task::JoinHandle<()> {
        let mut listener = native_transport()
            .bind(&instance.descriptor.endpoint)
            .await
            .unwrap();
        tokio::spawn(async move {
            for (expected, response) in exchanges {
                let mut stream = listener.accept().await.unwrap();
                let request: Value = read_json(&mut *stream, REQUEST_LIMIT).await.unwrap();
                assert_eq!(request, serde_json::to_value(expected).unwrap());
                assert!(request.get("token").is_none());
                assert!(request.get("headers").is_none());
                write_json(&mut *stream, &response, RESPONSE_LIMIT)
                    .await
                    .unwrap();
            }
        })
    }

    #[test]
    fn public_mcp_commands_are_only_start_stop_and_status() {
        let command = crate::Cli::command();
        let mcp = command.find_subcommand("mcp").unwrap();
        let commands: Vec<_> = mcp
            .get_subcommands()
            .map(|command| command.get_name())
            .collect();
        assert_eq!(commands, ["start", "stop", "status"]);
        for action in commands {
            assert!(crate::Cli::try_parse_from(["rssh", "mcp", action]).is_ok());
        }
        assert!(crate::Cli::try_parse_from(["rssh", "mcp", "list"]).is_err());
    }

    #[test]
    fn selection_requires_one_matching_existing_owner() {
        let mut one = instance();
        assert!(select(std::slice::from_ref(&one), &Selection::default(), true).is_ok());
        one.targets.push(Target {
            owner_id: "window:other".into(),
            label: "Other".into(),
        });
        let error = select(std::slice::from_ref(&one), &Selection::default(), true)
            .err()
            .unwrap();
        assert_eq!(error.code, "mcp_target_ambiguous");
        assert_eq!(error.candidates.len(), 2);
        assert_eq!(error.candidates[1]["label"], "Other");
        let selected = Selection {
            instance: Some(uuid::Uuid::parse_str(&one.descriptor.instance_id).unwrap()),
            owner: Some("window:other".into()),
        };
        assert_eq!(
            select(std::slice::from_ref(&one), &selected, true)
                .unwrap()
                .1
                .owner_id,
            "window:other"
        );
        assert_eq!(
            select(&[], &Selection::default(), true).err().unwrap().code,
            "mcp_target_not_found"
        );
    }

    #[tokio::test]
    async fn descriptor_discovery_start_status_stop_need_no_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let instance = instance();
        let connection = connection(&instance);
        let owner_id = "window:main".to_owned();
        let server = serve(&instance, vec![
            (ControlRequest::Targets, json!({"instance_id": instance.descriptor.instance_id, "targets": instance.targets})),
            (ControlRequest::Start { owner_id: owner_id.clone() }, connection.clone()),
            (ControlRequest::Status { owner_id: owner_id.clone() }, json!({"instance_id": instance.descriptor.instance_id, "owner_id": owner_id, "running": true, "connection": connection})),
            (ControlRequest::Stop { owner_id: owner_id.clone() }, json!({"instance_id": instance.descriptor.instance_id, "owner_id": owner_id, "running": false, "connection": null})),
        ]).await;
        mcp_control::publish_descriptor(directory.path(), &instance.descriptor).unwrap();
        let scan = mcp_control::read_descriptors(directory.path()).unwrap();
        let (instances, warnings) = discover(scan.descriptors, true).await.unwrap();
        assert!(warnings.is_empty());
        let started = execute(&McpCmd::Start(Selection::default()), &instances)
            .await
            .unwrap();
        assert_eq!(started, connection);
        let status = execute(&McpCmd::Status(Selection::default()), &instances)
            .await
            .unwrap();
        assert_eq!(status["running"], true);
        assert_eq!(status["connection"], connection);
        let stopped = execute(&McpCmd::Stop(Selection::default()), &instances)
            .await
            .unwrap();
        assert_eq!(stopped["running"], false);
        assert_eq!(stopped["connection"], Value::Null);
        assert!(!directory.path().join("rssh.db").exists());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn session_status_selects_one_window_without_exposing_window_titles() {
        let mut instance = instance();
        let owner_id = "window-other".to_owned();
        instance.targets.push(Target {
            owner_id: owner_id.clone(),
            label: "private window title".into(),
        });
        let instances = std::slice::from_ref(&instance);
        let error = session_status(&Selection::default(), instances)
            .await
            .unwrap_err();
        assert_eq!(error.code, "mcp_target_ambiguous");
        assert_eq!(error.candidates.len(), 2);
        assert!(!error.json().to_string().contains("private"));
        let text = crate::commands::status::render(&error.json());
        assert!(text.contains("--owner window-other"));
        let empty = json!({"instance_id":instance.descriptor.instance_id, "owner_id":owner_id, "ssh":[], "sftp":[], "forwards":[]});
        let selection = Selection {
            instance: Some(instance.descriptor.instance_id.parse().unwrap()),
            owner: Some(owner_id.clone()),
        };
        let server = serve(
            &instance,
            vec![(ControlRequest::SessionStatus { owner_id }, empty)],
        )
        .await;
        let status = session_status(&selection, instances).await.unwrap();
        let text = crate::commands::status::render(&status);
        assert!(text.contains("SSH (0)\nSFTP (0)\nForwards (0)"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn session_status_checks_identity_and_prints_only_session_fields() {
        let instance = instance();
        let owner_id = instance.targets[0].owner_id.clone();
        let selected = Selection {
            instance: None,
            owner: Some(owner_id.clone()),
        };
        let response = json!({
            "instance_id":instance.descriptor.instance_id, "owner_id":owner_id,
            "connection":connection(&instance),
            "ssh":[{"session_id":"a", "phase":"ready", "host":"example", "port":22,
                    "profile_id":"p", "connected":true, "host_key":"private", "output":"private"},
                   {"session_id":"c", "phase":"ready", "host":"instance.ssm","port":null}],
            "sftp":[{"sftp_id":"b","phase":"ready","parent_ssh_id":"a","password":"private"}],
            "forwards":[{"active_id":"f", "phase":"ready","forward_id":"test","connected":true,
                "rules":[{"index":0,"type":"remote","target_port":8080,"target_host":"localhost",
                          "requested_port":0,"status":"active","effective_port":41234,"error":"private"}]}]
        });
        let query = ControlRequest::SessionStatus { owner_id };
        let mut exchanges = vec![(query.clone(), response.clone())];
        for key in ["owner_id", "instance_id", "forwards"] {
            let mut wrong = response.clone();
            wrong[key] = json!("invalid");
            exchanges.push((query.clone(), wrong));
        }
        exchanges.push((
            query.clone(),
            json!({"error":{"code":"invalid_request","message":"private"}}),
        ));
        exchanges.push((
            query,
            json!({"error":{"code":"Bearer private","message":"private"}}),
        ));
        let server = serve(&instance, exchanges).await;
        let instances = &[instance];
        let result = session_status(&selected, instances).await.unwrap();
        assert_eq!(result["host"], "desktop");
        assert_eq!(result["forwards"][0]["rules"][0]["effective_port"], 41234);
        assert!(!result.to_string().contains("private"));
        assert!(!result.to_string().contains("Bearer"));
        let text = crate::commands::status::render(&result);
        assert!(text.contains("instance.ssm\n"));
        for part in [
            "example:22",
            "parent=a",
            "remote",
            "active",
            "41234",
            "localhost:8080",
        ] {
            assert!(text.contains(part), "{text}");
        }
        for _ in 0..3 {
            assert_eq!(
                session_status(&selected, instances).await.unwrap_err().code,
                "mcp_control_response"
            );
        }
        let error = session_status(&selected, instances).await.unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert!(!error.message.contains("private"));
        let error = session_status(&selected, instances).await.unwrap_err();
        assert_eq!(error.code, "mcp_control_response");
        assert!(!error.json().to_string().contains("private"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn server_error_code_and_message_remain_machine_readable() {
        let instance = instance();
        let expected = json!({"error":{"code":"mcp_owner_unavailable","message":"The selected frontend closed"}});
        let server = serve(&instance, vec![(ControlRequest::Targets, expected.clone())]).await;
        let error = request(&instance.descriptor, &ControlRequest::Targets)
            .await
            .unwrap_err();
        assert_eq!(error.json(), expected);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn stop_requires_a_stopped_response() {
        for running in [false, true] {
            let instance = instance();
            let response = json!({
                "running": running,
                "connection": if running { connection(&instance) } else { Value::Null },
                "instance_id": instance.descriptor.instance_id,
                "owner_id": "window:main",
            });
            let server = serve(
                &instance,
                vec![(
                    ControlRequest::Stop {
                        owner_id: "window:main".into(),
                    },
                    response.clone(),
                )],
            )
            .await;
            let selection = Selection {
                instance: Some(uuid::Uuid::parse_str(&instance.descriptor.instance_id).unwrap()),
                owner: Some("window:main".into()),
            };
            let result = execute(&McpCmd::Stop(selection), &[instance]).await;
            if running {
                let error = result.unwrap_err();
                assert_eq!(error.code, "mcp_control_response");
                assert_eq!(
                    error.message,
                    "MCP stop response reports the service is still running"
                );
            } else {
                assert_eq!(result.unwrap(), response);
            }
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn discovery_reports_stale_instances_without_hiding_live_frontends() {
        let good = instance();
        let stale = instance();
        let server = serve(
            &good,
            vec![(
                ControlRequest::Targets,
                json!({"instance_id":good.descriptor.instance_id,"targets":good.targets}),
            )],
        )
        .await;
        let (live, warnings) = discover(vec![stale.descriptor, good.descriptor], true)
            .await
            .unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(warnings.len(), 1);
        let (_, target) = select(&live, &Selection::default(), true).unwrap();
        assert_eq!(target.owner_id, "window:main");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn wrong_instance_response_is_not_a_live_target() {
        let instance = instance();
        let server = serve(
            &instance,
            vec![(
                ControlRequest::Targets,
                json!({"instance_id":uuid::Uuid::new_v4().to_string(),"targets":instance.targets}),
            )],
        )
        .await;
        let (live, warnings) = discover(vec![instance.descriptor], false).await.unwrap();
        assert!(live.is_empty());
        assert_eq!(warnings[0]["error"]["code"], "mcp_control_response");
        server.await.unwrap();
    }

    #[test]
    fn invalid_connection_cannot_redirect_the_agent_to_an_external_host() {
        let instance = instance();
        let mut connection = connection(&instance);
        connection["url"] = json!("http://example.com/mcp");
        assert!(validate_connection(&connection, &instance, &instance.targets[0]).is_err());
    }

    #[tokio::test]
    async fn oversized_response_is_a_json_cli_error() {
        let instance = instance();
        let mut listener = native_transport()
            .bind(&instance.descriptor.endpoint)
            .await
            .unwrap();
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.unwrap();
            let _: ControlRequest = read_json(&mut *stream, REQUEST_LIMIT).await.unwrap();
            stream
                .write_all(&((RESPONSE_LIMIT + 1) as u32).to_be_bytes())
                .await
                .unwrap();
            stream.flush().await.unwrap();
        });
        let error = request(&instance.descriptor, &ControlRequest::Targets)
            .await
            .unwrap_err();
        assert_eq!(error.json()["error"]["code"], "mcp_control_response");
        server.await.unwrap();
    }

    #[test]
    fn transport_timeouts_remain_json_cli_errors() {
        let error = Failure::from(std::io::Error::new(
            ErrorKind::TimedOut,
            "MCP control request timed out",
        ));
        assert_eq!(
            error.json(),
            json!({"error":{"code":"mcp_control_unreachable","message":"MCP control request timed out"}})
        );
    }
}
