//! 自定义云同步路径的校验、打包（`extra.zip`）与事务式还原。
//!
//! 仅允许在受控的 5 个应用配置根目录下同步相对路径，复用与 `skills.zip` 相同的
//! 体积/条目上限与「同文件系统 staging → 原子 rename → 失败逆序回滚」语义。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use tempfile::{tempdir, Builder, TempDir};
use zip::write::SimpleFileOptions;
use zip::DateTime;

use crate::error::AppError;
use crate::services::skill::SkillService;
use crate::services::sync_protocol::{
    io_context_localized, localized, MAX_SYNC_ARTIFACT_BYTES, REMOTE_EXTRA_ZIP,
};

/// 最多允许配置的自定义同步路径条数。
pub const MAX_SYNC_EXTRA_PATHS: usize = 64;

/// `extra.zip` 内统一顶层命名空间，便于区分与校验归档条目。
pub(crate) const EXTRA_ARCHIVE_PREFIX: &str = "_extra";

/// 与 `skills.zip` 保持一致的归档条目数上限。
const MAX_EXTRA_ARCHIVE_ENTRIES: usize = 30_000;

/// Windows 设备保留名（不区分大小写，且忽略扩展名）。
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn default_enabled() -> bool {
    true
}

/// 受支持的自定义同步根目录。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncExtraRoot {
    /// Claude Code 配置目录（默认 `~/.claude`）
    Claude,
    /// Antigravity CLI 数据目录（默认 `~/.gemini/antigravity-cli`）
    AgyCli,
    /// Antigravity 共享配置目录（默认 `~/.gemini/config`）
    AgyConfig,
    /// CodeBuddy 配置目录（默认 `~/.codebuddy`）
    Codebuddy,
    /// Qoder CLI 国际版配置目录（默认 `~/.qoder`）
    Qoder,
}

impl SyncExtraRoot {
    pub const ALL: [SyncExtraRoot; 5] = [
        SyncExtraRoot::Claude,
        SyncExtraRoot::AgyCli,
        SyncExtraRoot::AgyConfig,
        SyncExtraRoot::Codebuddy,
        SyncExtraRoot::Qoder,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::AgyCli => "agy_cli",
            Self::AgyConfig => "agy_config",
            Self::Codebuddy => "codebuddy",
            Self::Qoder => "qoder",
        }
    }

    pub fn from_str_id(value: &str) -> Option<Self> {
        match value {
            "claude" => Some(Self::Claude),
            "agy_cli" => Some(Self::AgyCli),
            "agy_config" => Some(Self::AgyConfig),
            "codebuddy" => Some(Self::Codebuddy),
            "qoder" => Some(Self::Qoder),
            _ => None,
        }
    }

    pub fn resolve_dir(self) -> PathBuf {
        match self {
            Self::Claude => crate::config::get_claude_config_dir(),
            Self::AgyCli => crate::agy_config::agy_dir(),
            Self::AgyConfig => crate::agy_config::customizations_dir(),
            Self::Codebuddy => crate::codebuddy_config::data_dir(),
            Self::Qoder => crate::qoder_config::data_dir(crate::qoder_config::QoderEdition::Global),
        }
    }
}

/// 单条自定义同步路径配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncExtraPathEntry {
    pub root: SyncExtraRoot,
    pub path: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

/// 返回给前端展示的根目录信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncExtraRootInfo {
    pub id: SyncExtraRoot,
    pub resolved_dir: String,
}

/// 列出全部受支持的根目录及其当前本机解析路径。
pub fn list_sync_extra_roots() -> Vec<SyncExtraRootInfo> {
    SyncExtraRoot::ALL
        .iter()
        .map(|root| SyncExtraRootInfo {
            id: *root,
            resolved_dir: root.resolve_dir().to_string_lossy().into_owned(),
        })
        .collect()
}

/// 规范化并校验单条相对路径。
///
/// 返回使用 `/` 分隔、无首尾斜杠的安全相对路径；拒绝绝对路径、盘符、`.`、`..`、
/// 控制字符、Windows 非法字符与设备保留名。
pub fn normalize_and_validate_relative_path(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(localized(
            "sync.extra_paths.empty",
            "自定义同步路径不能为空",
            "Custom sync path cannot be empty",
        ));
    }

    if trimmed.chars().any(char::is_control) {
        return Err(localized(
            "sync.extra_paths.control_char",
            format!("自定义同步路径包含非法控制字符: {trimmed}"),
            format!("Custom sync path contains control characters: {trimmed}"),
        ));
    }

    let unified = trimmed.replace('\\', "/");
    if unified.starts_with('/')
        || unified.starts_with('~')
        || has_windows_drive_prefix(&unified)
        || Path::new(trimmed).is_absolute()
    {
        return Err(localized(
            "sync.extra_paths.must_be_relative",
            format!("仅允许配置应用根目录下的相对路径: {trimmed}"),
            format!("Only relative paths under the app root directory are allowed: {trimmed}"),
        ));
    }

    let stripped = unified.trim_end_matches('/');
    if stripped.is_empty() {
        return Err(localized(
            "sync.extra_paths.empty",
            "自定义同步路径不能为空",
            "Custom sync path cannot be empty",
        ));
    }

    let mut segments = Vec::new();
    for segment in stripped.split('/') {
        validate_path_segment(segment, trimmed)?;
        segments.push(segment);
    }

    Ok(segments.join("/"))
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn validate_path_segment(segment: &str, full_raw: &str) -> Result<(), AppError> {
    if segment.is_empty() {
        return Err(localized(
            "sync.extra_paths.empty_segment",
            format!("自定义同步路径包含空路径段: {full_raw}"),
            format!("Custom sync path contains an empty segment: {full_raw}"),
        ));
    }
    if segment == "." || segment == ".." {
        return Err(localized(
            "sync.extra_paths.traversal",
            format!("自定义同步路径不允许包含 '.' 或 '..': {full_raw}"),
            format!("Custom sync path cannot contain '.' or '..': {full_raw}"),
        ));
    }
    if segment.ends_with(' ') || segment.ends_with('.') {
        return Err(localized(
            "sync.extra_paths.trailing_dot_or_space",
            format!("路径段不能以空格或句点结尾: {full_raw}"),
            format!("Path segment cannot end with a space or dot: {full_raw}"),
        ));
    }
    if segment
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err(localized(
            "sync.extra_paths.invalid_char",
            format!("自定义同步路径包含非法字符: {full_raw}"),
            format!("Custom sync path contains invalid characters: {full_raw}"),
        ));
    }
    let stem = segment.split('.').next().unwrap_or(segment);
    if WINDOWS_RESERVED_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return Err(localized(
            "sync.extra_paths.reserved_name",
            format!("自定义同步路径包含 Windows 保留名称: {full_raw}"),
            format!("Custom sync path contains a Windows reserved name: {full_raw}"),
        ));
    }
    Ok(())
}

