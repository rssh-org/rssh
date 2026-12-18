use rssh_core::error::AppResult;
use rssh_core::models::{
    AwsSsmSshOptions, ConnectorSpec, DiscoveryTag, DynamicDiscoveryContext,
    DynamicDiscoveryPlatform, DynamicDiscoverySnapshot, DynamicDiscoverySource,
    DynamicDiscoveryToolStatus,
};
use rssh_core::state::AppState;
use std::sync::Arc;
use tauri::State;

#[tauri::command]
pub fn list_discovery_tags(state: State<'_, Arc<AppState>>) -> AppResult<Vec<DiscoveryTag>> {
    let runtime = tauri::async_runtime::handle();
    let _guard = runtime.inner().enter();
    rssh_core::commands::discovery::list_discovery_tags(state.inner().as_ref())
}

#[tauri::command]
pub async fn save_discovery_tags(
    state: State<'_, Arc<AppState>>,
    tags: Vec<DiscoveryTag>,
    expected_tags: Vec<DiscoveryTag>,
) -> AppResult<()> {
    rssh_core::commands::discovery::save_discovery_tags(state.inner().as_ref(), tags, expected_tags)
        .await
}

#[tauri::command]
pub async fn match_discovery_tags(
    patterns: Vec<String>,
    names: Vec<String>,
) -> AppResult<Vec<Option<usize>>> {
    rssh_core::commands::discovery::match_discovery_tags(patterns, names).await
}

#[tauri::command]
pub fn list_dynamic_discovery_sources(
    state: State<'_, Arc<AppState>>,
) -> AppResult<Vec<DynamicDiscoverySource>> {
    let runtime = tauri::async_runtime::handle();
    let _guard = runtime.inner().enter();
    rssh_core::commands::discovery::list_dynamic_discovery_sources(state.inner().as_ref())
}

#[tauri::command]
pub async fn get_aws_connection_preferences(
    state: State<'_, Arc<AppState>>,
    targets: Vec<ConnectorSpec>,
) -> AppResult<Vec<Option<AwsSsmSshOptions>>> {
    rssh_core::commands::discovery::get_aws_connection_preferences(state.inner(), targets).await
}

#[tauri::command]
pub async fn save_aws_connection_preference(
    state: State<'_, Arc<AppState>>,
    target: ConnectorSpec,
    ssh: Option<AwsSsmSshOptions>,
    other_targets: Option<Vec<ConnectorSpec>>,
) -> AppResult<()> {
    rssh_core::commands::discovery::save_aws_connection_preference(
        state.inner(),
        target,
        ssh,
        other_targets,
    )
    .await
}

#[tauri::command]
pub async fn save_dynamic_discovery_sources(
    window: tauri::Window,
    state: State<'_, Arc<AppState>>,
    sources: Vec<DynamicDiscoverySource>,
    auth_commit: Option<rssh_core::commands::discovery::AwsSigninCommit>,
    expected_sources: Option<Vec<DynamicDiscoverySource>>,
) -> AppResult<()> {
    rssh_core::commands::discovery::save_dynamic_discovery_sources_for_owner(
        state.inner().clone(),
        sources,
        rssh_core::state::SessionOwner::Window(window.label().to_owned()),
        auth_commit,
        expected_sources,
    )
    .await
}

#[tauri::command]
pub async fn dynamic_discovery_tool_status(
    platform: DynamicDiscoveryPlatform,
) -> AppResult<DynamicDiscoveryToolStatus> {
    rssh_core::commands::discovery::dynamic_discovery_tool_status(platform).await
}

#[tauri::command]
pub async fn list_dynamic_discovery_contexts(
    platform: DynamicDiscoveryPlatform,
) -> AppResult<Vec<DynamicDiscoveryContext>> {
    rssh_core::commands::discovery::list_dynamic_discovery_contexts(platform).await
}

#[tauri::command]
pub async fn discover_dynamic_targets(
    state: State<'_, Arc<AppState>>,
    source_id: Option<String>,
) -> AppResult<DynamicDiscoverySnapshot> {
    rssh_core::commands::discovery::discover_dynamic_targets(state.inner().as_ref(), source_id)
        .await
}
