//! Native AWS source management uses the same domain helpers as the GUI.

use clap::Subcommand;
use rssh_core::aws::auth::AwsAuth;
use rssh_core::commands::discovery::{
    read_dynamic_discovery_sources_from_db, set_aws_instance_connection,
    update_dynamic_discovery_sources_secure,
};
use rssh_core::error::{AppError, AppResult};
use rssh_core::models::{AwsSsmSshOptions, DynamicDiscoveryConfig, DynamicDiscoverySource};
use rssh_core::state::SessionOwner;
use serde::Serialize;
use serde_json::json;

use crate::ctx::CliCtx;

#[derive(clap::Args)]
pub struct SshArgs {
    /// Connect using SSH over SSM with this saved credential ID
    #[arg(long)]
    ssh_credential: Option<String>,
    /// SSH tunnel document (defaults to AWS-StartSSHSession)
    #[arg(long, requires = "ssh_credential")]
    ssh_document: Option<String>,
    /// portNumber parameter (22 for AWS-StartSSHSession, omitted for custom documents)
    #[arg(long, requires = "ssh_credential", value_parser = clap::value_parser!(u16).range(1..))]
    ssh_port: Option<u16>,
}

impl SshArgs {
    fn options(self) -> Option<AwsSsmSshOptions> {
        let credential_id = self.ssh_credential?;
        let document_name = self
            .ssh_document
            .unwrap_or_else(|| AwsSsmSshOptions::STANDARD_DOCUMENT.into());
        let port_number = self
            .ssh_port
            .or_else(|| (document_name == AwsSsmSshOptions::STANDARD_DOCUMENT).then_some(22));
        Some(AwsSsmSshOptions {
            credential_id,
            document_name,
            port_number,
        })
    }
}

#[derive(Subcommand)]
pub enum AwsCmd {
    /// List native AWS sources as JSON (never includes credentials)
    List,
    /// Add a native AWS discovery source; Region is explicitly supplied
    Add {
        name: String,
        #[arg(long)]
        region: String,
        #[arg(long)]
        only_ssm_available: bool,
    },
    /// Update a native AWS source by its ID
    Update {
        id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        region: Option<String>,
        #[arg(long, action = clap::ArgAction::Set)]
        enabled: Option<bool>,
        #[arg(long, action = clap::ArgAction::Set)]
        only_ssm_available: Option<bool>,
    },
    /// Set the connection method for one EC2 instance in this source
    #[command(group(clap::ArgGroup::new("method")
        .required(true)
        .args(["ssm_shell", "ssh_credential"])))]
    Connection {
        source_id: String,
        instance_id: String,
        /// Connect using SSM Shell
        #[arg(long, conflicts_with_all = ["ssh_document", "ssh_port"])]
        ssm_shell: bool,
        #[command(flatten)]
        ssh: SshArgs,
    },
    /// Remove a native AWS source and its encrypted login credentials
    Remove { id: String },
    /// Sign in through AWS's web page, then paste the authorization code
    Login { id: String },
    /// Remove this source's locally stored login credentials
    Logout { id: String },
    /// Show non-secret login status
    Status { id: String },
    /// Query EC2 in this source's configured Region and print JSON
    Discover { id: String },
}

fn print_json(value: &impl Serialize) -> AppResult<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(value)
            .map_err(|e| { AppError::other("serde_failed", json!({"err": e.to_string()})) })?
    );
    Ok(())
}

fn find_source<'a>(
    sources: &'a [DynamicDiscoverySource],
    id: &str,
) -> AppResult<&'a DynamicDiscoverySource> {
    sources
        .iter()
        .find(|s| s.id == id && matches!(s.config, DynamicDiscoveryConfig::AwsNative { .. }))
        .ok_or_else(|| AppError::not_found("aws_source_not_found", json!({})))
}