/// 规范化并校验整个自定义同步路径列表。
///
/// 拒绝超过数量上限、同一根目录下重复路径（忽略大小写）以及互为父子嵌套的路径。
pub fn normalize_and_validate_extra_paths(
    entries: Vec<SyncExtraPathEntry>,
) -> Result<Vec<SyncExtraPathEntry>, AppError> {
    if entries.len() > MAX_SYNC_EXTRA_PATHS {
        return Err(localized(
            "sync.extra_paths.too_many",
            format!(
                "自定义同步路径数量过多（{}），上限为 {MAX_SYNC_EXTRA_PATHS} 条",
                entries.len()
            ),
            format!(
                "Too many custom sync paths ({}), maximum is {MAX_SYNC_EXTRA_PATHS}",
                entries.len()
            ),
        ));
    }

    let mut normalized = Vec::with_capacity(entries.len());
    let mut by_root: HashMap<SyncExtraRoot, Vec<(String, String)>> = HashMap::new();

    for entry in entries {
        let norm_path = normalize_and_validate_relative_path(&entry.path)?;
        let lower_path = norm_path.to_ascii_lowercase();
        let existing = by_root.entry(entry.root).or_default();

        for (prev_orig, prev_lower) in existing.iter() {
            if *prev_lower == lower_path {
                return Err(localized(
                    "sync.extra_paths.duplicate",
                    format!(
                        "存在重复的自定义同步路径: {} / {norm_path}",
                        entry.root.as_str()
                    ),
                    format!(
                        "Duplicate custom sync path: {} / {norm_path}",
                        entry.root.as_str()
                    ),
                ));
            }
            if is_nested_path(prev_lower, &lower_path) {
                return Err(localized(
                    "sync.extra_paths.nested",
                    format!(
                        "自定义同步路径存在父子嵌套冲突（{} / {prev_orig} 与 {norm_path}）",
                        entry.root.as_str()
                    ),
                    format!(
                        "Nested custom sync paths conflict ({} / {prev_orig} and {norm_path})",
                        entry.root.as_str()
                    ),
                ));
            }
        }

        existing.push((norm_path.clone(), lower_path));
        normalized.push(SyncExtraPathEntry {
            root: entry.root,
            path: norm_path,
            enabled: entry.enabled,
        });
    }

    Ok(normalized)
}

fn is_nested_path(a: &str, b: &str) -> bool {
    a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
}

// ─── 打包（extra.zip） ───────────────────────────────────────

/// 将已启用的自定义同步路径打包为确定性 `extra.zip`。
///
/// 返回 `Ok(true)` 表示归档中写入了至少一个文件或目录条目；
/// 返回 `Ok(false)` 表示没有任何实际存在的启用条目，调用方不应产出空的 `extra.zip`。
pub(crate) fn zip_extra_paths(
    entries: &[SyncExtraPathEntry],
    dest_path: &Path,
) -> Result<bool, AppError> {
    let ssot_dir = SkillService::get_ssot_dir().ok();
    zip_extra_paths_with_roots(
        entries,
        dest_path,
        |root| root.resolve_dir(),
        ssot_dir.as_deref(),
    )
}

fn zip_extra_paths_with_roots(
    entries: &[SyncExtraPathEntry],
    dest_path: &Path,
    mut resolve_root: impl FnMut(SyncExtraRoot) -> PathBuf,
    skills_ssot_dir: Option<&Path>,
) -> Result<bool, AppError> {
    let mut enabled: Vec<&SyncExtraPathEntry> = entries.iter().filter(|e| e.enabled).collect();
    if enabled.is_empty() {
        return Ok(false);
    }
    enabled.sort_by(|a, b| a.root.cmp(&b.root).then_with(|| a.path.cmp(&b.path)));

    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;
    }

    let file = fs::File::create(dest_path).map_err(|e| AppError::io(dest_path, e))?;
    let mut writer = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(DateTime::default());

    let canonical_ssot = skills_ssot_dir.map(canonical_or_normalized_path);
    let mut state = ZipBudgetState {
        entry_count: 0,
        total_bytes: 0,
    };

    for entry in enabled {
        let root_dir = resolve_root(entry.root);
        if !root_dir.exists() {
            continue;
        }
        let target = join_relative_path(&root_dir, &entry.path);
        if fs::symlink_metadata(&target).is_err() {
            continue;
        }
        if has_symlink_in_relative_chain(&root_dir, &entry.path) {
            log::warn!(
                "[Sync] Skipping extra path containing symlink: {} / {}",
                entry.root.as_str(),
                entry.path
            );
            continue;
        }

        let canonical_root = canonical_or_normalized_path(&root_dir);
        let canonical_target = canonical_or_normalized_path(&target);
        if !canonical_target.starts_with(&canonical_root) {
            log::warn!(
                "[Sync] Skipping extra path escaping root: {} / {}",
                entry.root.as_str(),
                entry.path
            );
            continue;
        }
        if canonical_ssot
            .as_deref()
            .is_some_and(|ssot| paths_overlap(&canonical_target, ssot))
        {
            log::warn!(
                "[Sync] Skipping extra path overlapping Skills SSOT: {} / {}",
                entry.root.as_str(),
                entry.path
            );
            continue;
        }

        let archive_prefix = format!(
            "{EXTRA_ARCHIVE_PREFIX}/{}/{}",
            entry.root.as_str(),
            entry.path
        );
        let metadata = fs::symlink_metadata(&target).map_err(|e| AppError::io(&target, e))?;
        if metadata.file_type().is_symlink() {
            log::warn!(
                "[Sync] Skipping symlink extra path: {} / {}",
                entry.root.as_str(),
                entry.path
            );
            continue;
        }

        if metadata.is_dir() {
            let mut visited = HashSet::new();
            mark_visited_dir(&canonical_target, &mut visited)?;
            state.record_entry()?;
            writer
                .add_directory(format!("{archive_prefix}/"), options)
                .map_err(|e| {
                    zip_write_error(
                        "写入 extra.zip 目录失败",
                        "Failed to write extra.zip directory entry",
                        e,
                    )
                })?;
            zip_extra_dir_recursive(
                &canonical_root,
                &canonical_target,
                &archive_prefix,
                &mut writer,
                options,
                &mut visited,
                &mut state,
            )?;
        } else if metadata.is_file() {
            write_regular_file_to_zip(&target, &archive_prefix, &mut writer, options, &mut state)?;
        }
    }

    writer
        .finish()
        .map_err(|e| zip_write_error("写入 extra.zip 失败", "Failed to write extra.zip", e))?;

    Ok(state.entry_count > 0)
}

