//! 自定义云同步路径配置命令（存储于 SQLite `settings` 表，随云同步下发）。

use super::run_db_task;
use crate::services::sync_extra_paths::{
    list_sync_extra_roots, SyncExtraPathEntry, SyncExtraRootInfo,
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
