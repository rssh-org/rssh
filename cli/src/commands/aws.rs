//! Native AWS source management uses the same domain helpers as the GUI.

use clap::Subcommand;
use rssh_core::aws::auth::AwsAuth;
use rssh_core::commands::discovery::{
    read_dynamic_discovery_sources_from_db, update_dynamic_discovery_sources_secure,
};
use rssh_core::error::{AppError, AppResult};
use rssh_core::models::{AwsSsmSshOptions, DynamicDiscoveryConfig, DynamicDiscoverySource};
use rssh_core::state::SessionOwner;
use serde::Serialize;
use serde_json::json;

use crate::ctx::CliCtx;

#[derive(clap::Args)]
pub struct SshDefaultArgs {
    /// Connect instance cards using SSH over SSM with this saved credential ID
    #[arg(long)]
    ssh_credential: Option<String>,
    /// SSH tunnel document (defaults to AWS-StartSSHSession)
    #[arg(long, requires = "ssh_credential")]
    ssh_document: Option<String>,
    /// portNumber parameter (22 for AWS-StartSSHSession, omitted for custom documents)
    #[arg(long, requires = "ssh_credential", value_parser = clap::value_parser!(u16).range(1..))]
    ssh_port: Option<u16>,
}

impl SshDefaultArgs {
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
        #[command(flatten)]
        ssh: SshDefaultArgs,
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
        /// Restore SSM Shell as the default for this source's instance cards
        #[arg(long, conflicts_with = "ssh_credential")]
        ssm_shell: bool,
        #[command(flatten)]
        ssh: SshDefaultArgs,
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
            ssh,
        } => {
            let ssh = ssh.options();
            if let Some(options) = &ssh {
                rssh_core::db::credential::get(&conn.db, &options.credential_id)?;
            }
            let source = DynamicDiscoverySource {
                id: uuid::Uuid::new_v4().to_string(),
                name,
                enabled: true,
                config: DynamicDiscoveryConfig::AwsNative {
                    region,
                    only_ssm_available,
                    ssh,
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
            ssm_shell,
            ssh,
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
                        ssh: current_ssh,
                    } = &mut source.config
                    {
                        if let Some(region) = region {
                            *current_region = region;
                        }
                        if let Some(filter) = only_ssm_available {
                            *current_filter = filter;
                        }
                        if let Some(options) = ssh.options() {
                            rssh_core::db::credential::get(&conn.db, &options.credential_id)?;
                            *current_ssh = Some(options);
                        } else if ssm_shell {
                            *current_ssh = None;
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

    let sources = read_dynamic_discovery_sources_from_db(&conn.db)?;
    let auth = AwsAuth::new(conn.secret_store().clone(), conn.data_dir.clone())?;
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
                print_json(&rssh_core::aws::discovery::discover(&auth, source).await?)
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
    fn ssh_default_flags_follow_the_selected_document() {
        let parse = |args: &[&str]| {
            let cli = crate::Cli::try_parse_from(
                ["rssh", "aws", "update", "source"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )?;
            let Some(crate::Cmd::Aws {
                action: AwsCmd::Update { ssh, ssm_shell, .. },
            }) = cli.command
            else {
                unreachable!()
            };
            Ok::<_, clap::Error>((ssh.options(), ssm_shell))
        };
        let standard = parse(&["--ssh-credential", "key1"]).unwrap().0.unwrap();
        assert_eq!(standard.document_name, "AWS-StartSSHSession");
        assert_eq!(standard.port_number, Some(22));
        let custom = parse(&[
            "--ssh-credential",
            "key1",
            "--ssh-document",
            "ssh-session-mgmt",
        ])
        .unwrap()
        .0
        .unwrap();
        assert_eq!(custom.port_number, None);
        assert_eq!(parse(&["--ssm-shell"]).unwrap(), (None, true));
        assert!(parse(&["--ssh-document", "ssh-session-mgmt"]).is_err());
        assert!(parse(&["--ssm-shell", "--ssh-credential", "key1"]).is_err());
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