struct ZipBudgetState {
    entry_count: usize,
    total_bytes: u64,
}

impl ZipBudgetState {
    fn record_entry(&mut self) -> Result<(), AppError> {
        self.entry_count += 1;
        if self.entry_count > MAX_EXTRA_ARCHIVE_ENTRIES {
            return Err(localized(
                "sync.extra_zip.too_many_entries",
                format!("自定义同步文件条目数超过上限（{MAX_EXTRA_ARCHIVE_ENTRIES}）"),
                format!("Custom sync archive exceeds entry limit ({MAX_EXTRA_ARCHIVE_ENTRIES})"),
            ));
        }
        Ok(())
    }

    fn record_bytes(&mut self, added: u64) -> Result<(), AppError> {
        self.total_bytes = self.total_bytes.saturating_add(added);
        if self.total_bytes > MAX_SYNC_ARTIFACT_BYTES {
            let max_mb = MAX_SYNC_ARTIFACT_BYTES / 1024 / 1024;
            return Err(localized(
                "sync.extra_zip.too_large",
                format!("自定义同步内容总大小超过上限（{max_mb} MB）"),
                format!("Custom sync archive exceeds size limit ({max_mb} MB)"),
            ));
        }
        Ok(())
    }
}

fn zip_extra_dir_recursive(
    canonical_root: &Path,
    current_dir: &Path,
    archive_prefix: &str,
    writer: &mut zip::ZipWriter<fs::File>,
    options: SimpleFileOptions,
    visited: &mut HashSet<PathBuf>,
    state: &mut ZipBudgetState,
) -> Result<(), AppError> {
    let mut entries: Vec<_> = fs::read_dir(current_dir)
        .map_err(|e| AppError::io(current_dir, e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| AppError::io(current_dir, e))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let file_type = match fs::symlink_metadata(&path) {
            Ok(meta) => meta.file_type(),
            Err(err) => {
                log::warn!(
                    "[Sync] Skipping unreadable extra entry {}: {err}",
                    path.display()
                );
                continue;
            }
        };

        // 跳过所有符号链接（含 Windows junction），防止越界打包或目录环。
        if file_type.is_symlink() {
            log::warn!(
                "[Sync] Skipping symlink in extra sync path: {}",
                path.display()
            );
            continue;
        }

        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            log::warn!(
                "[Sync] Skipping non-UTF-8 entry in extra sync path: {}",
                path.display()
            );
            continue;
        };
        let entry_archive_path = format!("{archive_prefix}/{name_str}");

        if file_type.is_dir() {
            let canonical_child = canonical_or_normalized_path(&path);
            if !canonical_child.starts_with(canonical_root) {
                log::warn!(
                    "[Sync] Skipping directory escaping root in extra sync path: {}",
                    path.display()
                );
                continue;
            }
            if !mark_visited_dir(&canonical_child, visited)? {
                continue;
            }
            state.record_entry()?;
            writer
                .add_directory(format!("{entry_archive_path}/"), options)
                .map_err(|e| {
                    zip_write_error(
                        "写入 extra.zip 目录失败",
                        "Failed to write extra.zip directory entry",
                        e,
                    )
                })?;
            zip_extra_dir_recursive(
                canonical_root,
                &canonical_child,
                &entry_archive_path,
                writer,
                options,
                visited,
                state,
            )?;
        } else if file_type.is_file() {
            write_regular_file_to_zip(&path, &entry_archive_path, writer, options, state)?;
        }
    }

    Ok(())
}

fn write_regular_file_to_zip(
    path: &Path,
    archive_name: &str,
    writer: &mut zip::ZipWriter<fs::File>,
    options: SimpleFileOptions,
    state: &mut ZipBudgetState,
) -> Result<(), AppError> {
    state.record_entry()?;

    let file_options = regular_file_zip_options(path, options)?;
    writer.start_file(archive_name, file_options).map_err(|e| {
        zip_write_error(
            "写入 extra.zip 文件头失败",
            "Failed to start extra.zip file entry",
            e,
        )
    })?;

    let mut file = fs::File::open(path).map_err(|e| AppError::io(path, e))?;
    let mut buffer = [0u8; 32 * 1024];
    loop {
        let n = file.read(&mut buffer).map_err(|e| AppError::io(path, e))?;
        if n == 0 {
            break;
        }
        state.record_bytes(n as u64)?;
        writer.write_all(&buffer[..n]).map_err(|e| {
            zip_write_error(
                "写入 extra.zip 文件内容失败",
                "Failed to write extra.zip file content",
                e,
            )
        })?;
    }
    Ok(())
}