pub fn run(conn: &CliCtx, action: AwsCmd) -> AppResult<()> {
    match action {
        AwsCmd::List => {
            let sources: Vec<_> = read_dynamic_discovery_sources_from_db(&conn.db)?
                .into_iter()
                .filter(|s| matches!(s.config, DynamicDiscoveryConfig::AwsNative { .. }))
                .collect();
            return print_json(&sources);
        }
        AwsCmd::Add {
            name,
            region,
            only_ssm_available,
        } => {
            let source = DynamicDiscoverySource {
                id: uuid::Uuid::new_v4().to_string(),
                name,
                enabled: true,
                config: DynamicDiscoveryConfig::AwsNative {
                    region,
                    only_ssm_available,
                },
            };
            update_dynamic_discovery_sources_secure(
                &conn.db,
                conn.secret_store().as_ref(),
                &conn.data_dir,
                |sources| {
                    sources.push(source.clone());
                    Ok(())
                },
            )?;
            return print_json(&source);
        }
        AwsCmd::Update {
            id,
            name,
            region,
            enabled,
            only_ssm_available,
        } => {
            let output = update_dynamic_discovery_sources_secure(
                &conn.db,
                conn.secret_store().as_ref(),
                &conn.data_dir,
                |sources| {
                    find_source(sources, &id)?;
                    let source = sources
                        .iter_mut()
                        .find(|s| s.id == id)
                        .expect("validated source");
                    if let Some(name) = name {
                        source.name = name;
                    }
                    if let Some(enabled) = enabled {
                        source.enabled = enabled;
                    }
                    if let DynamicDiscoveryConfig::AwsNative {
                        region: current_region,
                        only_ssm_available: current_filter,
                    } = &mut source.config
                    {
                        if let Some(region) = region {
                            *current_region = region;
                        }
                        if let Some(filter) = only_ssm_available {
                            *current_filter = filter;
                        }
                    }
                    Ok(source.clone())
                },
            )?;
            return print_json(&output);
        }
        AwsCmd::Remove { id } => {
            update_dynamic_discovery_sources_secure(
                &conn.db,
                conn.secret_store().as_ref(),
                &conn.data_dir,
                |sources| {
                    find_source(sources, &id)?;
                    sources.retain(|s| s.id != id);
                    Ok(())
                },
            )?;
            return Ok(());
        }
        _ => {}
    }

    let auth = AwsAuth::new(conn.secret_store().clone(), conn.data_dir.clone())?;
    if let AwsCmd::Connection {
        source_id,
        instance_id,
        ssh,
        ..
    } = action
    {
        return set_aws_instance_connection(
            &conn.db,
            &auth,
            &conn.data_dir,
            &source_id,
            &instance_id,
            ssh.options(),
        );
    }

    let sources = read_dynamic_discovery_sources_from_db(&conn.db)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
    runtime.block_on(async {
        match action {
            AwsCmd::Login { id } => {
                let source = find_source(&sources, &id)?;
                let DynamicDiscoveryConfig::AwsNative { region, .. } = &source.config else {
                    unreachable!()
                };
                let login = auth.start(&id, region, &owner).await?;
                eprintln!(
                    "Open this AWS page in your browser, sign in and authorize:\n{}",
                    login.authorization_url
                );
                let code = tokio::task::spawn_blocking(|| {
                    rpassword::prompt_password("Paste the authorization code (hidden): ")
                })
                .await
                .map_err(|e| AppError::other("task_join_failed", json!({"err": e.to_string()})))?;
                let result = match code {
                    Ok(code) => {
                        match auth
                            .complete(&id, &login.login_id, code.trim(), &owner)
                            .await
                        {
                            Ok(status) => {
                                // CLI login is an explicit save action. Recheck
                                // the source under the shared auth lock before
                                // persisting the verified draft.
                                let db = conn.db.clone();
                                let source_id = id.clone();
                                auth.commit_with(&id, &login.login_id, &owner, move || {
                                    let sources = read_dynamic_discovery_sources_from_db(&db)?;
                                    find_source(&sources, &source_id)?;
                                    Ok(status)
                                })
                                .await
                            }
                            Err(error) => Err(error),
                        }
                    }
                    Err(e) => Err(e.into()),
                };
                if result.is_err() {
                    // Retain the original failure, but never silently hide a cleanup failure.
                    if let Err(error) = auth.cancel(&id, &login.login_id, &owner).await {
                        eprintln!("Login cleanup failed: {}", crate::format_lib_error(&error));
                    }
                }
                print_json(&result?)
            }
            AwsCmd::Logout { id } => {
                find_source(&sources, &id)?;
                auth.logout(&id).await
            }
            AwsCmd::Status { id } => {
                find_source(&sources, &id)?;
                print_json(&auth.status(&id)?)
            }
            AwsCmd::Discover { id } => {
                let source = find_source(&sources, &id)?;
                print_json(&rssh_core::aws::discovery::discover(&conn.db, &auth, source).await?)
            }
            _ => unreachable!("source operations handled before authentication"),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn connection_flags_apply_to_one_instance_and_follow_the_selected_document() {
        let parse = |args: &[&str]| {
            let cli = crate::Cli::try_parse_from(
                ["rssh", "aws", "connection", "source", "i-0123456789abcdef0"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )?;
            let Some(crate::Cmd::Aws {
                action:
                    AwsCmd::Connection {
                        source_id,
                        instance_id,
                        ssh,
                        ..
                    },
            }) = cli.command
            else {
                unreachable!()
            };
            assert_eq!(source_id, "source");
            assert_eq!(instance_id, "i-0123456789abcdef0");
            Ok::<_, clap::Error>(ssh.options())
        };
        let standard = parse(&["--ssh-credential", "key1"]).unwrap().unwrap();
        assert_eq!(standard.credential_id, "key1");
        assert_eq!(standard.document_name, "AWS-StartSSHSession");
        assert_eq!(standard.port_number, Some(22));
        let custom = parse(&[
            "--ssh-credential",
            "key1",
            "--ssh-document",
            "ssh-session-mgmt",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(custom.port_number, None);
        let explicit = parse(&["--ssh-credential", "key1", "--ssh-port", "2222"])
            .unwrap()
            .unwrap();
        assert_eq!(explicit.port_number, Some(2222));
        assert_eq!(parse(&["--ssm-shell"]).unwrap(), None);
        assert!(parse(&[]).is_err());
        assert!(parse(&["--ssh-document", "ssh-session-mgmt"]).is_err());
        assert!(parse(&["--ssm-shell", "--ssh-document", "ssh-session-mgmt"]).is_err());
        assert!(parse(&["--ssm-shell", "--ssh-port", "22"]).is_err());
        assert!(parse(&["--ssh-credential", "key1", "--ssh-port", "0"]).is_err());
        assert!(parse(&["--ssm-shell", "--ssh-credential", "key1"]).is_err());
    }

    #[test]
    fn source_commands_reject_connection_flags() {
        assert!(crate::Cli::try_parse_from([
            "rssh",
            "aws",
            "add",
            "source",
            "--region",
            "us-east-1",
            "--ssh-credential",
            "key1",
        ])
        .is_err());
        assert!(
            crate::Cli::try_parse_from(["rssh", "aws", "update", "source", "--ssm-shell"]).is_err()
        );
    }

    #[test]
    fn native_commands_do_not_modify_legacy_cli_sources() {
        let sources = vec![DynamicDiscoverySource {
            id: "legacy".into(),
            name: "AWS CLI".into(),
            enabled: true,
            config: DynamicDiscoveryConfig::AwsSsm {
                profile: "default".into(),
                region: "us-east-1".into(),
                only_ssm_available: false,
            },
        }];
        assert_eq!(
            find_source(&sources, "legacy").unwrap_err().code(),
            "aws_source_not_found"
        );
    }
}
