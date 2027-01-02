//! 自定义云同步路径配置命令（列表存储于 SQLite `settings` 表，本机生效状态存储于本地 `settings.json`）。

use std::collections::BTreeMap;

use super::run_db_task;
use crate::services::sync_extra_paths::{
    inspect_sync_extra_json_fields_with_filter,
    list_sync_extra_root_entries as list_sync_extra_root_entries_service, list_sync_extra_roots,
    normalize_and_validate_relative_path, save_sync_extra_paths_and_reconcile_local_state,
    set_sync_extra_path_local_active as set_sync_extra_path_local_active_service,
    SyncExtraBrowseResult, SyncExtraJsonInspectResult, SyncExtraPathEntry, SyncExtraRoot,
    SyncExtraRootInfo,
};
use crate::services::sync_protocol::run_with_sync_lock;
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
    let app_state = state.inner().clone();
    run_with_sync_lock(async move {
        tauri::async_runtime::spawn_blocking(move || {
            save_sync_extra_paths_and_reconcile_local_state(&app_state.db, paths)
        })
        .await
        .map_err(|error| {
            crate::error::AppError::Config(format!("保存自定义同步路径任务失败: {error}"))
        })?
    })
    .await
    .map_err(Into::into)
}

/// 获取当前设备停用（不写入本机磁盘/配置文件）的自定义同步路径表。
#[tauri::command]
pub fn get_disabled_sync_extra_paths() -> BTreeMap<String, Vec<String>> {
    crate::settings::disabled_sync_extra_paths()
}

/// 切换单条自定义同步路径在当前设备上的本机生效状态，返回更新后的停用路径表。
#[tauri::command]
pub async fn set_sync_extra_path_local_active(
    state: tauri::State<'_, AppState>,
    root: SyncExtraRoot,
    path: String,
    active: bool,
) -> Result<BTreeMap<String, Vec<String>>, String> {
    let app_state = state.inner().clone();
    run_with_sync_lock(async move {
        tauri::async_runtime::spawn_blocking(move || {
            set_sync_extra_path_local_active_service(&app_state.db, root, &path, active)
        })
        .await
        .map_err(|error| {
            crate::error::AppError::Config(format!("切换自定义路径本机生效状态失败: {error}"))
        })?
    })
    .await
    .map_err(Into::into)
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

/// 按需检视指定自定义同步根目录下的单个结构化配置文件字段树（脱敏预览，供字段筛选使用）。
#[tauri::command]
pub async fn inspect_sync_extra_json_fields(
    state: tauri::State<'_, AppState>,
    root: SyncExtraRoot,
    path: String,
) -> Result<SyncExtraJsonInspectResult, String> {
    let app_state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let current_filter = normalize_and_validate_relative_path(&path)
            .ok()
            .and_then(|norm| {
                app_state
                    .db
                    .get_sync_extra_paths()
                    .ok()?
                    .into_iter()
                    .find(|entry| entry.root == root && entry.path.eq_ignore_ascii_case(&norm))
                    .and_then(|entry| entry.json_filter)
            });
        inspect_sync_extra_json_fields_with_filter(root, &path, current_filter.as_ref())
    })
    .await
    .map_err(|error| format!("检视 JSON 字段树失败: {error}"))?
    .map_err(Into::into)
}