fn zip_write_error(zh: &str, en: &str, err: impl std::fmt::Display) -> AppError {
    localized(
        "sync.extra_zip.write_failed",
        format!("{zh}: {err}"),
        format!("{en}: {err}"),
    )
}

// ─── 解压到临时 staging 与事务式还原 ──────────────────────────

/// 校验并解压完毕的 `extra.zip` 临时暂存目录。
pub(crate) struct StagedExtraArchive {
    _temp_dir: TempDir,
    extracted_dir: PathBuf,
}

impl StagedExtraArchive {
    fn entry_source(&self, root: SyncExtraRoot, rel_path: &str) -> PathBuf {
        let root_base = self
            .extracted_dir
            .join(EXTRA_ARCHIVE_PREFIX)
            .join(root.as_str());
        join_relative_path(&root_base, rel_path)
    }
}

/// 在接触本机任何目标文件之前，将 `extra.zip` 完整校验并解压到临时目录。
pub(crate) fn extract_extra_zip_to_staging(raw: &[u8]) -> Result<StagedExtraArchive, AppError> {
    let tmp = tempdir().map_err(|e| {
        io_context_localized(
            "sync.extra_zip.extract_tmpdir_failed",
            "创建自定义同步路径解压临时目录失败",
            "Failed to create temporary directory for extra sync archive extraction",
            e,
        )
    })?;
    let zip_path = tmp.path().join(REMOTE_EXTRA_ZIP);
    fs::write(&zip_path, raw).map_err(|e| AppError::io(&zip_path, e))?;

    let file = fs::File::open(&zip_path).map_err(|e| AppError::io(&zip_path, e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| {
        localized(
            "sync.extra_zip.parse_failed",
            format!("解析 extra.zip 失败: {e}"),
            format!("Failed to parse extra.zip: {e}"),
        )
    })?;

    if archive.len() > MAX_EXTRA_ARCHIVE_ENTRIES {
        return Err(localized(
            "sync.extra_zip.too_many_entries",
            format!(
                "extra.zip 条目数过多（{}），上限 {MAX_EXTRA_ARCHIVE_ENTRIES}",
                archive.len()
            ),
            format!(
                "extra.zip has too many entries ({}), limit is {MAX_EXTRA_ARCHIVE_ENTRIES}",
                archive.len()
            ),
        ));
    }

    let extracted_dir = tmp.path().join("extracted");
    fs::create_dir_all(&extracted_dir).map_err(|e| AppError::io(&extracted_dir, e))?;

    let mut total_bytes: u64 = 0;
    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx).map_err(|e| {
            localized(
                "sync.extra_zip.entry_read_failed",
                format!("读取 extra.zip 条目失败: {e}"),
                format!("Failed to read extra.zip entry: {e}"),
            )
        })?;
        if entry.is_symlink() {
            return Err(localized(
                "sync.extra_zip.symlink_forbidden",
                format!("extra.zip 包含不允许的符号链接条目: {}", entry.name()),
                format!(
                    "extra.zip contains a forbidden symlink entry: {}",
                    entry.name()
                ),
            ));
        }
        let Some(safe_name) = entry.enclosed_name() else {
            return Err(localized(
                "sync.extra_zip.unsafe_path",
                format!("extra.zip 包含非法越界路径: {}", entry.name()),
                format!("extra.zip contains an unsafe path: {}", entry.name()),
            ));
        };
        validate_archive_entry_path(&safe_name)?;

        let out_path = extracted_dir.join(&safe_name);
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| AppError::io(&out_path, e))?;
            continue;
        }

        #[cfg(unix)]
        let restored_mode = entry
            .unix_mode()
            .map(sanitize_regular_file_unix_mode)
            .unwrap_or(0o644);

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;
        }

        #[cfg(unix)]
        let mut out = {
            use std::os::unix::fs::OpenOptionsExt;
            if out_path.is_file() {
                fs::remove_file(&out_path).map_err(|e| AppError::io(&out_path, e))?;
            }
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(restored_mode)
                .open(&out_path)
                .map_err(|e| AppError::io(&out_path, e))?
        };
        #[cfg(not(unix))]
        let mut out = fs::File::create(&out_path).map_err(|e| AppError::io(&out_path, e))?;

        copy_with_total_limit(
            &mut entry,
            &mut out,
            &mut total_bytes,
            MAX_SYNC_ARTIFACT_BYTES,
            &out_path,
        )?;
    }

    Ok(StagedExtraArchive {
        _temp_dir: tmp,
        extracted_dir,
    })
}

