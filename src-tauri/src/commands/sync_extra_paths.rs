//! 自定义云同步路径配置命令（存储于 SQLite `settings` 表，随云同步下发）。

use super::run_db_task;
use crate::services::sync_extra_paths::{
    inspect_sync_extra_json_fields as inspect_sync_extra_json_fields_service,
    list_sync_extra_root_entries as list_sync_extra_root_entries_service, list_sync_extra_roots,
    SyncExtraBrowseResult, SyncExtraJsonInspectResult, SyncExtraPathEntry, SyncExtraRoot,
    SyncExtraRootInfo,
};
use crate::store::AppState;

/// 获取当前配置的自定义云同步路径列表。
#[tauri::command]
pub async fn get_sync_extra_paths(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<SyncExtraPathEntry>, String> {
    run_db_task(&state, |state| state.db.get_sync_extra_paths()).await
}

/// 校验并保存自定义云同步路径列表，返回规范化后的结果。
#[tauri::command]
pub async fn set_sync_extra_paths(
    state: tauri::State<'_, AppState>,
    paths: Vec<SyncExtraPathEntry>,
) -> Result<Vec<SyncExtraPathEntry>, String> {
    run_db_task(&state, move |state| state.db.set_sync_extra_paths(paths)).await
}

/// 返回受支持的自定义同步根目录及其当前本机解析路径。
#[tauri::command]
pub fn get_sync_extra_roots() -> Vec<SyncExtraRootInfo> {
    list_sync_extra_roots()
}

/// 按需浏览指定自定义同步根目录（或其子目录）的单层文件与文件夹。
#[tauri::command]
pub async fn list_sync_extra_root_entries(
    root: SyncExtraRoot,
    subdir: Option<String>,
) -> Result<SyncExtraBrowseResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        list_sync_extra_root_entries_service(root, subdir.as_deref())
    })
    .await
    .map_err(|error| format!("浏览自定义同步目录失败: {error}"))?
    .map_err(Into::into)
}

/// 按需检视指定自定义同步根目录下的单个 JSON 文件字段树（脱敏预览，供字段筛选使用）。
#[tauri::command]
pub async fn inspect_sync_extra_json_fields(
    root: SyncExtraRoot,
    path: String,
) -> Result<SyncExtraJsonInspectResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        inspect_sync_extra_json_fields_service(root, &path)
    })
    .await
    .map_err(|error| format!("检视 JSON 字段树失败: {error}"))?
    .map_err(Into::into)
}