fn validate_archive_entry_path(path: &Path) -> Result<(), AppError> {
    let mut components = path.components();
    let Some(Component::Normal(prefix)) = components.next() else {
        return Err(localized(
            "sync.extra_zip.invalid_namespace",
            format!("extra.zip 条目缺少有效命名空间: {}", path.display()),
            format!(
                "extra.zip entry missing namespace prefix: {}",
                path.display()
            ),
        ));
    };
    if prefix != EXTRA_ARCHIVE_PREFIX {
        return Err(localized(
            "sync.extra_zip.invalid_namespace",
            format!(
                "extra.zip 条目不在 {EXTRA_ARCHIVE_PREFIX}/ 命名空间内: {}",
                path.display()
            ),
            format!(
                "extra.zip entry is outside {EXTRA_ARCHIVE_PREFIX}/ namespace: {}",
                path.display()
            ),
        ));
    }

    let Some(Component::Normal(root_seg)) = components.next() else {
        return Err(localized(
            "sync.extra_zip.invalid_root",
            format!("extra.zip 条目缺少根目录标识: {}", path.display()),
            format!(
                "extra.zip entry missing root identifier: {}",
                path.display()
            ),
        ));
    };
    let root_str = root_seg.to_string_lossy();
    if SyncExtraRoot::from_str_id(&root_str).is_none() {
        return Err(localized(
            "sync.extra_zip.unknown_root",
            format!("extra.zip 包含未知根目录标识: {root_str}"),
            format!("extra.zip contains unknown root identifier: {root_str}"),
        ));
    }

    let mut has_rel = false;
    for comp in components {
        match comp {
            Component::Normal(seg) => {
                let seg_str = seg.to_string_lossy();
                validate_path_segment(&seg_str, &path.to_string_lossy())?;
                has_rel = true;
            }
            _ => {
                return Err(localized(
                    "sync.extra_zip.unsafe_path",
                    format!("extra.zip 包含非法路径段: {}", path.display()),
                    format!(
                        "extra.zip contains an unsafe path segment: {}",
                        path.display()
                    ),
                ));
            }
        }
    }

    if !has_rel {
        return Err(localized(
            "sync.extra_zip.missing_target",
            format!("extra.zip 条目缺少目标相对路径: {}", path.display()),
            format!(
                "extra.zip entry missing target relative path: {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

struct AppliedTargetBackup {
    target: PathBuf,
    transaction_dir: PathBuf,
    previous_path: PathBuf,
    had_live: bool,
    created_parents: Vec<PathBuf>,
}

/// 保存一次 `extra.zip` 还原中全部已替换目标的旧副本，用于后续 DB 提交失败时整体回滚。
///
/// 只有显式调用 [`commit`](Self::commit) 后才会删除旧副本；若未 commit，即使发生错误也
/// 绝不悄悄删除原始数据。
pub(crate) struct ExtraPathsBackup {
    targets: Vec<AppliedTargetBackup>,
}

impl ExtraPathsBackup {
    /// 整个快照（含数据库）提交成功后，清理本次还原产生的临时备份目录。
    pub(crate) fn commit(mut self) {
        for item in self.targets.drain(..) {
            if let Err(err) = fs::remove_dir_all(&item.transaction_dir) {
                log::warn!(
                    "[Sync] Extra paths restore cleanup failed at {}: {err}",
                    item.transaction_dir.display()
                );
            }
        }
    }

    /// 逆序回滚所有已替换的自定义同步目标。
    pub(crate) fn rollback(mut self) -> Result<(), AppError> {
        let mut errors = Vec::new();

        for item in self.targets.drain(..).rev() {
            if let Err(err) = rollback_single_target(&item) {
                errors.push(err.to_string());
            } else if let Err(err) = fs::remove_dir_all(&item.transaction_dir) {
                log::warn!(
                    "[Sync] Extra paths rollback cleanup failed at {}: {err}",
                    item.transaction_dir.display()
                );
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(localized(
                "sync.extra_paths.rollback_failed",
                format!("回滚自定义同步路径失败: {}", errors.join("; ")),
                format!(
                    "Failed to roll back custom sync paths: {}",
                    errors.join("; ")
                ),
            ))
        }
    }
}

fn rollback_single_target(item: &AppliedTargetBackup) -> Result<(), AppError> {
    let displaced = item.transaction_dir.join("rolled-back-new");
    if fs::symlink_metadata(&item.target).is_ok() {
        fs::rename(&item.target, &displaced).map_err(|e| {
            io_context_localized(
                "sync.extra_paths.rollback_remove_failed",
                format!("回滚时移出新文件失败: {}", item.target.display()),
                format!(
                    "Failed to displace restored path during rollback: {}",
                    item.target.display()
                ),
                e,
            )
        })?;
    }

    if item.had_live {
        if let Err(err) = fs::rename(&item.previous_path, &item.target) {
            return Err(localized(
                "sync.extra_paths.rollback_restore_failed",
                format!(
                    "恢复原路径 {} 失败: {err}；原始副本保留在 {}",
                    item.target.display(),
                    item.previous_path.display()
                ),
                format!(
                    "Failed to restore {}: {err}; original copy retained at {}",
                    item.target.display(),
                    item.previous_path.display()
                ),
            ));
        }
    } else {
        for dir in item.created_parents.iter().rev() {
            let _ = fs::remove_dir(dir);
        }
    }

    Ok(())
}

/// 按已校验的路径列表将暂存归档原子还原到本地应用目录。
///
/// 仅还原 `enabled == true` 且归档中实际存在的项；未启用或归档中不存在的项保持本机原状。
/// 任一项失败会立即逆序回滚前面所有已替换项。
pub(crate) fn apply_staged_extra_paths(
    staged: &StagedExtraArchive,
    entries: &[SyncExtraPathEntry],
) -> Result<ExtraPathsBackup, AppError> {
    let ssot_dir = SkillService::get_ssot_dir().ok();
    apply_staged_extra_paths_with_roots(
        staged,
        entries,
        |root| root.resolve_dir(),
        ssot_dir.as_deref(),
    )
}

fn apply_staged_extra_paths_with_roots(
    staged: &StagedExtraArchive,
    entries: &[SyncExtraPathEntry],
    mut resolve_root: impl FnMut(SyncExtraRoot) -> PathBuf,
    skills_ssot_dir: Option<&Path>,
) -> Result<ExtraPathsBackup, AppError> {
    let canonical_ssot = skills_ssot_dir.map(canonical_or_normalized_path);
    let mut backup = ExtraPathsBackup {
        targets: Vec::new(),
    };

    for entry in entries.iter().filter(|e| e.enabled) {
        let source = staged.entry_source(entry.root, &entry.path);
        if fs::symlink_metadata(&source).is_err() {
            continue;
        }

        let root_dir = resolve_root(entry.root);
        let target = join_relative_path(&root_dir, &entry.path);

        if has_symlink_in_relative_chain(&root_dir, &entry.path) {
            let err = localized(
                "sync.extra_paths.target_symlink",
                format!(
                    "目标路径或其父目录包含符号链接，已拒绝覆盖: {} / {}",
                    entry.root.as_str(),
                    entry.path
                ),
                format!(
                    "Refusing to overwrite symlinked target or parent: {} / {}",
                    entry.root.as_str(),
                    entry.path
                ),
            );
            return Err(rollback_and_wrap_error(backup, err));
        }

        if let Some(ssot) = canonical_ssot.as_deref() {
            let canonical_target = canonical_or_normalized_path(&target);
            if paths_overlap(&canonical_target, ssot) {
                log::warn!(
                    "[Sync] Skipping restore of extra path overlapping Skills SSOT: {} / {}",
                    entry.root.as_str(),
                    entry.path
                );
                continue;
            }
        }

        match replace_single_target(&source, &target) {
            Ok(applied) => backup.targets.push(applied),
            Err(err) => return Err(rollback_and_wrap_error(backup, err)),
        }
    }

    Ok(backup)
}

fn rollback_and_wrap_error(backup: ExtraPathsBackup, cause: AppError) -> AppError {
    if backup.targets.is_empty() {
        return cause;
    }
    if let Err(rollback_err) = backup.rollback() {
        return localized(
            "sync.extra_paths.apply_and_rollback_failed",
            format!("还原自定义同步路径失败: {cause}; 回滚也失败: {rollback_err}"),
            format!(
                "Failed to restore custom sync paths: {cause}; rollback also failed: {rollback_err}"
            ),
        );
    }
    cause
}

fn replace_single_target(source: &Path, target: &Path) -> Result<AppliedTargetBackup, AppError> {
    let parent = target.parent().ok_or_else(|| {
        AppError::io(
            target,
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Extra sync target has no parent directory",
            ),
        )
    })?;
    let created_parents = create_missing_parents(parent)?;

    let transaction = Builder::new()
        .prefix(".extra-restore-")
        .tempdir_in(parent)
        .map_err(|e| AppError::io(parent, e))?;
    let staged_new = transaction.path().join("new");
    let previous_path = transaction.path().join("previous");

    let source_meta = fs::symlink_metadata(source).map_err(|e| AppError::io(source, e))?;
    if source_meta.is_dir() {
        copy_dir_preserving_files(source, &staged_new)?;
    } else {
        fs::copy(source, &staged_new).map_err(|e| AppError::io(&staged_new, e))?;
        #[cfg(unix)]
        {
            fs::set_permissions(&staged_new, source_meta.permissions())
                .map_err(|e| AppError::io(&staged_new, e))?;
        }
    }

    // 首次 rename 前关闭 TempDir 自动删除，确保即使意外中止也不会丢失原文件副本。
    let transaction_dir = transaction.keep();
    let had_live = fs::symlink_metadata(target).is_ok();

    if had_live {
        if is_link(target) {
            let _ = fs::remove_dir_all(&transaction_dir);
            return Err(localized(
                "sync.extra_paths.target_symlink",
                format!("目标路径是符号链接，已拒绝覆盖: {}", target.display()),
                format!(
                    "Target path is a symlink, refusing to overwrite: {}",
                    target.display()
                ),
            ));
        }
        if let Err(error) = fs::rename(target, &previous_path) {
            let _ = fs::remove_dir_all(&transaction_dir);
            return Err(io_context_localized(
                "sync.extra_paths.rename_failed",
                format!("备份现有路径失败（{}）", target.display()),
                format!("Failed to move existing path aside ({})", target.display()),
                error,
            ));
        }
    }

    if let Err(error) = fs::rename(&staged_new, target) {
        let install_err = io_context_localized(
            "sync.extra_paths.rename_failed",
            format!("替换路径失败（{}）", target.display()),
            format!("Failed to replace path ({})", target.display()),
            error,
        );
        if had_live {
            if let Err(rollback_io) = fs::rename(&previous_path, target) {
                return Err(localized(
                    "sync.extra_paths.replace_and_rollback_failed",
                    format!(
                        "替换 {} 失败: {install_err}; 回滚失败: {rollback_io}; 原始副本保留在 {}",
                        target.display(),
                        previous_path.display()
                    ),
                    format!(
                        "Replacing {} failed: {install_err}; rollback failed: {rollback_io}; original copy retained at {}",
                        target.display(),
                        previous_path.display()
                    ),
                ));
            }
        } else {
            for dir in created_parents.iter().rev() {
                let _ = fs::remove_dir(dir);
            }
        }
        let _ = fs::remove_dir_all(&transaction_dir);
        return Err(install_err);
    }

    Ok(AppliedTargetBackup {
        target: target.to_path_buf(),
        transaction_dir,
        previous_path,
        had_live,
        created_parents,
    })
}

fn create_missing_parents(dir: &Path) -> Result<Vec<PathBuf>, AppError> {
    let mut missing = Vec::new();
    let mut cur = dir;
    while !cur.exists() {
        missing.push(cur.to_path_buf());
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
            _ => break,
        }
    }
    missing.reverse();
    for path in &missing {
        fs::create_dir(path).map_err(|e| AppError::io(path, e))?;
    }
    Ok(missing)
}

fn copy_dir_preserving_files(src: &Path, dest: &Path) -> Result<(), AppError> {
    fs::create_dir_all(dest).map_err(|e| AppError::io(dest, e))?;
    for entry in fs::read_dir(src).map_err(|e| AppError::io(src, e))? {
        let entry = entry.map_err(|e| AppError::io(src, e))?;
        let src_path = entry.path();
        let dest_path = dest.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path).map_err(|e| AppError::io(&src_path, e))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            copy_dir_preserving_files(&src_path, &dest_path)?;
        } else {
            fs::copy(&src_path, &dest_path).map_err(|e| AppError::io(&dest_path, e))?;
            #[cfg(unix)]
            {
                fs::set_permissions(&dest_path, meta.permissions())
                    .map_err(|e| AppError::io(&dest_path, e))?;
            }
        }
    }
    Ok(())
}

// ─── 路径与文件辅助函数 ───────────────────────────────────────

fn join_relative_path(root: &Path, rel: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for segment in rel.split('/') {
        if !segment.is_empty() {
            path.push(segment);
        }
    }
    path
}

/// 检查 `root` 之下的每一级相对路径段中是否出现符号链接（含 Windows junction）。
///
/// 不限制 `root` 本身（用户可能把整个 `~/.claude` 软链到其他磁盘），只禁止在根内部逃逸。
fn has_symlink_in_relative_chain(root: &Path, rel: &str) -> bool {
    let mut cur = root.to_path_buf();
    for segment in rel.split('/') {
        if segment.is_empty() {
            continue;
        }
        cur.push(segment);
        if is_link(&cur) {
            return true;
        }
    }
    false
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn canonical_or_normalized_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut remaining = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        if let Some(name) = cur.file_name() {
            remaining.push(name.to_os_string());
        }
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
            _ => return path.to_path_buf(),
        }
    }
    let mut base = fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for part in remaining.into_iter().rev() {
        base.push(part);
    }
    base
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn mark_visited_dir(path: &Path, visited: &mut HashSet<PathBuf>) -> Result<bool, AppError> {
    let canonical = fs::canonicalize(path).map_err(|e| AppError::io(path, e))?;
    Ok(visited.insert(canonical))
}

#[cfg(any(unix, test))]
fn sanitize_regular_file_unix_mode(raw_mode: u32) -> u32 {
    let perms = raw_mode & 0o777;
    if perms == 0 {
        0o644
    } else if perms & 0o111 != 0 {
        (perms | 0o700) & 0o777
    } else {
        (perms | 0o600) & 0o666
    }
}

#[cfg(unix)]
fn regular_file_zip_options(
    path: &Path,
    options: SimpleFileOptions,
) -> Result<SimpleFileOptions, AppError> {
    use std::os::unix::fs::PermissionsExt;
    let raw_mode = fs::metadata(path)
        .map_err(|e| AppError::io(path, e))?
        .permissions()
        .mode();
    Ok(options.unix_permissions(sanitize_regular_file_unix_mode(raw_mode)))
}

#[cfg(not(unix))]
fn regular_file_zip_options(
    _path: &Path,
    options: SimpleFileOptions,
) -> Result<SimpleFileOptions, AppError> {
    Ok(options)
}

fn copy_with_total_limit<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    total_bytes: &mut u64,
    max_total_bytes: u64,
    out_path: &Path,
) -> Result<u64, AppError> {
    let mut buffer = [0u8; 16 * 1024];
    let mut written = 0u64;
    loop {
        let n = reader
            .read(&mut buffer)
            .map_err(|e| AppError::io(out_path, e))?;
        if n == 0 {
            break;
        }
        if total_bytes.saturating_add(n as u64) > max_total_bytes {
            let max_mb = max_total_bytes / 1024 / 1024;
            return Err(localized(
                "sync.extra_zip.too_large",
                format!("extra.zip 解压后体积超过上限（{max_mb} MB）"),
                format!("extra.zip extracted size exceeds limit ({max_mb} MB)"),
            ));
        }
        writer
            .write_all(&buffer[..n])
            .map_err(|e| AppError::io(out_path, e))?;
        *total_bytes += n as u64;
        written += n as u64;
    }
    Ok(written)
}

// ─── 单元测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(root: SyncExtraRoot, path: &str, enabled: bool) -> SyncExtraPathEntry {
        SyncExtraPathEntry {
            root,
            path: path.to_string(),
            enabled,
        }
    }

    #[test]
    fn normalize_accepts_valid_relative_paths() {
        assert_eq!(
            normalize_and_validate_relative_path("hooks").unwrap(),
            "hooks"
        );
        assert_eq!(
            normalize_and_validate_relative_path(r"hooks\guard.sh").unwrap(),
            "hooks/guard.sh"
        );
        assert_eq!(
            normalize_and_validate_relative_path("  plugins/my-plugin/  ").unwrap(),
            "plugins/my-plugin"
        );
        assert_eq!(
            normalize_and_validate_relative_path(".mcp.json").unwrap(),
            ".mcp.json"
        );
    }

    #[test]
    fn normalize_rejects_unsafe_paths() {
        for bad in [
            "",
            "   ",
            "/",
            "/etc/passwd",
            r"\Windows\System32",
            "C:/Users/test",
            "~/.claude/hooks",
            "../secret",
            "hooks/../settings.json",
            "./hooks",
            "hooks//guard.sh",
            "hooks/bad\0name",
            "hooks/bad:name",
            "hooks/CON.txt",
            "hooks/nul",
            "hooks/trailing.",
            "hooks /guard.sh",
            "hooks/trailing /",
        ] {
            assert!(
                normalize_and_validate_relative_path(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn validate_list_rejects_duplicates_and_nested_within_same_root() {
        let same_name_diff_root = normalize_and_validate_extra_paths(vec![
            entry(SyncExtraRoot::Claude, "hooks", true),
            entry(SyncExtraRoot::Qoder, "hooks", true),
            entry(SyncExtraRoot::Codebuddy, "statusline.exe", true),
        ])
        .unwrap();
        assert_eq!(same_name_diff_root.len(), 3);

        assert!(normalize_and_validate_extra_paths(vec![
            entry(SyncExtraRoot::Claude, "Hooks", true),
            entry(SyncExtraRoot::Claude, "hooks", false),
        ])
        .is_err());

        assert!(normalize_and_validate_extra_paths(vec![
            entry(SyncExtraRoot::Claude, "hooks", true),
            entry(SyncExtraRoot::Claude, "hooks/guard.sh", true),
        ])
        .is_err());

        let too_many: Vec<_> = (0..=MAX_SYNC_EXTRA_PATHS)
            .map(|i| entry(SyncExtraRoot::Claude, &format!("item-{i}"), true))
            .collect();
        assert!(normalize_and_validate_extra_paths(too_many).is_err());
    }

    #[test]
    fn zip_and_restore_multi_root_preserves_dotfiles_and_rolls_back() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();

        let src_claude = src_tmp.path().join("claude");
        let src_agy_cli = src_tmp.path().join("agy_cli");
        let src_agy_cfg = src_tmp.path().join("agy_config");
        let src_codebuddy = src_tmp.path().join("codebuddy");
        let src_qoder = src_tmp.path().join("qoder");

        fs::create_dir_all(src_claude.join("plugins/demo/.claude-plugin")).unwrap();
        fs::write(
            src_claude.join("plugins/demo/.claude-plugin/plugin.json"),
            r#"{"name":"demo"}"#,
        )
        .unwrap();
        fs::create_dir_all(&src_agy_cli).unwrap();
        fs::write(src_agy_cli.join("statusline.exe"), b"MZ-agy").unwrap();
        fs::create_dir_all(&src_agy_cfg).unwrap();
        fs::write(src_agy_cfg.join("hooks.json"), r#"{"hooks":[]}"#).unwrap();
        fs::create_dir_all(&src_codebuddy).unwrap();
        fs::write(src_codebuddy.join("statusline.sh"), "#!/bin/sh\necho ok\n").unwrap();
        fs::create_dir_all(src_qoder.join("rules")).unwrap();
        fs::write(src_qoder.join("rules/style.md"), "# style").unwrap();

        let entries = vec![
            entry(SyncExtraRoot::Claude, "plugins", true),
            entry(SyncExtraRoot::AgyCli, "statusline.exe", true),
            entry(SyncExtraRoot::AgyConfig, "hooks.json", true),
            entry(SyncExtraRoot::Codebuddy, "statusline.sh", true),
            entry(SyncExtraRoot::Qoder, "rules", true),
            entry(SyncExtraRoot::Qoder, "missing-file.txt", true),
        ];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        let has_content = zip_extra_paths_with_roots(
            &entries,
            &zip_path,
            |root| match root {
                SyncExtraRoot::Claude => src_claude.clone(),
                SyncExtraRoot::AgyCli => src_agy_cli.clone(),
                SyncExtraRoot::AgyConfig => src_agy_cfg.clone(),
                SyncExtraRoot::Codebuddy => src_codebuddy.clone(),
                SyncExtraRoot::Qoder => src_qoder.clone(),
            },
            None,
        )
        .unwrap();
        assert!(has_content);

        // 在目标端预置旧文件和本机独有文件，验证覆盖与回滚
        let dst_claude = dst_tmp.path().join("claude");
        let dst_agy_cli = dst_tmp.path().join("agy_cli");
        let dst_agy_cfg = dst_tmp.path().join("agy_config");
        let dst_codebuddy = dst_tmp.path().join("codebuddy");
        let dst_qoder = dst_tmp.path().join("qoder");
        fs::create_dir_all(&dst_agy_cli).unwrap();
        fs::write(dst_agy_cli.join("statusline.exe"), b"OLD-BIN").unwrap();
        fs::write(dst_agy_cli.join("local-only.txt"), "keep me").unwrap();

        let raw = fs::read(&zip_path).unwrap();
        let staged = extract_extra_zip_to_staging(&raw).unwrap();
        let backup = apply_staged_extra_paths_with_roots(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Claude => dst_claude.clone(),
                SyncExtraRoot::AgyCli => dst_agy_cli.clone(),
                SyncExtraRoot::AgyConfig => dst_agy_cfg.clone(),
                SyncExtraRoot::Codebuddy => dst_codebuddy.clone(),
                SyncExtraRoot::Qoder => dst_qoder.clone(),
            },
            None,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(dst_claude.join("plugins/demo/.claude-plugin/plugin.json")).unwrap(),
            r#"{"name":"demo"}"#
        );
        assert_eq!(
            fs::read(dst_agy_cli.join("statusline.exe")).unwrap(),
            b"MZ-agy"
        );
        assert_eq!(
            fs::read_to_string(dst_agy_cfg.join("hooks.json")).unwrap(),
            r#"{"hooks":[]}"#
        );
        assert_eq!(
            fs::read_to_string(dst_codebuddy.join("statusline.sh")).unwrap(),
            "#!/bin/sh\necho ok\n"
        );
        assert_eq!(
            fs::read_to_string(dst_qoder.join("rules/style.md")).unwrap(),
            "# style"
        );
        assert_eq!(
            fs::read_to_string(dst_agy_cli.join("local-only.txt")).unwrap(),
            "keep me"
        );

        // 模拟后续 DB 导入失败，触发回滚
        backup.rollback().unwrap();
        assert_eq!(
            fs::read(dst_agy_cli.join("statusline.exe")).unwrap(),
            b"OLD-BIN"
        );
        assert!(!dst_claude.join("plugins").exists());
        assert!(!dst_qoder.join("rules").exists());
        assert_eq!(
            fs::read_to_string(dst_agy_cli.join("local-only.txt")).unwrap(),
            "keep me"
        );
    }

    #[test]
    fn zip_returns_false_when_no_enabled_targets_exist() {
        let tmp = tempdir().unwrap();
        let zip_path = tmp.path().join(REMOTE_EXTRA_ZIP);
        let has_content = zip_extra_paths_with_roots(
            &[entry(SyncExtraRoot::Claude, "nonexistent", true)],
            &zip_path,
            |_| tmp.path().join("claude"),
            None,
        )
        .unwrap();
        assert!(!has_content);
    }

    #[test]
    fn extract_rejects_entries_outside_extra_namespace_or_unknown_root() {
        for bad_name in [
            "hooks/guard.sh",
            "_extra/unknown_root/hooks",
            "_extra/claude",
            "_extra/claude/../escape.txt",
        ] {
            let mut buf = std::io::Cursor::new(Vec::new());
            {
                let mut writer = zip::ZipWriter::new(&mut buf);
                writer
                    .start_file(bad_name, SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(b"boom").unwrap();
                writer.finish().unwrap();
            }
            assert!(
                extract_extra_zip_to_staging(&buf.into_inner()).is_err(),
                "expected rejection for zip entry {bad_name}"
            );
        }
    }

    #[test]
    fn database_roundtrips_and_clears_sync_extra_paths() {
        let db = crate::database::Database::memory().unwrap();
        assert!(db.get_sync_extra_paths().unwrap().is_empty());

        let saved = db
            .set_sync_extra_paths(vec![
                entry(SyncExtraRoot::Claude, r"hooks\guard.sh", true),
                entry(SyncExtraRoot::Qoder, "statusline.exe", false),
            ])
            .unwrap();
        assert_eq!(saved[0].path, "hooks/guard.sh");
        assert_eq!(db.get_sync_extra_paths().unwrap(), saved);

        let cleared = db.set_sync_extra_paths(Vec::new()).unwrap();
        assert!(cleared.is_empty());
        assert!(db.get_sync_extra_paths().unwrap().is_empty());
    }
}
