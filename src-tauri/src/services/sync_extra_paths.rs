//! 自定义云同步路径的校验、打包（`extra.zip`）与事务式还原。
//!
//! 覆盖全部受支持应用的配置根目录，仅允许在受控根目录下同步相对路径，复用与
//! `skills.zip` 相同的体积/条目上限与「同文件系统 staging → 原子 rename → 失败逆序回滚」语义。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tempfile::{tempdir, Builder, TempDir};
use toml_edit::{
    Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, TableLike, Value as TomlValue,
};
use zip::write::SimpleFileOptions;
use zip::DateTime;

use crate::app_config::AppType;
use crate::error::AppError;
use crate::jsonc_document::JsoncDocument;
use crate::live::floor;
use crate::live::patch::json as patch_json;
use crate::live::patch::toml as patch_toml;
use crate::services::skill::SkillService;
use crate::services::sync_protocol::{
    io_context_localized, localized, MAX_SYNC_ARTIFACT_BYTES, REMOTE_EXTRA_ZIP,
};

/// 最多允许配置的自定义同步路径条数。
pub const MAX_SYNC_EXTRA_PATHS: usize = 128;

/// `extra.zip` 内统一顶层命名空间，便于区分与校验归档条目。
pub(crate) const EXTRA_ARCHIVE_PREFIX: &str = "_extra";

/// 与 `skills.zip` 保持一致的归档条目数上限。
const MAX_EXTRA_ARCHIVE_ENTRIES: usize = 30_000;

/// 浏览单个目录时返回给前端的最大条目数，防止超大目录卡顿。
const MAX_BROWSE_ENTRIES: usize = 500;

/// 浏览单个目录时从文件系统读取的条目上限（留足排序余量同时限制内存）。
const MAX_BROWSE_SCAN_ENTRIES: usize = 2_000;

/// 单个 JSON 文件最多允许配置的字段筛选路径条数。
const MAX_JSON_FILTER_PATHS: usize = 256;

/// JSON 字段筛选路径的最大嵌套层数。
const MAX_JSON_FILTER_DEPTH: usize = 16;

/// 检查 JSON 字段树时允许读取的最大文件体积（2 MB）。
const MAX_JSON_INSPECT_BYTES: u64 = 2 * 1024 * 1024;

/// 检查 JSON 字段树时返回的最大节点总数。
const MAX_JSON_INSPECT_NODES: usize = 1_000;

/// JSON 字段字符串预览的最大字符数。
const MAX_JSON_PREVIEW_CHARS: usize = 48;

/// Windows 上正在执行的映像或瞬时句柄占用在 `rename` 时常见的错误码。
#[cfg(any(windows, test))]
const WINDOWS_ERROR_ACCESS_DENIED: i32 = 5;
#[cfg(any(windows, test))]
const WINDOWS_ERROR_SHARING_VIOLATION: i32 = 32;

/// 针对 Windows 周期性短命进程（如状态栏工具）或杀软瞬时占用的 `rename` 退避序列（总计 1.5s）。
#[cfg(windows)]
const WINDOWS_RENAME_RETRY_DELAYS_MS: &[u64] = &[100, 200, 300, 400, 500];

/// Windows 设备保留名（不区分大小写，且忽略扩展名）。
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn default_enabled() -> bool {
    true
}

/// 协调自定义同步路径数据库列表、本机生效开关与 `extra-stash` 暂存目录的一致性。
///
/// 锁顺序：`sync_mutex` -> `skill_state_lock` -> `extra_paths_state_lock` -> `Database.conn` / `settings_store`。
fn extra_paths_state_lock() -> &'static RwLock<()> {
    static LOCK: OnceLock<RwLock<()>> = OnceLock::new();
    LOCK.get_or_init(|| RwLock::new(()))
}

pub(crate) fn extra_paths_state_read_guard() -> RwLockReadGuard<'static, ()> {
    extra_paths_state_lock().read().unwrap_or_else(|poisoned| {
        log::warn!("Extra paths state read lock was poisoned; recovering protected state");
        poisoned.into_inner()
    })
}

pub(crate) fn extra_paths_state_write_guard() -> RwLockWriteGuard<'static, ()> {
    extra_paths_state_lock().write().unwrap_or_else(|poisoned| {
        log::warn!("Extra paths state write lock was poisoned; recovering protected state");
        poisoned.into_inner()
    })
}

pub(crate) fn get_extra_stash_base_dir() -> PathBuf {
    crate::config::get_app_config_dir().join("extra-stash")
}

fn stash_entry_path(stash_base_dir: &Path, root: SyncExtraRoot, norm_path: &str) -> PathBuf {
    join_relative_path(&stash_base_dir.join(root.as_str()), norm_path)
}

fn is_entry_locally_disabled(
    disabled_map: &BTreeMap<String, Vec<String>>,
    root: SyncExtraRoot,
    norm_path: &str,
) -> bool {
    disabled_map
        .get(root.as_str())
        .is_some_and(|paths| paths.iter().any(|p| p.eq_ignore_ascii_case(norm_path)))
}

fn cleanup_empty_stash_ancestors(stash_base_dir: &Path, leaf: &Path) {
    let mut cur = leaf.parent();
    while let Some(dir) = cur {
        if paths_equal(dir, stash_base_dir) || !path_is_within_root(dir, stash_base_dir) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
    let _ = fs::remove_dir(stash_base_dir);
}

/// 受支持的自定义同步根目录（覆盖全部应用及多目录/双版本）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncExtraRoot {
    /// Claude Code 配置目录（默认 `~/.claude`）
    Claude,
    /// Claude Desktop 配置库目录（默认 `.../Claude-3p/configLibrary`）
    ClaudeDesktop,
    /// Codex 配置目录（默认 `~/.codex`）
    Codex,
    /// Gemini CLI 配置目录（默认 `~/.gemini`）
    Gemini,
    /// Grok Build 配置目录（默认 `~/.grok`）
    Grokbuild,
    /// Grok Build Desktop 配置目录（默认 `~/.cursor`）
    GrokbuildDesktop,
    /// OpenCode 配置目录（默认 `~/.config/opencode`）
    Opencode,
    /// OpenClaw 配置目录（默认 `~/.openclaw`）
    Openclaw,
    /// Hermes 配置目录（默认 `~/.hermes` / `%LOCALAPPDATA%\hermes`）
    Hermes,
    /// Pi 配置目录（默认 `~/.pi/agent`）
    Pi,
    /// MiniMax Code 配置目录（默认 `~/.minimax`）
    Mcode,
    /// Kimi Code 配置目录（默认 `~/.kimi-code`）
    Kimi,
    /// DeepSeek Harness 配置目录（默认 `~/.dsh`）
    Dsh,
    /// Antigravity CLI 数据目录（默认 `~/.gemini/antigravity-cli`）
    AgyCli,
    /// Antigravity 共享配置目录（默认 `~/.gemini/config`）
    AgyConfig,
    /// Antigravity 桌面端数据目录（默认 `~/.gemini/antigravity`）
    AgyDesktop,
    /// Oh My Pi 配置目录（默认 `~/.omp/agent`）
    Omp,
    /// Copilot CLI 配置目录（默认 `~/.copilot`）
    Copilot,
    /// WorkBuddy 国内版配置目录（默认 `~/.workbuddy`）
    Workbuddy,
    /// WorkBuddy AI 国际版配置目录（默认 `~/.workbuddy-ai`）
    WorkbuddyAi,
    /// WorkBuddy Code 配置目录（默认 `~/.codebuddy`）
    Codebuddy,
    /// ZCode 配置目录（默认 `~/.zcode`）
    Zcode,
    /// Qoder CLI 国际版配置目录（默认 `~/.qoder`）
    Qoder,
    /// Qoder CLI 国内版配置目录（默认 `~/.qoder-cn`）
    QoderCn,
    /// Step Code 配置目录（默认 `~/.stepcode`）
    Stepcode,
}

impl SyncExtraRoot {
    /// 全部受支持的自定义同步根目录，顺序与 `AppType::ALL` 一致。
    pub const ALL: [SyncExtraRoot; 25] = [
        SyncExtraRoot::Claude,
        SyncExtraRoot::ClaudeDesktop,
        SyncExtraRoot::Codex,
        SyncExtraRoot::Gemini,
        SyncExtraRoot::Grokbuild,
        SyncExtraRoot::GrokbuildDesktop,
        SyncExtraRoot::Opencode,
        SyncExtraRoot::Openclaw,
        SyncExtraRoot::Hermes,
        SyncExtraRoot::Pi,
        SyncExtraRoot::Mcode,
        SyncExtraRoot::Kimi,
        SyncExtraRoot::Dsh,
        SyncExtraRoot::AgyCli,
        SyncExtraRoot::AgyConfig,
        SyncExtraRoot::AgyDesktop,
        SyncExtraRoot::Omp,
        SyncExtraRoot::Copilot,
        SyncExtraRoot::Workbuddy,
        SyncExtraRoot::WorkbuddyAi,
        SyncExtraRoot::Codebuddy,
        SyncExtraRoot::Zcode,
        SyncExtraRoot::Qoder,
        SyncExtraRoot::QoderCn,
        SyncExtraRoot::Stepcode,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::ClaudeDesktop => "claude_desktop",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Grokbuild => "grokbuild",
            Self::GrokbuildDesktop => "grokbuild_desktop",
            Self::Opencode => "opencode",
            Self::Openclaw => "openclaw",
            Self::Hermes => "hermes",
            Self::Pi => "pi",
            Self::Mcode => "mcode",
            Self::Kimi => "kimi",
            Self::Dsh => "dsh",
            Self::AgyCli => "agy_cli",
            Self::AgyConfig => "agy_config",
            Self::AgyDesktop => "agy_desktop",
            Self::Omp => "omp",
            Self::Copilot => "copilot",
            Self::Workbuddy => "workbuddy",
            Self::WorkbuddyAi => "workbuddy_ai",
            Self::Codebuddy => "codebuddy",
            Self::Zcode => "zcode",
            Self::Qoder => "qoder",
            Self::QoderCn => "qoder_cn",
            Self::Stepcode => "stepcode",
        }
    }

    pub fn from_str_id(value: &str) -> Option<Self> {
        match value {
            "claude" => Some(Self::Claude),
            "claude_desktop" => Some(Self::ClaudeDesktop),
            "codex" => Some(Self::Codex),
            "gemini" => Some(Self::Gemini),
            "grokbuild" => Some(Self::Grokbuild),
            "grokbuild_desktop" => Some(Self::GrokbuildDesktop),
            "opencode" => Some(Self::Opencode),
            "openclaw" => Some(Self::Openclaw),
            "hermes" => Some(Self::Hermes),
            "pi" => Some(Self::Pi),
            "mcode" => Some(Self::Mcode),
            "kimi" => Some(Self::Kimi),
            "dsh" => Some(Self::Dsh),
            "agy_cli" => Some(Self::AgyCli),
            "agy_config" => Some(Self::AgyConfig),
            "agy_desktop" => Some(Self::AgyDesktop),
            "omp" => Some(Self::Omp),
            "copilot" => Some(Self::Copilot),
            "workbuddy" => Some(Self::Workbuddy),
            "workbuddy_ai" => Some(Self::WorkbuddyAi),
            "codebuddy" => Some(Self::Codebuddy),
            "zcode" => Some(Self::Zcode),
            "qoder" => Some(Self::Qoder),
            "qoder_cn" => Some(Self::QoderCn),
            "stepcode" => Some(Self::Stepcode),
            _ => None,
        }
    }

    /// 返回当前自定义同步根目录对应的应用类型。
    pub const fn app_type(self) -> AppType {
        match self {
            Self::Claude => AppType::Claude,
            Self::ClaudeDesktop => AppType::ClaudeDesktop,
            Self::Codex => AppType::Codex,
            Self::Gemini => AppType::Gemini,
            Self::Grokbuild | Self::GrokbuildDesktop => AppType::GrokBuild,
            Self::Opencode => AppType::OpenCode,
            Self::Openclaw => AppType::OpenClaw,
            Self::Hermes => AppType::Hermes,
            Self::Pi => AppType::Pi,
            Self::Mcode => AppType::Mcode,
            Self::Kimi => AppType::Kimi,
            Self::Dsh => AppType::Dsh,
            Self::AgyCli | Self::AgyConfig | Self::AgyDesktop => AppType::Agy,
            Self::Omp => AppType::Omp,
            Self::Copilot => AppType::Copilot,
            Self::Workbuddy | Self::WorkbuddyAi => AppType::WorkBuddy,
            Self::Codebuddy => AppType::Codebuddy,
            Self::Zcode => AppType::ZCode,
            Self::Qoder | Self::QoderCn => AppType::Qoder,
            Self::Stepcode => AppType::StepCode,
        }
    }

    pub fn resolve_dir(self) -> Result<PathBuf, AppError> {
        match self {
            Self::Claude => Ok(crate::config::get_claude_config_dir()),
            Self::ClaudeDesktop => crate::claude_desktop_config::get_config_library_path(),
            Self::Codex => Ok(crate::codex_config::get_codex_config_dir()),
            Self::Gemini => Ok(crate::gemini_config::get_gemini_dir()),
            Self::Grokbuild => Ok(crate::grok_config::get_grok_config_dir()),
            Self::GrokbuildDesktop => Ok(crate::grok_desktop::cursor_dot_dir()),
            Self::Opencode => Ok(crate::opencode_config::get_opencode_dir()),
            Self::Openclaw => Ok(crate::openclaw_config::get_openclaw_dir()),
            Self::Hermes => Ok(crate::hermes_config::get_hermes_dir()),
            Self::Pi => crate::pi_config::get_pi_agent_dir(),
            Self::Mcode => Ok(crate::mcode_config::data_dir()),
            Self::Kimi => Ok(crate::kimi_config::data_dir()),
            Self::Dsh => Ok(crate::dsh_config::data_dir()),
            Self::AgyCli => Ok(crate::agy_config::agy_dir()),
            Self::AgyConfig => Ok(crate::agy_config::customizations_dir()),
            Self::AgyDesktop => Ok(crate::agy_config::desktop_dir()),
            Self::Omp => crate::omp_config::get_omp_agent_dir(),
            Self::Copilot => Ok(crate::copilot_config::copilot_dir()),
            Self::Workbuddy => Ok(crate::workbuddy_config::data_dir_for(
                crate::workbuddy_config::WorkBuddyEdition::Cn,
            )),
            Self::WorkbuddyAi => Ok(crate::workbuddy_config::data_dir_for(
                crate::workbuddy_config::WorkBuddyEdition::Global,
            )),
            Self::Codebuddy => Ok(crate::codebuddy_config::data_dir()),
            Self::Zcode => Ok(crate::zcode_config::get_zcode_dir()),
            Self::Qoder => Ok(crate::qoder_config::data_dir(
                crate::qoder_config::QoderEdition::Global,
            )),
            Self::QoderCn => Ok(crate::qoder_config::data_dir(
                crate::qoder_config::QoderEdition::Cn,
            )),
            Self::Stepcode => crate::stepcode_config::get_stepcode_config_root(),
        }
    }
}

/// JSON 字段筛选模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncExtraJsonFilterMode {
    /// 排除指定路径，其余非托管字段全部同步。
    Exclude,
    /// 仅同步指定路径中的非托管字段，其余字段保留本地。
    Include,
}

/// 单个 JSON 文件的字段级同步筛选规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncExtraJsonFilter {
    pub mode: SyncExtraJsonFilterMode,
    /// 从 JSON 根对象出发的键路径段数组列表（例如 `["env", "API_TIMEOUT_MS"]`）。
    pub paths: Vec<Vec<String>>,
}

/// 单条自定义同步路径配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncExtraPathEntry {
    pub root: SyncExtraRoot,
    pub path: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_filter: Option<SyncExtraJsonFilter>,
}

/// JSON 字段树节点的值类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncExtraJsonValueKind {
    Object,
    Array,
    String,
    Number,
    Boolean,
    Null,
}

/// 检视单个 JSON 文件时返回的字段树节点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncExtraJsonFieldNode {
    pub key: String,
    pub path: Vec<String>,
    pub value_kind: SyncExtraJsonValueKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    pub managed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<SyncExtraJsonFieldNode>,
}

/// 支持字段级同步筛选的结构化配置文件格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncExtraConfigFormat {
    Json,
    Jsonc,
    Toml,
    Dotenv,
    Yaml,
}

impl SyncExtraConfigFormat {
    pub const fn supports_nested(self) -> bool {
        matches!(self, Self::Json | Self::Jsonc | Self::Toml)
    }
}

/// 检视单个结构化配置文件的字段树结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncExtraJsonInspectResult {
    pub root: SyncExtraRoot,
    pub path: String,
    pub resolved_path: String,
    pub format: SyncExtraConfigFormat,
    pub supports_nested: bool,
    pub exists: bool,
    pub has_managed_fields: bool,
    pub truncated: bool,
    pub nodes: Vec<SyncExtraJsonFieldNode>,
}

/// 返回给前端展示的根目录信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncExtraRootInfo {
    pub id: SyncExtraRoot,
    pub resolved_dir: String,
}

/// 列出全部受支持的根目录及其当前本机解析路径。
///
/// 单个应用若因平台限制或无效环境变量无法解析，仅记日志并返回空路径，避免阻断其他应用展示。
pub fn list_sync_extra_roots() -> Vec<SyncExtraRootInfo> {
    SyncExtraRoot::ALL
        .iter()
        .map(|root| {
            let resolved_dir = match root.resolve_dir() {
                Ok(path) => path.to_string_lossy().into_owned(),
                Err(err) => {
                    log::warn!(
                        "[Sync] Failed to resolve custom sync root {}: {err}",
                        root.as_str()
                    );
                    String::new()
                }
            };
            SyncExtraRootInfo {
                id: *root,
                resolved_dir,
            }
        })
        .collect()
}

/// 浏览自定义同步根目录时的条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncExtraBrowseEntryKind {
    Dir,
    File,
    Symlink,
}

/// 浏览自定义同步根目录时条目不可勾选的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncExtraBrowseDisabledReason {
    Symlink,
    InvalidName,
    SkillsSsot,
    ContainsSkills,
}

/// 浏览自定义同步根目录时，条目与 CC Switch 内置同步机制重叠的提示类型（仅提示，仍允许按需勾选）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncExtraBrowseManagedHint {
    Prompts,
    Mcp,
    UserFieldsOnly,
    BuiltinConfig,
}

/// 浏览自定义同步根目录单层内容时的单条目录项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncExtraBrowseEntry {
    pub name: String,
    pub relative_path: String,
    pub kind: SyncExtraBrowseEntryKind,
    pub size_bytes: Option<u64>,
    pub selectable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<SyncExtraBrowseDisabledReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed_hint: Option<SyncExtraBrowseManagedHint>,
}

/// 浏览自定义同步根目录单层内容的返回结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncExtraBrowseResult {
    pub root: SyncExtraRoot,
    pub resolved_root_dir: String,
    pub current_dir: String,
    pub exists: bool,
    pub truncated: bool,
    pub entries: Vec<SyncExtraBrowseEntry>,
}

#[derive(Debug, Default)]
struct ManagedFileHints {
    prompts: Vec<PathBuf>,
    mcp: Vec<PathBuf>,
    user_fields_only: Vec<PathBuf>,
    builtin_config: Vec<PathBuf>,
}

impl ManagedFileHints {
    fn normalized(&self) -> Self {
        Self {
            prompts: self
                .prompts
                .iter()
                .map(|p| canonical_or_normalized_path(p))
                .collect(),
            mcp: self
                .mcp
                .iter()
                .map(|p| canonical_or_normalized_path(p))
                .collect(),
            user_fields_only: self
                .user_fields_only
                .iter()
                .map(|p| canonical_or_normalized_path(p))
                .collect(),
            builtin_config: self
                .builtin_config
                .iter()
                .map(|p| canonical_or_normalized_path(p))
                .collect(),
        }
    }

    fn classify(&self, canonical_entry: &Path) -> Option<SyncExtraBrowseManagedHint> {
        if self.prompts.iter().any(|p| paths_equal(canonical_entry, p)) {
            Some(SyncExtraBrowseManagedHint::Prompts)
        } else if self.mcp.iter().any(|p| paths_equal(canonical_entry, p)) {
            Some(SyncExtraBrowseManagedHint::Mcp)
        } else if self
            .user_fields_only
            .iter()
            .any(|p| paths_equal(canonical_entry, p))
        {
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        } else if self
            .builtin_config
            .iter()
            .any(|p| paths_equal(canonical_entry, p))
        {
            Some(SyncExtraBrowseManagedHint::BuiltinConfig)
        } else {
            None
        }
    }
}

/// 受 CC Switch 原生配置/MCP 同步管理的客户端配置文件类型。
///
/// 上传打包时自动剥离 CC Switch 托管的供应商、代理与 MCP 字段，仅同步用户级配置
/// （如 `hooks`、普通环境变量、`permissions`、`statusLine` 等）；还原下载时以分域合并方式
/// 写回，确保本机供应商凭据、代理接管契约与原生 MCP 配置不被覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedConfigKind {
    ClaudeSettingsJson,
    CodexConfigToml,
    GeminiSettingsJson,
    GeminiDotenv,
    GrokConfigToml,
    AgyConfigJson,
    QoderSettingsJson,
    OpenCodeConfigJson,
    OpenCodeConfigJsonc,
    OpenClawConfigJson5,
    ZCodeCliConfigJson,
    McpServersJson,
    McpServersJsonc,
    KimiConfigToml,
    StepCodeConfigToml,
    StepCodeModelsJson,
    HermesConfigYaml,
    MCodeConfigYaml,
    OmpModelsYaml,
}

#[derive(Debug, Clone)]
struct ManagedConfigRule {
    path: PathBuf,
    kind: ManagedConfigKind,
}

fn collect_managed_config_rules() -> Vec<ManagedConfigRule> {
    let mut rules = vec![
        ManagedConfigRule {
            path: crate::config::get_claude_settings_path(),
            kind: ManagedConfigKind::ClaudeSettingsJson,
        },
        ManagedConfigRule {
            path: crate::codex_config::get_codex_config_path(),
            kind: ManagedConfigKind::CodexConfigToml,
        },
        ManagedConfigRule {
            path: crate::gemini_config::get_gemini_settings_path(),
            kind: ManagedConfigKind::GeminiSettingsJson,
        },
        ManagedConfigRule {
            path: crate::gemini_config::get_gemini_env_path(),
            kind: ManagedConfigKind::GeminiDotenv,
        },
        ManagedConfigRule {
            path: crate::grok_config::get_grok_config_path(),
            kind: ManagedConfigKind::GrokConfigToml,
        },
        ManagedConfigRule {
            path: crate::agy_config::gateway_config_path(),
            kind: ManagedConfigKind::AgyConfigJson,
        },
        ManagedConfigRule {
            path: crate::qoder_config::data_dir(crate::qoder_config::QoderEdition::Global)
                .join("settings.json"),
            kind: ManagedConfigKind::QoderSettingsJson,
        },
        ManagedConfigRule {
            path: crate::qoder_config::data_dir(crate::qoder_config::QoderEdition::Cn)
                .join("settings.json"),
            kind: ManagedConfigKind::QoderSettingsJson,
        },
        ManagedConfigRule {
            path: crate::opencode_config::get_opencode_dir().join("opencode.json"),
            kind: ManagedConfigKind::OpenCodeConfigJson,
        },
        ManagedConfigRule {
            path: crate::opencode_config::get_opencode_dir().join("opencode.jsonc"),
            kind: ManagedConfigKind::OpenCodeConfigJsonc,
        },
        ManagedConfigRule {
            path: crate::openclaw_config::get_openclaw_config_path(),
            kind: ManagedConfigKind::OpenClawConfigJson5,
        },
        ManagedConfigRule {
            path: crate::zcode_config::get_zcode_cli_config_path(),
            kind: ManagedConfigKind::ZCodeCliConfigJson,
        },
        ManagedConfigRule {
            path: crate::agy_config::customizations_dir().join("mcp_config.json"),
            kind: ManagedConfigKind::McpServersJson,
        },
        ManagedConfigRule {
            path: crate::codebuddy_config::data_dir().join(".mcp.json"),
            kind: ManagedConfigKind::McpServersJson,
        },
        ManagedConfigRule {
            path: crate::codebuddy_config::data_dir().join("mcp.json"),
            kind: ManagedConfigKind::McpServersJson,
        },
        ManagedConfigRule {
            path: crate::copilot_config::mcp_config_path(),
            kind: ManagedConfigKind::McpServersJson,
        },
        ManagedConfigRule {
            path: crate::kimi_config::data_dir().join("mcp.json"),
            kind: ManagedConfigKind::McpServersJson,
        },
        ManagedConfigRule {
            path: crate::mcode_config::data_dir().join("mcp.json"),
            kind: ManagedConfigKind::McpServersJson,
        },
        ManagedConfigRule {
            path: crate::config::get_claude_mcp_path(),
            kind: ManagedConfigKind::McpServersJson,
        },
        ManagedConfigRule {
            path: crate::grok_desktop::cursor_mcp_path(),
            kind: ManagedConfigKind::McpServersJsonc,
        },
        ManagedConfigRule {
            path: crate::kimi_config::config_path(),
            kind: ManagedConfigKind::KimiConfigToml,
        },
        ManagedConfigRule {
            path: crate::hermes_config::get_hermes_config_path(),
            kind: ManagedConfigKind::HermesConfigYaml,
        },
        ManagedConfigRule {
            path: crate::mcode_config::config_path(),
            kind: ManagedConfigKind::MCodeConfigYaml,
        },
    ];
    for edition in crate::workbuddy_config::WorkBuddyEdition::ALL {
        rules.push(ManagedConfigRule {
            path: crate::workbuddy_config::data_dir_for(edition).join("mcp.json"),
            kind: ManagedConfigKind::McpServersJson,
        });
    }
    if let Ok(path) = crate::omp_config::get_omp_mcp_path() {
        rules.push(ManagedConfigRule {
            path,
            kind: ManagedConfigKind::McpServersJson,
        });
    }
    if let Ok(dir) = crate::omp_config::get_omp_agent_dir() {
        rules.push(ManagedConfigRule {
            path: dir.join("models.yml"),
            kind: ManagedConfigKind::OmpModelsYaml,
        });
        rules.push(ManagedConfigRule {
            path: dir.join("models.yaml"),
            kind: ManagedConfigKind::OmpModelsYaml,
        });
    }
    if let Ok(dir) = crate::pi_config::get_pi_agent_dir() {
        rules.push(ManagedConfigRule {
            path: dir.join("mcp.json"),
            kind: ManagedConfigKind::McpServersJson,
        });
    }
    if let Ok(path) = crate::stepcode_config::get_stepcode_config_path() {
        rules.push(ManagedConfigRule {
            path,
            kind: ManagedConfigKind::StepCodeConfigToml,
        });
    }
    if let Ok(path) = crate::stepcode_config::get_stepcode_models_path() {
        rules.push(ManagedConfigRule {
            path,
            kind: ManagedConfigKind::StepCodeModelsJson,
        });
    }
    rules
}

fn normalize_managed_config_rules(rules: &[ManagedConfigRule]) -> Vec<ManagedConfigRule> {
    rules
        .iter()
        .map(|rule| ManagedConfigRule {
            path: canonical_or_normalized_path(&rule.path),
            kind: rule.kind,
        })
        .collect()
}

fn find_managed_config_kind(
    canonical_path: &Path,
    rules: &[ManagedConfigRule],
) -> Option<ManagedConfigKind> {
    rules
        .iter()
        .find(|rule| paths_equal(canonical_path, &rule.path))
        .map(|rule| rule.kind)
}

/// 收集全部由 CC Switch Skills 同步管理的目录（SSOT 目录 + 各应用 `skills/` 投影目录）。
fn collect_managed_skills_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push_unique = |path: PathBuf| {
        let normalized = canonical_or_normalized_path(&path);
        if !dirs
            .iter()
            .any(|existing| paths_equal(existing, &normalized))
        {
            dirs.push(normalized);
        }
    };

    if let Ok(ssot) = SkillService::get_ssot_dir() {
        push_unique(ssot);
    }
    for app in &AppType::ALL {
        if let Ok(dir) = SkillService::get_app_skills_dir(app) {
            push_unique(dir);
        }
    }
    // `SkillService::get_app_skills_dir` 对 Qoder / WorkBuddy 只返回当前选中版本，这里把双版本一并纳入。
    push_unique(
        crate::qoder_config::data_dir(crate::qoder_config::QoderEdition::Global).join("skills"),
    );
    push_unique(
        crate::qoder_config::data_dir(crate::qoder_config::QoderEdition::Cn).join("skills"),
    );
    for edition in crate::workbuddy_config::WorkBuddyEdition::ALL {
        push_unique(crate::workbuddy_config::data_dir_for(edition).join("skills"));
    }
    dirs
}

/// 收集由 CC Switch Prompts / MCP / Provider 内置同步写入的常见文件，用于在文件浏览弹窗中给出非阻断提示。
fn collect_managed_file_hints() -> ManagedFileHints {
    let mut prompts = Vec::new();
    for app in &AppType::ALL {
        // Pi 的 AGENTS.md 不会由 `PromptService::sync_to_live` 投影，不标为 Prompts 托管。
        if matches!(app, AppType::ClaudeDesktop | AppType::Pi) {
            continue;
        }
        if let Ok(path) = crate::prompt_files::prompt_file_path(app) {
            prompts.push(path);
        }
    }
    prompts.push(
        crate::qoder_config::data_dir(crate::qoder_config::QoderEdition::Global).join("AGENTS.md"),
    );
    prompts.push(
        crate::qoder_config::data_dir(crate::qoder_config::QoderEdition::Cn).join("AGENTS.md"),
    );
    for edition in crate::workbuddy_config::WorkBuddyEdition::ALL {
        prompts
            .push(crate::services::workbuddy_account::user_data_dir_for(edition).join("MEMORY.md"));
        prompts.push(crate::workbuddy_config::data_dir_for(edition).join("MEMORY.md"));
    }

    let mut mcp = vec![
        crate::agy_config::customizations_dir().join("mcp_config.json"),
        crate::codebuddy_config::data_dir().join(".mcp.json"),
        crate::codebuddy_config::data_dir().join("mcp.json"),
        crate::copilot_config::mcp_config_path(),
        crate::grok_desktop::cursor_mcp_path(),
        crate::kimi_config::data_dir().join("mcp.json"),
        crate::mcode_config::data_dir().join("mcp.json"),
        crate::zcode_config::get_zcode_cli_config_path(),
        crate::config::get_claude_mcp_path(),
    ];
    for edition in crate::workbuddy_config::WorkBuddyEdition::ALL {
        mcp.push(crate::workbuddy_config::data_dir_for(edition).join("mcp.json"));
    }
    if let Ok(path) = crate::omp_config::get_omp_mcp_path() {
        mcp.push(path);
    }
    if let Ok(dir) = crate::pi_config::get_pi_agent_dir() {
        mcp.push(dir.join("mcp.json"));
    }

    let user_fields_only: Vec<PathBuf> = collect_managed_config_rules()
        .into_iter()
        .map(|rule| rule.path)
        .collect();

    let mut builtin_config = vec![
        crate::codex_config::get_codex_auth_path(),
        crate::copilot_config::settings_path(),
        crate::copilot_config::providers_path(),
        crate::grok_desktop::grok_build_desktop_byok_path(),
        crate::grok_desktop::grok_build_desktop_dir().join("cc-switch-byok-state.json"),
        crate::grok_desktop::grok_build_desktop_dir().join("cc-switch-byok-backup.json"),
        crate::zcode_config::get_zcode_provider_config_path(),
    ];
    if let Ok(path) = crate::stepcode_config::get_stepcode_auth_path() {
        builtin_config.push(path);
    }
    if let Ok(path) = crate::stepcode_config::get_stepcode_login_state_path() {
        builtin_config.push(path);
    }
    for edition in crate::workbuddy_config::WorkBuddyEdition::ALL {
        builtin_config.push(crate::workbuddy_config::data_dir_for(edition).join("models.json"));
    }
    builtin_config.extend(crate::dsh_config::read_paths());

    ManagedFileHints {
        prompts,
        mcp,
        user_fields_only,
        builtin_config,
    }
}

/// 按需浏览指定自定义同步根目录（或其子目录）的单层文件与文件夹。
///
/// 严格限制在所选根目录内，不跟随目录内符号链接；标注不可同步项（符号链接、
/// 不合法文件名、CC Switch 托管的 Skills 目录）与内置同步提示项（Prompts / MCP / 配置）。
pub fn list_sync_extra_root_entries(
    root: SyncExtraRoot,
    subdir: Option<&str>,
) -> Result<SyncExtraBrowseResult, AppError> {
    let managed_skills_dirs = collect_managed_skills_dirs();
    let managed_hints = collect_managed_file_hints();
    list_sync_extra_root_entries_with_root(
        root,
        subdir,
        |r| r.resolve_dir(),
        &managed_skills_dirs,
        &managed_hints,
    )
}

fn list_sync_extra_root_entries_with_root(
    root: SyncExtraRoot,
    subdir: Option<&str>,
    mut resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    managed_skills_dirs: &[PathBuf],
    managed_hints: &ManagedFileHints,
) -> Result<SyncExtraBrowseResult, AppError> {
    let root_dir = resolve_root(root).map_err(|err| resolve_root_dir_error(root, err))?;
    let resolved_root_dir = root_dir.to_string_lossy().into_owned();

    let current_dir = match subdir {
        None | Some("") => String::new(),
        Some(raw) => {
            if raw.trim() != raw {
                return Err(localized(
                    "sync.extra_paths.invalid_browse_dir",
                    format!("不支持浏览首尾含空白字符的目录: {raw}"),
                    format!("Cannot browse directory with leading or trailing whitespace: {raw}"),
                ));
            }
            normalize_and_validate_relative_path(raw)?
        }
    };

    // 根目录本身允许是符号链接（例如把整个配置目录软链到其他磁盘），因此用 fs::metadata。
    let root_meta = match fs::metadata(&root_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SyncExtraBrowseResult {
                root,
                resolved_root_dir,
                current_dir,
                exists: false,
                truncated: false,
                entries: Vec::new(),
            });
        }
        Err(err) => return Err(AppError::io(&root_dir, err)),
    };
    if !root_meta.is_dir() {
        return Err(localized(
            "sync.extra_paths.not_a_directory",
            format!("目标路径不是目录: {}", root_dir.display()),
            format!("Target path is not a directory: {}", root_dir.display()),
        ));
    }

    let target_dir = if current_dir.is_empty() {
        root_dir.clone()
    } else {
        if has_symlink_in_relative_chain(&root_dir, &current_dir) {
            return Err(localized(
                "sync.extra_paths.browse_symlink_blocked",
                format!(
                    "无法浏览包含符号链接的目录: {} / {current_dir}",
                    root.as_str()
                ),
                format!(
                    "Cannot browse through a symlinked directory: {} / {current_dir}",
                    root.as_str()
                ),
            ));
        }
        let target = join_relative_path(&root_dir, &current_dir);
        let meta = match fs::symlink_metadata(&target) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SyncExtraBrowseResult {
                    root,
                    resolved_root_dir,
                    current_dir,
                    exists: false,
                    truncated: false,
                    entries: Vec::new(),
                });
            }
            Err(err) => return Err(AppError::io(&target, err)),
        };
        if !meta.is_dir() {
            return Err(localized(
                "sync.extra_paths.not_a_directory",
                format!("目标路径不是目录: {} / {current_dir}", root.as_str()),
                format!(
                    "Target path is not a directory: {} / {current_dir}",
                    root.as_str()
                ),
            ));
        }
        target
    };

    let canonical_root = canonical_or_normalized_path(&root_dir);
    let canonical_target = canonical_or_normalized_path(&target_dir);
    if !path_is_within_root(&canonical_target, &canonical_root) {
        return Err(localized(
            "sync.extra_paths.browse_escape_root",
            format!("目录超出所选根目录范围: {} / {current_dir}", root.as_str()),
            format!(
                "Directory escapes the selected root: {} / {current_dir}",
                root.as_str()
            ),
        ));
    }

    let relevant_skills_dirs: Vec<PathBuf> = managed_skills_dirs
        .iter()
        .map(|dir| canonical_or_normalized_path(dir))
        .filter(|dir| paths_overlap(&canonical_target, dir))
        .collect();
    let normalized_hints = managed_hints.normalized();

    let mut entries = Vec::new();
    let mut truncated = false;
    let mut scanned = 0usize;

    for dir_entry in fs::read_dir(&target_dir).map_err(|e| AppError::io(&target_dir, e))? {
        if scanned >= MAX_BROWSE_SCAN_ENTRIES {
            truncated = true;
            break;
        }
        let dir_entry = match dir_entry {
            Ok(entry) => entry,
            Err(err) => {
                log::warn!(
                    "[Sync] Skipping unreadable entry while browsing {}: {err}",
                    target_dir.display()
                );
                continue;
            }
        };
        let file_name = dir_entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let entry_path = dir_entry.path();
        let meta = match fs::symlink_metadata(&entry_path) {
            Ok(meta) => meta,
            Err(err) => {
                log::warn!(
                    "[Sync] Skipping entry metadata error while browsing {}: {err}",
                    entry_path.display()
                );
                continue;
            }
        };

        let relative_path = if current_dir.is_empty() {
            name.to_string()
        } else {
            format!("{current_dir}/{name}")
        };

        let (kind, size_bytes, mut selectable, mut disabled_reason) =
            if meta.file_type().is_symlink() {
                (
                    SyncExtraBrowseEntryKind::Symlink,
                    None,
                    false,
                    Some(SyncExtraBrowseDisabledReason::Symlink),
                )
            } else if meta.is_dir() {
                (SyncExtraBrowseEntryKind::Dir, None, true, None)
            } else if meta.is_file() {
                (SyncExtraBrowseEntryKind::File, Some(meta.len()), true, None)
            } else {
                continue;
            };

        let mut managed_hint = None;
        if selectable {
            let preserves_exact_path = !name.contains('/')
                && !name.contains('\\')
                && normalize_and_validate_relative_path(&relative_path)
                    .ok()
                    .as_deref()
                    == Some(relative_path.as_str());
            let canonical_entry = canonical_target.join(name);
            if !preserves_exact_path {
                selectable = false;
                disabled_reason = Some(SyncExtraBrowseDisabledReason::InvalidName);
            } else if relevant_skills_dirs
                .iter()
                .any(|skills_dir| path_is_within_root(&canonical_entry, skills_dir))
            {
                selectable = false;
                disabled_reason = Some(SyncExtraBrowseDisabledReason::SkillsSsot);
            } else if relevant_skills_dirs
                .iter()
                .any(|skills_dir| path_strictly_contains(&canonical_entry, skills_dir))
            {
                selectable = false;
                disabled_reason = Some(SyncExtraBrowseDisabledReason::ContainsSkills);
            } else if kind == SyncExtraBrowseEntryKind::File {
                managed_hint = normalized_hints.classify(&canonical_entry);
            }
        }

        scanned += 1;
        entries.push(SyncExtraBrowseEntry {
            name: name.to_string(),
            relative_path,
            kind,
            size_bytes,
            selectable,
            disabled_reason,
            managed_hint,
        });
    }

    entries.sort_by(|a, b| {
        let a_rank = !matches!(a.kind, SyncExtraBrowseEntryKind::Dir);
        let b_rank = !matches!(b.kind, SyncExtraBrowseEntryKind::Dir);
        a_rank
            .cmp(&b_rank)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    if entries.len() > MAX_BROWSE_ENTRIES {
        entries.truncate(MAX_BROWSE_ENTRIES);
        truncated = true;
    }

    Ok(SyncExtraBrowseResult {
        root,
        resolved_root_dir,
        current_dir,
        exists: true,
        truncated,
        entries,
    })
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
        let json_filter = normalize_and_validate_json_filter(&norm_path, entry.json_filter)?;
        normalized.push(SyncExtraPathEntry {
            root: entry.root,
            path: norm_path,
            enabled: entry.enabled,
            json_filter,
        });
    }

    Ok(normalized)
}

fn detect_config_format_from_name(path: &str) -> Option<SyncExtraConfigFormat> {
    let file_name = Path::new(path).file_name()?.to_str()?;
    let lower = file_name.to_ascii_lowercase();
    if lower == ".env" || lower.starts_with(".env.") || lower.ends_with(".env") {
        return Some(SyncExtraConfigFormat::Dotenv);
    }
    match Path::new(&lower).extension().and_then(|ext| ext.to_str()) {
        Some("json") => Some(SyncExtraConfigFormat::Json),
        Some("jsonc") | Some("json5") => Some(SyncExtraConfigFormat::Jsonc),
        Some("toml") => Some(SyncExtraConfigFormat::Toml),
        Some("yaml") | Some("yml") => Some(SyncExtraConfigFormat::Yaml),
        _ => None,
    }
}

fn managed_config_format(kind: ManagedConfigKind) -> SyncExtraConfigFormat {
    match kind {
        ManagedConfigKind::ClaudeSettingsJson
        | ManagedConfigKind::GeminiSettingsJson
        | ManagedConfigKind::AgyConfigJson
        | ManagedConfigKind::ZCodeCliConfigJson
        | ManagedConfigKind::McpServersJson => SyncExtraConfigFormat::Json,
        ManagedConfigKind::QoderSettingsJson
        | ManagedConfigKind::OpenCodeConfigJson
        | ManagedConfigKind::OpenCodeConfigJsonc
        | ManagedConfigKind::OpenClawConfigJson5
        | ManagedConfigKind::McpServersJsonc
        | ManagedConfigKind::StepCodeModelsJson => SyncExtraConfigFormat::Jsonc,
        ManagedConfigKind::CodexConfigToml
        | ManagedConfigKind::GrokConfigToml
        | ManagedConfigKind::KimiConfigToml
        | ManagedConfigKind::StepCodeConfigToml => SyncExtraConfigFormat::Toml,
        ManagedConfigKind::GeminiDotenv => SyncExtraConfigFormat::Dotenv,
        ManagedConfigKind::HermesConfigYaml
        | ManagedConfigKind::MCodeConfigYaml
        | ManagedConfigKind::OmpModelsYaml => SyncExtraConfigFormat::Yaml,
    }
}

fn resolve_config_format(
    path: &Path,
    managed_kind: Option<ManagedConfigKind>,
) -> Option<SyncExtraConfigFormat> {
    if let Some(kind) = managed_kind {
        return Some(managed_config_format(kind));
    }
    path.to_str().and_then(detect_config_format_from_name)
}

fn normalize_and_validate_json_filter(
    norm_path: &str,
    filter: Option<SyncExtraJsonFilter>,
) -> Result<Option<SyncExtraJsonFilter>, AppError> {
    let Some(filter) = filter else {
        return Ok(None);
    };

    let Some(format) = detect_config_format_from_name(norm_path) else {
        return Err(localized(
            "sync.extra_paths.json_filter_non_json",
            format!("该文件类型不支持字段筛选（支持 JSON / JSONC / JSON5 / TOML / YAML / .env）: {norm_path}"),
            format!("Field filtering is only supported for JSON / JSONC / JSON5 / TOML / YAML / .env files: {norm_path}"),
        ));
    };

    if filter.paths.len() > MAX_JSON_FILTER_PATHS {
        return Err(localized(
            "sync.extra_paths.json_filter_too_many",
            format!(
                "字段筛选路径数量过多（{}），上限为 {MAX_JSON_FILTER_PATHS} 条",
                filter.paths.len()
            ),
            format!(
                "Too many field filter paths ({}), maximum is {MAX_JSON_FILTER_PATHS}",
                filter.paths.len()
            ),
        ));
    }

    let mut validated: Vec<Vec<String>> = Vec::with_capacity(filter.paths.len());
    for key_path in filter.paths {
        if key_path.is_empty() {
            return Err(localized(
                "sync.extra_paths.json_filter_empty_path",
                "字段筛选路径不能为空",
                "Field filter path cannot be empty",
            ));
        }
        if !format.supports_nested() && key_path.len() > 1 {
            return Err(localized(
                "sync.extra_paths.json_filter_top_level_only",
                format!("当前文件类型仅支持顶层字段筛选，不支持嵌套路径: {norm_path}"),
                format!("Nested field paths are not supported for this file format: {norm_path}"),
            ));
        }
        if key_path.len() > MAX_JSON_FILTER_DEPTH {
            return Err(localized(
                "sync.extra_paths.json_filter_too_deep",
                format!("字段筛选路径嵌套层级超过上限（{MAX_JSON_FILTER_DEPTH} 层）"),
                format!(
                    "Field filter path exceeds maximum nesting depth ({MAX_JSON_FILTER_DEPTH})"
                ),
            ));
        }
        for segment in &key_path {
            if segment.is_empty() || segment.contains('\0') {
                return Err(localized(
                    "sync.extra_paths.json_filter_invalid_segment",
                    "字段名不能为空或包含空字符",
                    "Field key cannot be empty or contain NUL characters",
                ));
            }
        }
        validated.push(key_path);
    }

    // 排序后前缀一定排在更深子路径之前，单遍去重并折叠被父路径覆盖的子路径。
    validated.sort();
    let mut canonical: Vec<Vec<String>> = Vec::with_capacity(validated.len());
    for key_path in validated {
        let covered_by_prev = canonical
            .last()
            .is_some_and(|prev| prev.len() <= key_path.len() && key_path.starts_with(prev));
        if !covered_by_prev {
            canonical.push(key_path);
        }
    }

    if canonical.is_empty() {
        return match filter.mode {
            SyncExtraJsonFilterMode::Exclude => Ok(None),
            SyncExtraJsonFilterMode::Include => Err(localized(
                "sync.extra_paths.json_filter_empty_include",
                "仅同步模式至少需要选择一个字段",
                "Include mode requires at least one field path",
            )),
        };
    }

    Ok(Some(SyncExtraJsonFilter {
        mode: filter.mode,
        paths: canonical,
    }))
}

/// 检视指定根目录下的单个结构化配置文件，返回脱敏后的字段树供前端勾选筛选。
pub fn inspect_sync_extra_json_fields(
    root: SyncExtraRoot,
    path: &str,
) -> Result<SyncExtraJsonInspectResult, AppError> {
    inspect_sync_extra_json_fields_with_filter(root, path, None)
}

/// 结合当前条目已保存的筛选规则与本机暂存区状态检视结构化配置文件字段树。
pub fn inspect_sync_extra_json_fields_with_filter(
    root: SyncExtraRoot,
    path: &str,
    current_filter: Option<&SyncExtraJsonFilter>,
) -> Result<SyncExtraJsonInspectResult, AppError> {
    let _state_guard = extra_paths_state_read_guard();
    let managed_configs = collect_managed_config_rules();
    let disabled_map = crate::settings::disabled_sync_extra_paths();
    let stash_base = get_extra_stash_base_dir();
    inspect_sync_extra_json_fields_with_local_state(
        root,
        path,
        |r| r.resolve_dir(),
        &managed_configs,
        &disabled_map,
        Some(&stash_base),
        current_filter,
    )
}

#[cfg(test)]
fn inspect_sync_extra_json_fields_with_rules(
    root: SyncExtraRoot,
    raw_path: &str,
    resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    managed_configs: &[ManagedConfigRule],
) -> Result<SyncExtraJsonInspectResult, AppError> {
    inspect_sync_extra_json_fields_with_local_state(
        root,
        raw_path,
        resolve_root,
        managed_configs,
        &BTreeMap::new(),
        None,
        None,
    )
}

fn read_bounded_inspect_file(path: &Path) -> Result<Option<Vec<u8>>, AppError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(AppError::io(path, err)),
    };
    if meta.file_type().is_symlink() {
        return Err(localized(
            "sync.extra_paths.target_symlink",
            format!("目标路径是符号链接，无法读取字段: {}", path.display()),
            format!("Target path is a symlink: {}", path.display()),
        ));
    }
    if meta.is_dir() {
        return Err(json_filter_directory_error(path));
    }
    if meta.len() > MAX_JSON_INSPECT_BYTES {
        let max_mb = MAX_JSON_INSPECT_BYTES / 1024 / 1024;
        return Err(localized(
            "sync.extra_paths.json_inspect_too_large",
            format!("配置文件过大，超过字段检视上限（{max_mb} MB）"),
            format!("Config file is too large to inspect fields (limit {max_mb} MB)"),
        ));
    }
    fs::read(path).map(Some).map_err(|e| AppError::io(path, e))
}

fn inspect_sync_extra_json_fields_with_local_state(
    root: SyncExtraRoot,
    raw_path: &str,
    mut resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    managed_configs: &[ManagedConfigRule],
    disabled_map: &BTreeMap<String, Vec<String>>,
    stash_base_dir: Option<&Path>,
    current_filter: Option<&SyncExtraJsonFilter>,
) -> Result<SyncExtraJsonInspectResult, AppError> {
    let norm_path = normalize_and_validate_relative_path(raw_path)?;
    let Some(path_format) = detect_config_format_from_name(&norm_path) else {
        return Err(localized(
            "sync.extra_paths.json_filter_non_json",
            format!("该文件类型不支持字段筛选（支持 JSON / JSONC / JSON5 / TOML / YAML / .env）: {norm_path}"),
            format!("Field filtering is only supported for JSON / JSONC / JSON5 / TOML / YAML / .env files: {norm_path}"),
        ));
    };

    let root_dir = resolve_root(root).map_err(|err| resolve_root_dir_error(root, err))?;
    let target = join_relative_path(&root_dir, &norm_path);
    let resolved_path = target.to_string_lossy().into_owned();

    let normalized_configs = normalize_managed_config_rules(managed_configs);
    let canonical_target = canonical_or_normalized_path(&target);
    let managed_kind = find_managed_config_kind(&canonical_target, &normalized_configs);
    let format = managed_kind
        .map(managed_config_format)
        .unwrap_or(path_format);
    let supports_nested = format.supports_nested();
    let locally_disabled = is_entry_locally_disabled(disabled_map, root, &norm_path);

    let root_exists = match fs::metadata(&root_dir) {
        Ok(meta) if meta.is_dir() => true,
        Ok(_) => {
            return Err(localized(
                "sync.extra_paths.not_a_directory",
                format!("目标路径不是目录: {}", root_dir.display()),
                format!("Target path is not a directory: {}", root_dir.display()),
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(AppError::io(&root_dir, err)),
    };

    let live_raw = if root_exists {
        if has_symlink_in_relative_chain(&root_dir, &norm_path) {
            return Err(localized(
                "sync.extra_paths.target_symlink",
                format!(
                    "目标路径或其父目录包含符号链接，无法读取字段: {} / {norm_path}",
                    root.as_str()
                ),
                format!(
                    "Target path or parent contains a symlink: {} / {norm_path}",
                    root.as_str()
                ),
            ));
        }

        let canonical_root = canonical_or_normalized_path(&root_dir);
        if !path_is_within_root(&canonical_target, &canonical_root) {
            return Err(localized(
                "sync.extra_paths.browse_escape_root",
                format!("路径超出所选根目录范围: {} / {norm_path}", root.as_str()),
                format!(
                    "Path escapes the selected root: {} / {norm_path}",
                    root.as_str()
                ),
            ));
        }
        read_bounded_inspect_file(&target)?
    } else {
        None
    };

    let stash_raw = match (locally_disabled, stash_base_dir) {
        (true, Some(stash_base)) => {
            let stash_root = stash_base.join(root.as_str());
            if stash_root.exists() && has_symlink_in_relative_chain(&stash_root, &norm_path) {
                return Err(localized(
                    "sync.extra_paths.target_symlink",
                    format!(
                        "暂存区路径包含符号链接，无法读取字段: {} / {norm_path}",
                        root.as_str()
                    ),
                    format!(
                        "Stash path contains a symlink: {} / {norm_path}",
                        root.as_str()
                    ),
                ));
            }
            let stash_target = stash_entry_path(stash_base, root, &norm_path);
            read_bounded_inspect_file(&stash_target)?
        }
        _ => None,
    };

    let raw = match (live_raw, stash_raw) {
        (None, None) => {
            return Ok(SyncExtraJsonInspectResult {
                root,
                path: norm_path,
                resolved_path,
                format,
                supports_nested,
                exists: false,
                has_managed_fields: managed_kind.is_some(),
                truncated: false,
                nodes: Vec::new(),
            });
        }
        (Some(live), None) => live,
        (None, Some(stash)) => stash,
        (Some(live), Some(stash)) => {
            merge_file_bytes(managed_kind, current_filter, &target, Some(&live), &stash)?
        }
    };
    let mut node_count = 0usize;
    let mut truncated = false;
    let nodes = match format {
        SyncExtraConfigFormat::Json => {
            let (doc, _) = patch_json::parse(&target, Some(&raw))
                .map_err(|e| json_config_error(&target, managed_kind.is_some(), e))?;
            if managed_kind == Some(ManagedConfigKind::ClaudeSettingsJson) {
                validate_claude_env_shape(&target, &doc)?;
            }
            let root_obj = doc.as_object().ok_or_else(|| {
                json_config_shape_error(
                    &target,
                    managed_kind.is_some(),
                    "顶层必须是 JSON 对象",
                    "top-level value must be a JSON object",
                )
            })?;
            let mut path_buf = Vec::new();
            build_json_field_nodes(
                root_obj,
                managed_kind,
                &mut path_buf,
                &mut node_count,
                &mut truncated,
            )
        }
        SyncExtraConfigFormat::Jsonc => {
            if !has_non_whitespace_bytes(Some(&raw)) {
                Vec::new()
            } else {
                let doc = parse_jsonc_bytes(&target, &raw, managed_kind.is_some())?;
                let root_obj = doc.value().as_object().ok_or_else(|| {
                    json_config_shape_error(
                        &target,
                        managed_kind.is_some(),
                        "顶层必须是 JSON 对象",
                        "top-level value must be a JSON object",
                    )
                })?;
                let mut path_buf = Vec::new();
                build_json_field_nodes(
                    root_obj,
                    managed_kind,
                    &mut path_buf,
                    &mut node_count,
                    &mut truncated,
                )
            }
        }
        SyncExtraConfigFormat::Toml => {
            let doc = patch_toml::parse(&target, Some(&raw))
                .map_err(|e| json_config_error(&target, managed_kind.is_some(), e))?;
            let mut path_buf = Vec::new();
            build_toml_field_nodes(
                doc.as_table(),
                managed_kind,
                &mut path_buf,
                &mut node_count,
                &mut truncated,
            )
        }
        SyncExtraConfigFormat::Dotenv => {
            build_dotenv_field_nodes(&target, &raw, managed_kind, &mut node_count, &mut truncated)?
        }
        SyncExtraConfigFormat::Yaml => {
            build_yaml_field_nodes(&target, &raw, managed_kind, &mut node_count, &mut truncated)?
        }
    };

    Ok(SyncExtraJsonInspectResult {
        root,
        path: norm_path,
        resolved_path,
        format,
        supports_nested,
        exists: true,
        has_managed_fields: managed_kind.is_some(),
        truncated,
        nodes,
    })
}

fn is_sensitive_json_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    const SENSITIVE_FRAGMENTS: &[&str] = &[
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "api-key",
        "auth",
        "credential",
        "private_key",
        "privatekey",
        "cookie",
        "bearer",
    ];
    SENSITIVE_FRAGMENTS
        .iter()
        .any(|fragment| lower.contains(fragment))
}

fn format_preview_string(s: &str) -> String {
    if s.is_empty() {
        return "\"\"".to_string();
    }
    let single_line: String = s
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let mut chars = single_line.chars();
    let prefix: String = chars.by_ref().take(MAX_JSON_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("\"{prefix}…\"")
    } else {
        format!("\"{prefix}\"")
    }
}

fn build_json_value_preview(key: &str, value: &Value, managed: bool) -> Option<String> {
    if managed {
        return None;
    }
    if is_sensitive_json_key(key) && !matches!(value, Value::Object(_) | Value::Array(_)) {
        return Some("••••••".to_string());
    }
    match value {
        Value::Object(_) | Value::Array(_) => None,
        Value::Null => Some("null".to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(format_preview_string(s)),
    }
}

fn build_toml_value_preview(key: &str, item: &Item, managed: bool) -> Option<String> {
    if managed {
        return None;
    }
    match item {
        Item::Table(_) | Item::ArrayOfTables(_) | Item::None => None,
        Item::Value(TomlValue::InlineTable(_)) | Item::Value(TomlValue::Array(_)) => None,
        Item::Value(val) => {
            if is_sensitive_json_key(key) {
                return Some("••••••".to_string());
            }
            match val {
                TomlValue::String(s) => Some(format_preview_string(s.value())),
                TomlValue::Integer(i) => Some(i.value().to_string()),
                TomlValue::Float(f) => Some(f.value().to_string()),
                TomlValue::Boolean(b) => Some(b.value().to_string()),
                TomlValue::Datetime(d) => Some(format_preview_string(&d.value().to_string())),
                TomlValue::InlineTable(_) | TomlValue::Array(_) => None,
            }
        }
    }
}

fn build_toml_field_nodes(
    table: &dyn TableLike,
    managed_kind: Option<ManagedConfigKind>,
    path_buf: &mut Vec<String>,
    node_count: &mut usize,
    truncated: &mut bool,
) -> Vec<SyncExtraJsonFieldNode> {
    let mut nodes = Vec::new();
    for (key, item) in table.iter() {
        if item.is_none() {
            continue;
        }
        if *node_count >= MAX_JSON_INSPECT_NODES {
            *truncated = true;
            break;
        }
        *node_count += 1;

        path_buf.push(key.to_string());
        let managed = is_managed_toml_path(managed_kind, path_buf);
        let (value_kind, item_count, children) = match item {
            Item::Table(sub) => {
                let children = if managed {
                    Vec::new()
                } else if path_buf.len() >= MAX_JSON_FILTER_DEPTH {
                    if !sub.is_empty() {
                        *truncated = true;
                    }
                    Vec::new()
                } else {
                    build_toml_field_nodes(sub, managed_kind, path_buf, node_count, truncated)
                };
                (SyncExtraJsonValueKind::Object, Some(sub.len()), children)
            }
            Item::Value(TomlValue::InlineTable(sub)) => {
                let children = if managed {
                    Vec::new()
                } else if path_buf.len() >= MAX_JSON_FILTER_DEPTH {
                    if !sub.is_empty() {
                        *truncated = true;
                    }
                    Vec::new()
                } else {
                    build_toml_field_nodes(sub, managed_kind, path_buf, node_count, truncated)
                };
                (SyncExtraJsonValueKind::Object, Some(sub.len()), children)
            }
            Item::ArrayOfTables(arr) => {
                (SyncExtraJsonValueKind::Array, Some(arr.len()), Vec::new())
            }
            Item::Value(TomlValue::Array(arr)) => {
                (SyncExtraJsonValueKind::Array, Some(arr.len()), Vec::new())
            }
            Item::Value(TomlValue::String(_)) | Item::Value(TomlValue::Datetime(_)) => {
                (SyncExtraJsonValueKind::String, None, Vec::new())
            }
            Item::Value(TomlValue::Integer(_)) | Item::Value(TomlValue::Float(_)) => {
                (SyncExtraJsonValueKind::Number, None, Vec::new())
            }
            Item::Value(TomlValue::Boolean(_)) => {
                (SyncExtraJsonValueKind::Boolean, None, Vec::new())
            }
            Item::None => unreachable!(),
        };

        let preview = build_toml_value_preview(key, item, managed);
        nodes.push(SyncExtraJsonFieldNode {
            key: key.to_string(),
            path: path_buf.clone(),
            value_kind,
            item_count,
            preview,
            managed,
            children,
        });
        path_buf.pop();
    }
    nodes
}

fn build_dotenv_field_nodes(
    path: &Path,
    raw: &[u8],
    managed_kind: Option<ManagedConfigKind>,
    node_count: &mut usize,
    truncated: &mut bool,
) -> Result<Vec<SyncExtraJsonFieldNode>, AppError> {
    let text =
        std::str::from_utf8(raw).map_err(|e| json_config_error(path, managed_kind.is_some(), e))?;
    let without_bom = text.strip_prefix('\u{feff}').unwrap_or(text);

    let mut order: Vec<String> = Vec::new();
    let mut values: HashMap<String, String> = HashMap::new();
    for line in split_dotenv_lines(without_bom) {
        if let Some((key, value)) = parse_dotenv_key_and_value(&line) {
            if !values.contains_key(key) {
                order.push(key.to_string());
            }
            values.insert(key.to_string(), value.to_string());
        }
    }

    let mut nodes = Vec::new();
    for key in order {
        if *node_count >= MAX_JSON_INSPECT_NODES {
            *truncated = true;
            break;
        }
        *node_count += 1;

        let managed = is_managed_dotenv_key(managed_kind, &key);
        let preview = if managed {
            None
        } else if is_sensitive_json_key(&key) {
            Some("••••••".to_string())
        } else {
            let raw_val = values.get(&key).map(String::as_str).unwrap_or("");
            Some(format_preview_string(unquote_dotenv_preview(raw_val)))
        };

        nodes.push(SyncExtraJsonFieldNode {
            key: key.clone(),
            path: vec![key],
            value_kind: SyncExtraJsonValueKind::String,
            item_count: None,
            preview,
            managed,
            children: Vec::new(),
        });
    }
    Ok(nodes)
}

fn build_yaml_value_preview(key: &str, value: &serde_yaml::Value, managed: bool) -> Option<String> {
    if managed {
        return None;
    }
    if is_sensitive_json_key(key)
        && !matches!(
            value,
            serde_yaml::Value::Mapping(_) | serde_yaml::Value::Sequence(_)
        )
    {
        return Some("••••••".to_string());
    }
    match value {
        serde_yaml::Value::Mapping(_) | serde_yaml::Value::Sequence(_) => None,
        serde_yaml::Value::Null => Some("null".to_string()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        serde_yaml::Value::String(s) => Some(format_preview_string(s)),
        serde_yaml::Value::Tagged(tagged) => build_yaml_value_preview(key, &tagged.value, managed),
    }
}

fn build_yaml_field_nodes(
    path: &Path,
    raw: &[u8],
    managed_kind: Option<ManagedConfigKind>,
    node_count: &mut usize,
    truncated: &mut bool,
) -> Result<Vec<SyncExtraJsonFieldNode>, AppError> {
    let raw_text =
        std::str::from_utf8(raw).map_err(|e| json_config_error(path, managed_kind.is_some(), e))?;
    let normalized = raw_text
        .strip_prefix('\u{feff}')
        .unwrap_or(raw_text)
        .replace("\r\n", "\n");
    let mapping = parse_yaml_top_mapping_with_flag(path, &normalized, managed_kind.is_some())?;
    let (sections, _) = scan_yaml_top_sections(&normalized);
    ensure_all_yaml_top_keys_locatable(path, &mapping, &sections, managed_kind.is_some())?;

    let mut nodes = Vec::new();
    for (key_val, value) in &mapping {
        let Some(key) = key_val.as_str() else {
            continue;
        };
        if *node_count >= MAX_JSON_INSPECT_NODES {
            *truncated = true;
            break;
        }
        *node_count += 1;

        let managed = is_managed_yaml_key(managed_kind, key);
        let (value_kind, item_count) = match value {
            serde_yaml::Value::Mapping(m) => (SyncExtraJsonValueKind::Object, Some(m.len())),
            serde_yaml::Value::Sequence(s) => (SyncExtraJsonValueKind::Array, Some(s.len())),
            serde_yaml::Value::String(_) => (SyncExtraJsonValueKind::String, None),
            serde_yaml::Value::Number(_) => (SyncExtraJsonValueKind::Number, None),
            serde_yaml::Value::Bool(_) => (SyncExtraJsonValueKind::Boolean, None),
            serde_yaml::Value::Null => (SyncExtraJsonValueKind::Null, None),
            serde_yaml::Value::Tagged(_) => (SyncExtraJsonValueKind::String, None),
        };
        let preview = build_yaml_value_preview(key, value, managed);
        nodes.push(SyncExtraJsonFieldNode {
            key: key.to_string(),
            path: vec![key.to_string()],
            value_kind,
            item_count,
            preview,
            managed,
            children: Vec::new(),
        });
    }
    Ok(nodes)
}

fn build_json_field_nodes(
    map: &Map<String, Value>,
    managed_kind: Option<ManagedConfigKind>,
    path_buf: &mut Vec<String>,
    node_count: &mut usize,
    truncated: &mut bool,
) -> Vec<SyncExtraJsonFieldNode> {
    let mut nodes = Vec::new();
    for (key, value) in map {
        if *node_count >= MAX_JSON_INSPECT_NODES {
            *truncated = true;
            break;
        }
        *node_count += 1;

        path_buf.push(key.clone());
        let managed = is_managed_json_path(managed_kind, path_buf);
        let (value_kind, item_count, children) = match value {
            Value::Object(child_map) => {
                let children = if managed {
                    Vec::new()
                } else if path_buf.len() >= MAX_JSON_FILTER_DEPTH {
                    if !child_map.is_empty() {
                        *truncated = true;
                    }
                    Vec::new()
                } else {
                    build_json_field_nodes(child_map, managed_kind, path_buf, node_count, truncated)
                };
                (
                    SyncExtraJsonValueKind::Object,
                    Some(child_map.len()),
                    children,
                )
            }
            Value::Array(items) => (SyncExtraJsonValueKind::Array, Some(items.len()), Vec::new()),
            Value::String(_) => (SyncExtraJsonValueKind::String, None, Vec::new()),
            Value::Number(_) => (SyncExtraJsonValueKind::Number, None, Vec::new()),
            Value::Bool(_) => (SyncExtraJsonValueKind::Boolean, None, Vec::new()),
            Value::Null => (SyncExtraJsonValueKind::Null, None, Vec::new()),
        };

        let preview = build_json_value_preview(key, value, managed);
        nodes.push(SyncExtraJsonFieldNode {
            key: key.clone(),
            path: path_buf.clone(),
            value_kind,
            item_count,
            preview,
            managed,
            children,
        });
        path_buf.pop();
    }
    nodes
}

fn is_nested_path(a: &str, b: &str) -> bool {
    a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
}

/// 校验已启用的自定义同步路径在本机解析后是否存在跨根目录的物理路径重叠。
///
/// 例如默认目录下 `gemini`（`~/.gemini`）包含 `agy_cli` / `agy_config` / `agy_desktop`，
/// 或用户把多个应用目录覆盖到同一/父子目录时，保存前提前拦截互相覆盖风险。
pub fn validate_no_resolved_path_overlaps(entries: &[SyncExtraPathEntry]) -> Result<(), AppError> {
    validate_no_resolved_path_overlaps_with_roots(entries, |root| root.resolve_dir(), false)
}

fn validate_no_resolved_path_overlaps_with_roots(
    entries: &[SyncExtraPathEntry],
    mut resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    fail_on_resolve_error: bool,
) -> Result<(), AppError> {
    let mut resolved: Vec<(&SyncExtraPathEntry, PathBuf)> = Vec::new();
    for entry in entries.iter().filter(|e| e.enabled) {
        let root_dir = match resolve_root(entry.root) {
            Ok(dir) => dir,
            Err(err) => {
                if fail_on_resolve_error {
                    return Err(resolve_root_dir_error(entry.root, err));
                }
                log::warn!(
                    "[Sync] Skipping overlap check for unresolved root {}: {err}",
                    entry.root.as_str()
                );
                continue;
            }
        };
        let target = join_relative_path(&root_dir, &entry.path);
        let canonical_target = canonical_or_normalized_path(&target);
        for (prev_entry, prev_target) in &resolved {
            if paths_overlap(prev_target, &canonical_target) {
                return Err(resolved_overlap_error(prev_entry, entry));
            }
        }
        resolved.push((entry, canonical_target));
    }
    Ok(())
}

/// 校验已启用的自定义同步路径是否与 CC Switch 托管的 Skills 目录（SSOT 或各应用 `skills/`）重叠。
pub fn validate_no_managed_skills_overlap(entries: &[SyncExtraPathEntry]) -> Result<(), AppError> {
    let managed_skills_dirs = collect_managed_skills_dirs();
    validate_no_managed_skills_overlap_with_roots(
        entries,
        |root| root.resolve_dir(),
        &managed_skills_dirs,
    )
}

fn validate_no_managed_skills_overlap_with_roots(
    entries: &[SyncExtraPathEntry],
    mut resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    managed_skills_dirs: &[PathBuf],
) -> Result<(), AppError> {
    if managed_skills_dirs.is_empty() {
        return Ok(());
    }
    let normalized_skills: Vec<PathBuf> = managed_skills_dirs
        .iter()
        .map(|dir| canonical_or_normalized_path(dir))
        .collect();
    for entry in entries.iter().filter(|e| e.enabled) {
        let Ok(root_dir) = resolve_root(entry.root) else {
            continue;
        };
        let target = join_relative_path(&root_dir, &entry.path);
        let canonical_target = canonical_or_normalized_path(&target);
        if normalized_skills
            .iter()
            .any(|skills_dir| paths_overlap(&canonical_target, skills_dir))
        {
            return Err(localized(
                "sync.extra_paths.managed_skills_overlap",
                format!(
                    "自定义同步路径与 CC Switch 托管的 Skills 目录重叠，请通过 Skills 同步管理（{} / {}）",
                    entry.root.as_str(),
                    entry.path
                ),
                format!(
                    "Custom sync path overlaps a CC Switch managed Skills directory; manage it via Skills sync instead ({} / {})",
                    entry.root.as_str(),
                    entry.path
                ),
            ));
        }
    }
    Ok(())
}

fn resolve_root_dir_error(root: SyncExtraRoot, err: AppError) -> AppError {
    localized(
        "sync.extra_paths.root_dir_unavailable",
        format!("无法解析自定义同步根目录 {}: {err}", root.as_str()),
        format!(
            "Failed to resolve custom sync root directory {}: {err}",
            root.as_str()
        ),
    )
}

fn resolved_overlap_error(first: &SyncExtraPathEntry, second: &SyncExtraPathEntry) -> AppError {
    localized(
        "sync.extra_paths.resolved_overlap",
        format!(
            "自定义同步路径解析到重叠的实际目录或文件（{} / {} 与 {} / {}）",
            first.root.as_str(),
            first.path,
            second.root.as_str(),
            second.path
        ),
        format!(
            "Custom sync paths resolve to overlapping filesystem targets ({} / {} and {} / {})",
            first.root.as_str(),
            first.path,
            second.root.as_str(),
            second.path
        ),
    )
}

// ─── 打包（extra.zip） ───────────────────────────────────────

struct PlannedZipEntry<'a> {
    entry: &'a SyncExtraPathEntry,
    source_canonical_root: PathBuf,
    source_canonical_target: PathBuf,
    canonical_target: PathBuf,
    logical_target: PathBuf,
    source_path: PathBuf,
    is_dir: bool,
}

/// 将已启用的自定义同步路径打包为确定性 `extra.zip`。
///
/// 返回 `Ok(true)` 表示归档中写入了至少一个文件或目录条目；
/// 返回 `Ok(false)` 表示没有任何实际存在的启用条目，调用方不应产出空的 `extra.zip`。
pub(crate) fn zip_extra_paths(
    entries: &[SyncExtraPathEntry],
    dest_path: &Path,
) -> Result<bool, AppError> {
    let managed_skills_dirs = collect_managed_skills_dirs();
    let managed_configs = collect_managed_config_rules();
    let disabled_map = crate::settings::disabled_sync_extra_paths();
    let stash_base = get_extra_stash_base_dir();
    zip_extra_paths_with_local_state(
        entries,
        dest_path,
        |root| root.resolve_dir(),
        &managed_skills_dirs,
        &managed_configs,
        &disabled_map,
        Some(&stash_base),
    )
}

#[cfg(test)]
fn zip_extra_paths_with_roots(
    entries: &[SyncExtraPathEntry],
    dest_path: &Path,
    resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    managed_skills_dirs: &[PathBuf],
) -> Result<bool, AppError> {
    zip_extra_paths_with_rules(entries, dest_path, resolve_root, managed_skills_dirs, &[])
}

#[cfg(test)]
fn zip_extra_paths_with_rules(
    entries: &[SyncExtraPathEntry],
    dest_path: &Path,
    resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    managed_skills_dirs: &[PathBuf],
    managed_configs: &[ManagedConfigRule],
) -> Result<bool, AppError> {
    zip_extra_paths_with_local_state(
        entries,
        dest_path,
        resolve_root,
        managed_skills_dirs,
        managed_configs,
        &BTreeMap::new(),
        None,
    )
}

fn zip_extra_paths_with_local_state(
    entries: &[SyncExtraPathEntry],
    dest_path: &Path,
    mut resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    managed_skills_dirs: &[PathBuf],
    managed_configs: &[ManagedConfigRule],
    disabled_map: &BTreeMap<String, Vec<String>>,
    stash_base_dir: Option<&Path>,
) -> Result<bool, AppError> {
    let mut enabled: Vec<&SyncExtraPathEntry> = entries.iter().filter(|e| e.enabled).collect();
    if enabled.is_empty() {
        return Ok(false);
    }
    enabled.sort_by(|a, b| a.root.cmp(&b.root).then_with(|| a.path.cmp(&b.path)));

    let canonical_skills_dirs: Vec<PathBuf> = managed_skills_dirs
        .iter()
        .map(|dir| canonical_or_normalized_path(dir))
        .collect();
    let normalized_configs = normalize_managed_config_rules(managed_configs);
    let mut plans: Vec<PlannedZipEntry<'_>> = Vec::new();

    for entry in enabled {
        let root_dir =
            resolve_root(entry.root).map_err(|err| resolve_root_dir_error(entry.root, err))?;
        let logical_target = join_relative_path(&root_dir, &entry.path);
        let canonical_root = canonical_or_normalized_path(&root_dir);
        let canonical_target = canonical_or_normalized_path(&logical_target);

        if root_dir.exists() && has_symlink_in_relative_chain(&root_dir, &entry.path) {
            log::warn!(
                "[Sync] Skipping extra path containing symlink: {} / {}",
                entry.root.as_str(),
                entry.path
            );
            continue;
        }
        if !path_is_within_root(&canonical_target, &canonical_root) {
            log::warn!(
                "[Sync] Skipping extra path escaping root: {} / {}",
                entry.root.as_str(),
                entry.path
            );
            continue;
        }
        if canonical_skills_dirs
            .iter()
            .any(|skills_dir| paths_overlap(&canonical_target, skills_dir))
        {
            log::warn!(
                "[Sync] Skipping extra path overlapping managed Skills directory: {} / {}",
                entry.root.as_str(),
                entry.path
            );
            continue;
        }

        let locally_disabled = is_entry_locally_disabled(disabled_map, entry.root, &entry.path);
        let (source_path, source_canonical_root) = if locally_disabled {
            let Some(stash_base) = stash_base_dir else {
                continue;
            };
            let stash_root = stash_base.join(entry.root.as_str());
            if !stash_root.exists() {
                continue;
            }
            if has_symlink_in_relative_chain(&stash_root, &entry.path) {
                log::warn!(
                    "[Sync] Skipping stashed extra path containing symlink: {} / {}",
                    entry.root.as_str(),
                    entry.path
                );
                continue;
            }
            (
                join_relative_path(&stash_root, &entry.path),
                canonical_or_normalized_path(&stash_root),
            )
        } else {
            if !root_dir.exists() {
                continue;
            }
            (logical_target.clone(), canonical_root)
        };

        let Ok(metadata) = fs::symlink_metadata(&source_path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            log::warn!(
                "[Sync] Skipping symlink extra path: {} / {}",
                entry.root.as_str(),
                entry.path
            );
            continue;
        }
        let source_canonical_target = canonical_or_normalized_path(&source_path);
        if !path_is_within_root(&source_canonical_target, &source_canonical_root) {
            log::warn!(
                "[Sync] Skipping extra path escaping source root: {} / {}",
                entry.root.as_str(),
                entry.path
            );
            continue;
        }
        if !metadata.is_dir() && !metadata.is_file() {
            continue;
        }
        for prev in &plans {
            if paths_overlap(&prev.canonical_target, &canonical_target) {
                return Err(resolved_overlap_error(prev.entry, entry));
            }
        }
        plans.push(PlannedZipEntry {
            entry,
            source_canonical_root,
            source_canonical_target,
            canonical_target,
            logical_target,
            source_path,
            is_dir: metadata.is_dir(),
        });
    }

    if plans.is_empty() {
        return Ok(false);
    }

    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;
    }

    let file = fs::File::create(dest_path).map_err(|e| AppError::io(dest_path, e))?;
    let mut writer = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(DateTime::default());

    let mut state = ZipBudgetState {
        entry_count: 0,
        total_bytes: 0,
    };

    for plan in plans {
        let archive_prefix = format!(
            "{EXTRA_ARCHIVE_PREFIX}/{}/{}",
            plan.entry.root.as_str(),
            plan.entry.path
        );

        if plan.is_dir {
            if plan.entry.json_filter.is_some() {
                return Err(json_filter_directory_error(&plan.logical_target));
            }
            let mut visited = HashSet::new();
            mark_visited_dir(&plan.source_canonical_target, &mut visited)?;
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
                &plan.source_canonical_root,
                &plan.source_canonical_target,
                &plan.logical_target,
                &archive_prefix,
                &mut writer,
                options,
                &mut visited,
                &mut state,
                &normalized_configs,
            )?;
        } else {
            write_regular_file_to_zip(
                &plan.source_path,
                &plan.canonical_target,
                &archive_prefix,
                &mut writer,
                options,
                &mut state,
                &normalized_configs,
                plan.entry.json_filter.as_ref(),
            )?;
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

#[allow(clippy::too_many_arguments)]
fn zip_extra_dir_recursive(
    canonical_root: &Path,
    current_dir: &Path,
    logical_dir: &Path,
    archive_prefix: &str,
    writer: &mut zip::ZipWriter<fs::File>,
    options: SimpleFileOptions,
    visited: &mut HashSet<PathBuf>,
    state: &mut ZipBudgetState,
    managed_configs: &[ManagedConfigRule],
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
        if !is_safe_archive_segment(name_str) {
            log::warn!(
                "[Sync] Skipping entry with unsupported filename in extra sync path: {}",
                path.display()
            );
            continue;
        }
        let entry_archive_path = format!("{archive_prefix}/{name_str}");

        if file_type.is_dir() {
            let canonical_child = canonical_or_normalized_path(&path);
            if !path_is_within_root(&canonical_child, canonical_root) {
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
            let logical_child = logical_dir.join(&name);
            zip_extra_dir_recursive(
                canonical_root,
                &canonical_child,
                &logical_child,
                &entry_archive_path,
                writer,
                options,
                visited,
                state,
                managed_configs,
            )?;
        } else if file_type.is_file() {
            let canonical_logical_file = canonical_or_normalized_path(&logical_dir.join(&name));
            write_regular_file_to_zip(
                &path,
                &canonical_logical_file,
                &entry_archive_path,
                writer,
                options,
                state,
                managed_configs,
                None,
            )?;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_regular_file_to_zip(
    path: &Path,
    canonical_path: &Path,
    archive_name: &str,
    writer: &mut zip::ZipWriter<fs::File>,
    options: SimpleFileOptions,
    state: &mut ZipBudgetState,
    managed_configs: &[ManagedConfigRule],
    json_filter: Option<&SyncExtraJsonFilter>,
) -> Result<(), AppError> {
    let managed_kind = find_managed_config_kind(canonical_path, managed_configs);
    if managed_kind.is_some() || json_filter.is_some() {
        let meta = fs::metadata(path).map_err(|e| AppError::io(path, e))?;
        if meta.len() > MAX_SYNC_ARTIFACT_BYTES {
            let max_mb = MAX_SYNC_ARTIFACT_BYTES / 1024 / 1024;
            return Err(localized(
                "sync.extra_zip.too_large",
                format!("自定义同步内容总大小超过上限（{max_mb} MB）"),
                format!("Custom sync archive exceeds size limit ({max_mb} MB)"),
            ));
        }
        let raw = fs::read(path).map_err(|e| AppError::io(path, e))?;
        let stripped = strip_file_bytes(managed_kind, json_filter, path, &raw)?;

        state.record_entry()?;
        state.record_bytes(stripped.len() as u64)?;
        let file_options = regular_file_zip_options(path, options)?;
        writer.start_file(archive_name, file_options).map_err(|e| {
            zip_write_error(
                "写入 extra.zip 文件头失败",
                "Failed to start extra.zip file entry",
                e,
            )
        })?;
        writer.write_all(&stripped).map_err(|e| {
            zip_write_error(
                "写入 extra.zip 文件内容失败",
                "Failed to write extra.zip file content",
                e,
            )
        })?;
        return Ok(());
    }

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
                if seg_str.chars().any(char::is_control) {
                    return Err(localized(
                        "sync.extra_paths.control_char",
                        format!("自定义同步路径包含非法控制字符: {}", path.display()),
                        format!(
                            "Custom sync path contains control characters: {}",
                            path.display()
                        ),
                    ));
                }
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

fn remove_empty_created_parents(created_parents: &[PathBuf]) {
    for dir in created_parents.iter().rev() {
        let _ = fs::remove_dir(dir);
    }
}

fn rollback_single_target(item: &AppliedTargetBackup) -> Result<(), AppError> {
    let displaced = item.transaction_dir.join("rolled-back-new");
    if fs::symlink_metadata(&item.target).is_ok() {
        rename_with_lock_retry(&item.target, &displaced).map_err(|e| {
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
        if let Err(err) = rename_with_lock_retry(&item.previous_path, &item.target) {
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
    }

    // 必须先删除位于父目录内的 transaction_dir，再清理新建的空父目录，否则 remove_dir 必报非空。
    if let Err(err) = fs::remove_dir_all(&item.transaction_dir) {
        log::warn!(
            "[Sync] Extra paths rollback cleanup failed at {}: {err}",
            item.transaction_dir.display()
        );
    }

    if !item.had_live {
        remove_empty_created_parents(&item.created_parents);
    }

    Ok(())
}

struct PlannedApplyEntry<'a> {
    entry: &'a SyncExtraPathEntry,
    source: PathBuf,
    target: PathBuf,
    canonical_target: PathBuf,
    locally_disabled: bool,
}

/// 按已校验的路径列表将暂存归档原子还原到本地应用目录（本机停用项仅更新至 `extra-stash`）。
///
/// 仅还原 `enabled == true` 且归档中实际存在的项；未启用或归档中不存在的项保持本机原状。
/// 在接触本机任何文件前完成根目录解析、符号链接链和跨根物理路径重叠预检；
/// 任一项替换失败会立即逆序回滚前面所有已替换项。
pub(crate) fn apply_staged_extra_paths(
    staged: &StagedExtraArchive,
    entries: &[SyncExtraPathEntry],
) -> Result<ExtraPathsBackup, AppError> {
    let managed_skills_dirs = collect_managed_skills_dirs();
    let managed_configs = collect_managed_config_rules();
    let disabled_map = crate::settings::disabled_sync_extra_paths();
    let stash_base = get_extra_stash_base_dir();
    apply_staged_extra_paths_with_local_state(
        staged,
        entries,
        |root| root.resolve_dir(),
        &managed_skills_dirs,
        &managed_configs,
        &disabled_map,
        Some(&stash_base),
    )
}

#[cfg(test)]
fn apply_staged_extra_paths_with_roots(
    staged: &StagedExtraArchive,
    entries: &[SyncExtraPathEntry],
    resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    managed_skills_dirs: &[PathBuf],
) -> Result<ExtraPathsBackup, AppError> {
    apply_staged_extra_paths_with_rules(staged, entries, resolve_root, managed_skills_dirs, &[])
}

#[cfg(test)]
fn apply_staged_extra_paths_with_rules(
    staged: &StagedExtraArchive,
    entries: &[SyncExtraPathEntry],
    resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    managed_skills_dirs: &[PathBuf],
    managed_configs: &[ManagedConfigRule],
) -> Result<ExtraPathsBackup, AppError> {
    apply_staged_extra_paths_with_local_state(
        staged,
        entries,
        resolve_root,
        managed_skills_dirs,
        managed_configs,
        &BTreeMap::new(),
        None,
    )
}

fn apply_staged_extra_paths_with_local_state(
    staged: &StagedExtraArchive,
    entries: &[SyncExtraPathEntry],
    mut resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    managed_skills_dirs: &[PathBuf],
    managed_configs: &[ManagedConfigRule],
    disabled_map: &BTreeMap<String, Vec<String>>,
    stash_base_dir: Option<&Path>,
) -> Result<ExtraPathsBackup, AppError> {
    let canonical_skills_dirs: Vec<PathBuf> = managed_skills_dirs
        .iter()
        .map(|dir| canonical_or_normalized_path(dir))
        .collect();
    let normalized_configs = normalize_managed_config_rules(managed_configs);
    let mut plans: Vec<PlannedApplyEntry<'_>> = Vec::new();

    for entry in entries.iter().filter(|e| e.enabled) {
        let source = staged.entry_source(entry.root, &entry.path);
        if fs::symlink_metadata(&source).is_err() {
            continue;
        }

        let root_dir =
            resolve_root(entry.root).map_err(|err| resolve_root_dir_error(entry.root, err))?;
        let target = join_relative_path(&root_dir, &entry.path);
        let locally_disabled = is_entry_locally_disabled(disabled_map, entry.root, &entry.path);

        if (!locally_disabled || root_dir.exists())
            && has_symlink_in_relative_chain(&root_dir, &entry.path)
        {
            return Err(localized(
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
            ));
        }

        let canonical_target = canonical_or_normalized_path(&target);
        if canonical_skills_dirs
            .iter()
            .any(|skills_dir| paths_overlap(&canonical_target, skills_dir))
        {
            log::warn!(
                "[Sync] Skipping restore of extra path overlapping managed Skills directory: {} / {}",
                entry.root.as_str(),
                entry.path
            );
            continue;
        }

        for prev in &plans {
            if paths_overlap(&prev.canonical_target, &canonical_target) {
                return Err(resolved_overlap_error(prev.entry, entry));
            }
        }

        plans.push(PlannedApplyEntry {
            entry,
            source,
            target,
            canonical_target,
            locally_disabled,
        });
    }

    let mut backup = ExtraPathsBackup {
        targets: Vec::new(),
    };

    for plan in plans {
        let result = if plan.locally_disabled {
            let Some(stash_base) = stash_base_dir else {
                continue;
            };
            let stash_root = stash_base.join(plan.entry.root.as_str());
            if stash_root.exists() && has_symlink_in_relative_chain(&stash_root, &plan.entry.path) {
                return Err(rollback_and_wrap_error(
                    backup,
                    localized(
                        "sync.extra_paths.target_symlink",
                        format!(
                            "暂存区路径或其父目录包含符号链接，已拒绝覆盖: {} / {}",
                            plan.entry.root.as_str(),
                            plan.entry.path
                        ),
                        format!(
                            "Refusing to overwrite symlinked stash target or parent: {} / {}",
                            plan.entry.root.as_str(),
                            plan.entry.path
                        ),
                    ),
                ));
            }
            let stash_target = join_relative_path(&stash_root, &plan.entry.path);
            apply_source_to_stash_target(
                &plan.source,
                &stash_target,
                &plan.target,
                &plan.canonical_target,
                &normalized_configs,
                plan.entry.json_filter.as_ref(),
            )
        } else {
            replace_single_target(
                &plan.source,
                &plan.target,
                &plan.canonical_target,
                &normalized_configs,
                plan.entry.json_filter.as_ref(),
            )
        };
        match result {
            Ok(Some(applied)) => backup.targets.push(applied),
            Ok(None) => {}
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

#[cfg(any(windows, test))]
fn is_retryable_windows_lock_error(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(WINDOWS_ERROR_ACCESS_DENIED | WINDOWS_ERROR_SHARING_VIOLATION)
    )
}

#[cfg(any(windows, test))]
fn retry_on_windows_lock<F>(
    mut op: F,
    delays_ms: &[u64],
    mut sleep: impl FnMut(std::time::Duration),
) -> std::io::Result<()>
where
    F: FnMut() -> std::io::Result<()>,
{
    let mut retry_idx = 0;
    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(err) if retry_idx < delays_ms.len() && is_retryable_windows_lock_error(&err) => {
                sleep(std::time::Duration::from_millis(delays_ms[retry_idx]));
                retry_idx += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

fn rename_with_lock_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        retry_on_windows_lock(
            || fs::rename(from, to),
            WINDOWS_RENAME_RETRY_DELAYS_MS,
            std::thread::sleep,
        )
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
}

fn read_chunk(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

/// 跳过内容（以及 Unix 权限位）完全一致的普通文件，避免未变更的运行中可执行文件在全量同步时无谓触发替换锁。
fn files_are_identical(
    source: &Path,
    source_meta: &fs::Metadata,
    target: &Path,
    target_meta: &fs::Metadata,
) -> bool {
    if !source_meta.is_file() || !target_meta.is_file() {
        return false;
    }
    if source_meta.len() != target_meta.len() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (source_meta.permissions().mode() & 0o777) != (target_meta.permissions().mode() & 0o777)
        {
            return false;
        }
    }

    let (Ok(mut src_file), Ok(mut dst_file)) = (fs::File::open(source), fs::File::open(target))
    else {
        return false;
    };

    let mut src_buf = vec![0u8; 64 * 1024];
    let mut dst_buf = vec![0u8; 64 * 1024];
    loop {
        let Ok(src_len) = read_chunk(&mut src_file, &mut src_buf) else {
            return false;
        };
        let Ok(dst_len) = read_chunk(&mut dst_file, &mut dst_buf) else {
            return false;
        };
        if src_len != dst_len || src_buf[..src_len] != dst_buf[..dst_len] {
            return false;
        }
        if src_len == 0 {
            return true;
        }
    }
}

fn replace_single_target(
    source: &Path,
    target: &Path,
    canonical_target: &Path,
    managed_configs: &[ManagedConfigRule],
    json_filter: Option<&SyncExtraJsonFilter>,
) -> Result<Option<AppliedTargetBackup>, AppError> {
    let source_meta = fs::symlink_metadata(source).map_err(|e| AppError::io(source, e))?;
    if source_meta.is_dir() && json_filter.is_some() {
        return Err(json_filter_directory_error(target));
    }
    let existing_target_meta = match fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(localized(
                    "sync.extra_paths.target_symlink",
                    format!("目标路径是符号链接，已拒绝覆盖: {}", target.display()),
                    format!(
                        "Target path is a symlink, refusing to overwrite: {}",
                        target.display()
                    ),
                ));
            }
            Some(meta)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(AppError::io(target, err)),
    };

    let managed_merged = if source_meta.is_file() {
        let managed_kind = find_managed_config_kind(canonical_target, managed_configs);
        if managed_kind.is_some() || json_filter.is_some() {
            if existing_target_meta.as_ref().is_some_and(|m| m.is_dir()) {
                return Err(if managed_kind.is_some() {
                    localized(
                        "sync.extra_paths.managed_config_invalid",
                        format!(
                            "受控配置文件目标路径是目录，已拒绝合并: {}",
                            target.display()
                        ),
                        format!(
                            "Managed config target path is a directory, refusing to merge: {}",
                            target.display()
                        ),
                    )
                } else {
                    json_filter_directory_error(target)
                });
            }
            let remote_bytes = fs::read(source).map_err(|e| AppError::io(source, e))?;
            let local_bytes = if existing_target_meta.is_some() {
                Some(fs::read(target).map_err(|e| AppError::io(target, e))?)
            } else {
                None
            };
            let merged_bytes = merge_file_bytes(
                managed_kind,
                json_filter,
                target,
                local_bytes.as_deref(),
                &remote_bytes,
            )?;
            if local_bytes.as_deref() == Some(merged_bytes.as_slice()) {
                return Ok(None);
            }
            Some(merged_bytes)
        } else {
            if let Some(ref target_meta) = existing_target_meta {
                if files_are_identical(source, &source_meta, target, target_meta) {
                    return Ok(None);
                }
            }
            None
        }
    } else {
        None
    };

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

    if let Some(merged_bytes) = managed_merged {
        write_managed_config_staged(&staged_new, &merged_bytes, existing_target_meta.as_ref())?;
    } else if source_meta.is_dir() {
        copy_dir_preserving_files(source, &staged_new, target, managed_configs)?;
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
        if let Err(error) = rename_with_lock_retry(target, &previous_path) {
            let _ = fs::remove_dir_all(&transaction_dir);
            return Err(io_context_localized(
                "sync.extra_paths.rename_failed",
                format!("备份现有路径失败（{}）", target.display()),
                format!("Failed to move existing path aside ({})", target.display()),
                error,
            ));
        }
    }

    if let Err(error) = rename_with_lock_retry(&staged_new, target) {
        let install_err = io_context_localized(
            "sync.extra_paths.rename_failed",
            format!("替换路径失败（{}）", target.display()),
            format!("Failed to replace path ({})", target.display()),
            error,
        );
        if had_live {
            if let Err(rollback_io) = rename_with_lock_retry(&previous_path, target) {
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
        }
        let _ = fs::remove_dir_all(&transaction_dir);
        if !had_live {
            remove_empty_created_parents(&created_parents);
        }
        return Err(install_err);
    }

    Ok(Some(AppliedTargetBackup {
        target: target.to_path_buf(),
        transaction_dir,
        previous_path,
        had_live,
        created_parents,
    }))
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

fn write_managed_config_staged(
    dest: &Path,
    bytes: &[u8],
    existing_target_meta: Option<&fs::Metadata>,
) -> Result<(), AppError> {
    fs::write(dest, bytes).map_err(|e| AppError::io(dest, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = match existing_target_meta {
            Some(meta) => meta.permissions(),
            None => fs::Permissions::from_mode(0o600),
        };
        fs::set_permissions(dest, perms).map_err(|e| AppError::io(dest, e))?;
    }
    #[cfg(not(unix))]
    let _ = existing_target_meta;
    Ok(())
}

fn copy_dir_preserving_files(
    src: &Path,
    dest: &Path,
    live_target_dir: &Path,
    managed_configs: &[ManagedConfigRule],
) -> Result<(), AppError> {
    fs::create_dir_all(dest).map_err(|e| AppError::io(dest, e))?;
    for entry in fs::read_dir(src).map_err(|e| AppError::io(src, e))? {
        let entry = entry.map_err(|e| AppError::io(src, e))?;
        let src_path = entry.path();
        let file_name = entry.file_name();
        let dest_path = dest.join(&file_name);
        let live_child = live_target_dir.join(&file_name);
        let meta = fs::symlink_metadata(&src_path).map_err(|e| AppError::io(&src_path, e))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            copy_dir_preserving_files(&src_path, &dest_path, &live_child, managed_configs)?;
        } else {
            let canonical_live_child = canonical_or_normalized_path(&live_child);
            if let Some(kind) = find_managed_config_kind(&canonical_live_child, managed_configs) {
                let existing_meta = match fs::symlink_metadata(&live_child) {
                    Ok(live_meta) => {
                        if live_meta.file_type().is_symlink() {
                            return Err(localized(
                                "sync.extra_paths.target_symlink",
                                format!("目标路径是符号链接，已拒绝覆盖: {}", live_child.display()),
                                format!(
                                    "Target path is a symlink, refusing to overwrite: {}",
                                    live_child.display()
                                ),
                            ));
                        }
                        if live_meta.is_dir() {
                            return Err(localized(
                                "sync.extra_paths.managed_config_invalid",
                                format!(
                                    "受控配置文件目标路径是目录，已拒绝合并: {}",
                                    live_child.display()
                                ),
                                format!(
                                    "Managed config target path is a directory, refusing to merge: {}",
                                    live_child.display()
                                ),
                            ));
                        }
                        Some(live_meta)
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                    Err(err) => return Err(AppError::io(&live_child, err)),
                };
                let remote_bytes = fs::read(&src_path).map_err(|e| AppError::io(&src_path, e))?;
                let local_bytes = if existing_meta.is_some() {
                    Some(fs::read(&live_child).map_err(|e| AppError::io(&live_child, e))?)
                } else {
                    None
                };
                let merged_bytes = merge_managed_config_bytes(
                    kind,
                    &live_child,
                    local_bytes.as_deref(),
                    &remote_bytes,
                )?;
                write_managed_config_staged(&dest_path, &merged_bytes, existing_meta.as_ref())?;
            } else {
                fs::copy(&src_path, &dest_path).map_err(|e| AppError::io(&dest_path, e))?;
                #[cfg(unix)]
                {
                    fs::set_permissions(&dest_path, meta.permissions())
                        .map_err(|e| AppError::io(&dest_path, e))?;
                }
            }
        }
    }
    preserve_unlisted_live_managed_files(dest, live_target_dir, managed_configs)?;
    Ok(())
}

fn preserve_unlisted_live_managed_files(
    dest: &Path,
    live_target_dir: &Path,
    managed_configs: &[ManagedConfigRule],
) -> Result<(), AppError> {
    let canonical_live_dir = canonical_or_normalized_path(live_target_dir);
    let has_nested_rule = managed_configs
        .iter()
        .any(|rule| path_is_within_root(&rule.path, &canonical_live_dir));
    if !has_nested_rule {
        return Ok(());
    }
    let Ok(live_meta) = fs::symlink_metadata(live_target_dir) else {
        return Ok(());
    };
    if live_meta.file_type().is_symlink() || !live_meta.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(live_target_dir).map_err(|e| AppError::io(live_target_dir, e))? {
        let entry = entry.map_err(|e| AppError::io(live_target_dir, e))?;
        let live_child = entry.path();
        let dest_child = dest.join(entry.file_name());
        let meta = fs::symlink_metadata(&live_child).map_err(|e| AppError::io(&live_child, e))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            preserve_unlisted_live_managed_files(&dest_child, &live_child, managed_configs)?;
        } else if meta.is_file() && !dest_child.exists() {
            let canonical_child = canonical_or_normalized_path(&live_child);
            if let Some(kind) = find_managed_config_kind(&canonical_child, managed_configs) {
                let raw = fs::read(&live_child).map_err(|e| AppError::io(&live_child, e))?;
                let empty_remote = empty_remote_bytes_for_config(&live_child, Some(kind))?;
                let kept_bytes =
                    merge_managed_config_bytes(kind, &live_child, Some(&raw), empty_remote)?;
                if let Some(parent) = dest_child.parent() {
                    fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;
                }
                write_managed_config_staged(&dest_child, &kept_bytes, Some(&meta))?;
            }
        }
    }
    Ok(())
}

// ─── 本机生效开关与 extra-stash 原子搬运 ───────────────────────

fn empty_remote_bytes_for_config(
    path: &Path,
    managed_kind: Option<ManagedConfigKind>,
) -> Result<&'static [u8], AppError> {
    let format = resolve_config_format(path, managed_kind).ok_or_else(|| {
        json_config_shape_error(
            path,
            managed_kind.is_some(),
            "该文件类型不支持字段筛选",
            "field filtering is not supported for this file format",
        )
    })?;
    Ok(match format {
        SyncExtraConfigFormat::Json | SyncExtraConfigFormat::Jsonc => b"{}\n",
        SyncExtraConfigFormat::Toml
        | SyncExtraConfigFormat::Dotenv
        | SyncExtraConfigFormat::Yaml => b"",
    })
}

fn config_bytes_has_any_keys(
    path: &Path,
    managed_kind: Option<ManagedConfigKind>,
    raw: &[u8],
) -> bool {
    let Some(format) = resolve_config_format(path, managed_kind) else {
        return has_non_whitespace_bytes(Some(raw));
    };
    match format {
        SyncExtraConfigFormat::Json => patch_json::parse(path, Some(raw))
            .ok()
            .and_then(|(v, _)| v.as_object().map(|obj| !obj.is_empty()))
            .unwrap_or(false),
        SyncExtraConfigFormat::Jsonc => {
            has_non_whitespace_bytes(Some(raw))
                && parse_jsonc_bytes(path, raw, managed_kind.is_some())
                    .ok()
                    .and_then(|doc| doc.value().as_object().map(|obj| !obj.is_empty()))
                    .unwrap_or(false)
        }
        SyncExtraConfigFormat::Toml => {
            has_non_whitespace_bytes(Some(raw))
                && patch_toml::parse(path, Some(raw))
                    .ok()
                    .is_some_and(|doc| !doc.as_table().is_empty())
        }
        SyncExtraConfigFormat::Dotenv => std::str::from_utf8(raw).ok().is_some_and(|text| {
            let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
            split_dotenv_lines(clean)
                .iter()
                .any(|line| parse_dotenv_key_and_value(line).is_some())
        }),
        SyncExtraConfigFormat::Yaml => std::str::from_utf8(raw)
            .ok()
            .and_then(|text| {
                let clean = text
                    .strip_prefix('\u{feff}')
                    .unwrap_or(text)
                    .replace("\r\n", "\n");
                parse_yaml_top_mapping_with_flag(path, &clean, managed_kind.is_some()).ok()
            })
            .is_some_and(|map| !map.is_empty()),
    }
}

fn stage_install_prepared_target(
    target: &Path,
    populate: impl FnOnce(&Path) -> Result<(), AppError>,
) -> Result<AppliedTargetBackup, AppError> {
    if let Ok(meta) = fs::symlink_metadata(target) {
        if meta.file_type().is_symlink() {
            return Err(localized(
                "sync.extra_paths.target_symlink",
                format!("目标路径是符号链接，已拒绝覆盖: {}", target.display()),
                format!(
                    "Target path is a symlink, refusing to overwrite: {}",
                    target.display()
                ),
            ));
        }
    }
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

    if let Err(err) = populate(&staged_new) {
        drop(transaction);
        remove_empty_created_parents(&created_parents);
        return Err(err);
    }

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
        if let Err(error) = rename_with_lock_retry(target, &previous_path) {
            let _ = fs::remove_dir_all(&transaction_dir);
            return Err(io_context_localized(
                "sync.extra_paths.rename_failed",
                format!("备份现有路径失败（{}）", target.display()),
                format!("Failed to move existing path aside ({})", target.display()),
                error,
            ));
        }
    }

    if let Err(error) = rename_with_lock_retry(&staged_new, target) {
        let install_err = io_context_localized(
            "sync.extra_paths.rename_failed",
            format!("替换路径失败（{}）", target.display()),
            format!("Failed to replace path ({})", target.display()),
            error,
        );
        if had_live {
            if let Err(rollback_io) = rename_with_lock_retry(&previous_path, target) {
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
        }
        let _ = fs::remove_dir_all(&transaction_dir);
        if !had_live {
            remove_empty_created_parents(&created_parents);
        }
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

fn stage_remove_target(target: &Path) -> Result<Option<AppliedTargetBackup>, AppError> {
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(localized(
                    "sync.extra_paths.target_symlink",
                    format!("目标路径是符号链接，已拒绝移除: {}", target.display()),
                    format!(
                        "Target path is a symlink, refusing to remove: {}",
                        target.display()
                    ),
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(AppError::io(target, err)),
    }

    let parent = target.parent().ok_or_else(|| {
        AppError::io(
            target,
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Extra sync target has no parent directory",
            ),
        )
    })?;
    let transaction = Builder::new()
        .prefix(".extra-restore-")
        .tempdir_in(parent)
        .map_err(|e| AppError::io(parent, e))?;
    let previous_path = transaction.path().join("previous");
    let transaction_dir = transaction.keep();

    if let Err(error) = rename_with_lock_retry(target, &previous_path) {
        let _ = fs::remove_dir_all(&transaction_dir);
        return Err(io_context_localized(
            "sync.extra_paths.rename_failed",
            format!("移出路径失败（{}）", target.display()),
            format!("Failed to move path aside ({})", target.display()),
            error,
        ));
    }

    Ok(Some(AppliedTargetBackup {
        target: target.to_path_buf(),
        transaction_dir,
        previous_path,
        had_live: true,
        created_parents: Vec::new(),
    }))
}

fn copy_dir_stripping_for_stash(
    src: &Path,
    dest: &Path,
    logical_live_dir: &Path,
    managed_configs: &[ManagedConfigRule],
) -> Result<(), AppError> {
    fs::create_dir_all(dest).map_err(|e| AppError::io(dest, e))?;
    for entry in fs::read_dir(src).map_err(|e| AppError::io(src, e))? {
        let entry = entry.map_err(|e| AppError::io(src, e))?;
        let src_path = entry.path();
        let meta = match fs::symlink_metadata(&src_path) {
            Ok(meta) => meta,
            Err(err) => return Err(AppError::io(&src_path, err)),
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !is_safe_archive_segment(name_str) {
            continue;
        }
        let dest_path = dest.join(&file_name);
        let logical_child = logical_live_dir.join(&file_name);
        if meta.is_dir() {
            copy_dir_stripping_for_stash(&src_path, &dest_path, &logical_child, managed_configs)?;
        } else if meta.is_file() {
            let canonical_logical = canonical_or_normalized_path(&logical_child);
            if let Some(kind) = find_managed_config_kind(&canonical_logical, managed_configs) {
                let raw = fs::read(&src_path).map_err(|e| AppError::io(&src_path, e))?;
                let stripped = strip_file_bytes(Some(kind), None, &logical_child, &raw)?;
                write_managed_config_staged(&dest_path, &stripped, Some(&meta))?;
            } else {
                fs::copy(&src_path, &dest_path).map_err(|e| AppError::io(&dest_path, e))?;
                #[cfg(unix)]
                {
                    fs::set_permissions(&dest_path, meta.permissions())
                        .map_err(|e| AppError::io(&dest_path, e))?;
                }
            }
        }
    }
    Ok(())
}

fn has_existing_nested_managed_config(
    live_dir: &Path,
    managed_configs: &[ManagedConfigRule],
) -> bool {
    let canonical_dir = canonical_or_normalized_path(live_dir);
    let candidate_rules: Vec<&ManagedConfigRule> = managed_configs
        .iter()
        .filter(|rule| {
            path_is_within_root(&rule.path, &canonical_dir)
                && !paths_equal(&rule.path, &canonical_dir)
        })
        .collect();
    if candidate_rules.is_empty() {
        return false;
    }
    fn walk(dir: &Path, rules: &[&ManagedConfigRule]) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let child = entry.path();
            let Ok(meta) = fs::symlink_metadata(&child) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if walk(&child, rules) {
                    return true;
                }
            } else if meta.is_file() {
                let canonical_child = canonical_or_normalized_path(&child);
                if rules
                    .iter()
                    .any(|rule| paths_equal(&canonical_child, &rule.path))
                {
                    return true;
                }
            }
        }
        false
    }
    walk(live_dir, &candidate_rules)
}

fn build_cleaned_live_dir_keeping_managed_only(
    live_dir: &Path,
    dest_dir: &Path,
    managed_configs: &[ManagedConfigRule],
) -> Result<bool, AppError> {
    let mut kept_any = false;
    for entry in fs::read_dir(live_dir).map_err(|e| AppError::io(live_dir, e))? {
        let entry = entry.map_err(|e| AppError::io(live_dir, e))?;
        let child = entry.path();
        let meta = fs::symlink_metadata(&child).map_err(|e| AppError::io(&child, e))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let dest_child = dest_dir.join(entry.file_name());
        if meta.is_dir() {
            if build_cleaned_live_dir_keeping_managed_only(&child, &dest_child, managed_configs)? {
                kept_any = true;
            }
        } else if meta.is_file() {
            let canonical_child = canonical_or_normalized_path(&child);
            if let Some(kind) = find_managed_config_kind(&canonical_child, managed_configs) {
                fs::create_dir_all(dest_dir).map_err(|e| AppError::io(dest_dir, e))?;
                let raw = fs::read(&child).map_err(|e| AppError::io(&child, e))?;
                let empty_remote = empty_remote_bytes_for_config(&child, Some(kind))?;
                let cleaned = merge_file_bytes(Some(kind), None, &child, Some(&raw), empty_remote)?;
                write_managed_config_staged(&dest_child, &cleaned, Some(&meta))?;
                kept_any = true;
            }
        }
    }
    Ok(kept_any)
}

fn apply_source_to_stash_target(
    source: &Path,
    stash_target: &Path,
    logical_target: &Path,
    canonical_logical_target: &Path,
    managed_configs: &[ManagedConfigRule],
    json_filter: Option<&SyncExtraJsonFilter>,
) -> Result<Option<AppliedTargetBackup>, AppError> {
    let source_meta = fs::symlink_metadata(source).map_err(|e| AppError::io(source, e))?;
    if source_meta.is_dir() && json_filter.is_some() {
        return Err(json_filter_directory_error(logical_target));
    }

    if source_meta.is_file() {
        let managed_kind = find_managed_config_kind(canonical_logical_target, managed_configs);
        if managed_kind.is_some() || json_filter.is_some() {
            let raw_remote = fs::read(source).map_err(|e| AppError::io(source, e))?;
            let stripped =
                strip_file_bytes(managed_kind, json_filter, logical_target, &raw_remote)?;
            if let Ok(existing_stash) = fs::read(stash_target) {
                if existing_stash == stripped {
                    return Ok(None);
                }
            }
            let existing_meta = fs::symlink_metadata(stash_target).ok();
            return stage_install_prepared_target(stash_target, |staged_new| {
                write_managed_config_staged(staged_new, &stripped, existing_meta.as_ref())
            })
            .map(Some);
        }

        if let Ok(stash_meta) = fs::symlink_metadata(stash_target) {
            if !stash_meta.file_type().is_symlink()
                && files_are_identical(source, &source_meta, stash_target, &stash_meta)
            {
                return Ok(None);
            }
        }
        return stage_install_prepared_target(stash_target, |staged_new| {
            fs::copy(source, staged_new).map_err(|e| AppError::io(staged_new, e))?;
            #[cfg(unix)]
            {
                fs::set_permissions(staged_new, source_meta.permissions())
                    .map_err(|e| AppError::io(staged_new, e))?;
            }
            Ok(())
        })
        .map(Some);
    }

    stage_install_prepared_target(stash_target, |staged_new| {
        copy_dir_stripping_for_stash(source, staged_new, logical_target, managed_configs)
    })
    .map(Some)
}

fn set_extra_path_local_active_with_rules(
    entry: &SyncExtraPathEntry,
    currently_disabled: bool,
    active: bool,
    stash_base_dir: &Path,
    mut resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    managed_skills_dirs: &[PathBuf],
    managed_configs: &[ManagedConfigRule],
) -> Result<(), AppError> {
    if currently_disabled == !active {
        return Ok(());
    }

    let root_dir =
        resolve_root(entry.root).map_err(|err| resolve_root_dir_error(entry.root, err))?;
    let target = join_relative_path(&root_dir, &entry.path);
    let canonical_root = canonical_or_normalized_path(&root_dir);
    let canonical_target = canonical_or_normalized_path(&target);

    if root_dir.exists() && has_symlink_in_relative_chain(&root_dir, &entry.path) {
        return Err(localized(
            "sync.extra_paths.target_symlink",
            format!(
                "目标路径或其父目录包含符号链接，无法切换本机生效状态: {} / {}",
                entry.root.as_str(),
                entry.path
            ),
            format!(
                "Target path or parent contains a symlink: {} / {}",
                entry.root.as_str(),
                entry.path
            ),
        ));
    }
    if !path_is_within_root(&canonical_target, &canonical_root) {
        return Err(localized(
            "sync.extra_paths.browse_escape_root",
            format!(
                "路径超出所选根目录范围: {} / {}",
                entry.root.as_str(),
                entry.path
            ),
            format!(
                "Path escapes the selected root: {} / {}",
                entry.root.as_str(),
                entry.path
            ),
        ));
    }

    let canonical_skills_dirs: Vec<PathBuf> = managed_skills_dirs
        .iter()
        .map(|dir| canonical_or_normalized_path(dir))
        .collect();
    if canonical_skills_dirs
        .iter()
        .any(|skills_dir| paths_overlap(&canonical_target, skills_dir))
    {
        return Err(localized(
            "sync.extra_paths.managed_skills_overlap",
            format!(
                "自定义同步路径与 CC Switch 托管的 Skills 目录重叠，请通过 Skills 同步管理（{} / {}）",
                entry.root.as_str(),
                entry.path
            ),
            format!(
                "Custom sync path overlaps a CC Switch managed Skills directory; manage it via Skills sync instead ({} / {})",
                entry.root.as_str(),
                entry.path
            ),
        ));
    }

    let stash_root = stash_base_dir.join(entry.root.as_str());
    if stash_root.exists() && has_symlink_in_relative_chain(&stash_root, &entry.path) {
        return Err(localized(
            "sync.extra_paths.target_symlink",
            format!(
                "暂存区路径或其父目录包含符号链接: {} / {}",
                entry.root.as_str(),
                entry.path
            ),
            format!(
                "Stash path or parent contains a symlink: {} / {}",
                entry.root.as_str(),
                entry.path
            ),
        ));
    }
    let stash_target = join_relative_path(&stash_root, &entry.path);
    let normalized_configs = normalize_managed_config_rules(managed_configs);

    let mut backup = ExtraPathsBackup {
        targets: Vec::new(),
    };

    if !active {
        // 停用：把业务目录中的受管内容原子转入 extra-stash
        let target_meta = match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(localized(
                        "sync.extra_paths.target_symlink",
                        format!("目标路径是符号链接，已拒绝移出: {}", target.display()),
                        format!(
                            "Target path is a symlink, refusing to deactivate: {}",
                            target.display()
                        ),
                    ));
                }
                meta
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(AppError::io(&target, err)),
        };

        if target_meta.is_file() {
            let managed_kind = find_managed_config_kind(&canonical_target, &normalized_configs);
            if managed_kind.is_some() || entry.json_filter.is_some() {
                let local_raw = fs::read(&target).map_err(|e| AppError::io(&target, e))?;
                let stashed_bytes = strip_file_bytes(
                    managed_kind,
                    entry.json_filter.as_ref(),
                    &target,
                    &local_raw,
                )?;
                let empty_remote = empty_remote_bytes_for_config(&target, managed_kind)?;
                let cleaned_live = merge_file_bytes(
                    managed_kind,
                    entry.json_filter.as_ref(),
                    &target,
                    Some(&local_raw),
                    empty_remote,
                )?;

                let stash_applied = stage_install_prepared_target(&stash_target, |staged_new| {
                    write_managed_config_staged(staged_new, &stashed_bytes, Some(&target_meta))
                })?;
                backup.targets.push(stash_applied);

                if cleaned_live != local_raw {
                    match stage_install_prepared_target(&target, |staged_new| {
                        write_managed_config_staged(staged_new, &cleaned_live, Some(&target_meta))
                    }) {
                        Ok(live_applied) => backup.targets.push(live_applied),
                        Err(err) => return Err(rollback_and_wrap_error(backup, err)),
                    }
                }
            } else {
                let stash_applied = stage_install_prepared_target(&stash_target, |staged_new| {
                    fs::copy(&target, staged_new).map_err(|e| AppError::io(staged_new, e))?;
                    #[cfg(unix)]
                    {
                        fs::set_permissions(staged_new, target_meta.permissions())
                            .map_err(|e| AppError::io(staged_new, e))?;
                    }
                    Ok(())
                })?;
                backup.targets.push(stash_applied);

                match stage_remove_target(&target) {
                    Ok(Some(removed)) => backup.targets.push(removed),
                    Ok(None) => {}
                    Err(err) => return Err(rollback_and_wrap_error(backup, err)),
                }
            }
        } else if target_meta.is_dir() {
            if entry.json_filter.is_some() {
                return Err(json_filter_directory_error(&target));
            }
            let stash_applied = stage_install_prepared_target(&stash_target, |staged_new| {
                copy_dir_stripping_for_stash(&target, staged_new, &target, &normalized_configs)
            })?;
            backup.targets.push(stash_applied);

            if has_existing_nested_managed_config(&target, &normalized_configs) {
                let live_result = stage_install_prepared_target(&target, |staged_new| {
                    fs::create_dir_all(staged_new).map_err(|e| AppError::io(staged_new, e))?;
                    let _ = build_cleaned_live_dir_keeping_managed_only(
                        &target,
                        staged_new,
                        &normalized_configs,
                    )?;
                    Ok(())
                });
                match live_result {
                    Ok(live_applied) => backup.targets.push(live_applied),
                    Err(err) => return Err(rollback_and_wrap_error(backup, err)),
                }
            } else {
                match stage_remove_target(&target) {
                    Ok(Some(removed)) => backup.targets.push(removed),
                    Ok(None) => {}
                    Err(err) => return Err(rollback_and_wrap_error(backup, err)),
                }
            }
        }

        backup.commit();
        Ok(())
    } else {
        // 启用：把 extra-stash 中的暂存内容原子还原/无损合并回业务目录
        match fs::symlink_metadata(&stash_target) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(localized(
                        "sync.extra_paths.target_symlink",
                        format!(
                            "暂存区路径是符号链接，已拒绝还原: {}",
                            stash_target.display()
                        ),
                        format!(
                            "Stash path is a symlink, refusing to activate: {}",
                            stash_target.display()
                        ),
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(AppError::io(&stash_target, err)),
        }

        if let Some(live_applied) = replace_single_target(
            &stash_target,
            &target,
            &canonical_target,
            &normalized_configs,
            entry.json_filter.as_ref(),
        )? {
            backup.targets.push(live_applied);
        }
        match stage_remove_target(&stash_target) {
            Ok(Some(removed)) => backup.targets.push(removed),
            Ok(None) => {}
            Err(err) => return Err(rollback_and_wrap_error(backup, err)),
        }
        backup.commit();
        cleanup_empty_stash_ancestors(stash_base_dir, &stash_target);
        Ok(())
    }
}

fn reconcile_disabled_entries_on_save_with_rules(
    old_entries: &[SyncExtraPathEntry],
    new_entries: &[SyncExtraPathEntry],
    disabled_map: &BTreeMap<String, Vec<String>>,
    stash_base_dir: &Path,
    mut resolve_root: impl FnMut(SyncExtraRoot) -> Result<PathBuf, AppError>,
    managed_configs: &[ManagedConfigRule],
) -> Result<ExtraPathsBackup, AppError> {
    let normalized_configs = normalize_managed_config_rules(managed_configs);
    let mut backup = ExtraPathsBackup {
        targets: Vec::new(),
    };

    for new_entry in new_entries {
        if !is_entry_locally_disabled(disabled_map, new_entry.root, &new_entry.path) {
            continue;
        }
        let Some(old_entry) = old_entries.iter().find(|old| {
            old.root == new_entry.root && old.path.eq_ignore_ascii_case(&new_entry.path)
        }) else {
            continue;
        };
        if old_entry.json_filter == new_entry.json_filter {
            continue;
        }

        let Ok(root_dir) = resolve_root(new_entry.root) else {
            continue;
        };
        let target = join_relative_path(&root_dir, &new_entry.path);
        let canonical_target = canonical_or_normalized_path(&target);
        let managed_kind = find_managed_config_kind(&canonical_target, &normalized_configs);
        let stash_target = stash_entry_path(stash_base_dir, new_entry.root, &new_entry.path);

        let live_meta = match fs::symlink_metadata(&target) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => Some(meta),
            _ => None,
        };
        let stash_meta = match fs::symlink_metadata(&stash_target) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => Some(meta),
            _ => None,
        };
        if live_meta.is_none() && stash_meta.is_none() {
            continue;
        }

        let live_raw = match &live_meta {
            Some(_) => match fs::read(&target) {
                Ok(bytes) => Some(bytes),
                Err(e) => return Err(rollback_and_wrap_error(backup, AppError::io(&target, e))),
            },
            None => None,
        };
        let stash_raw = match &stash_meta {
            Some(_) => match fs::read(&stash_target) {
                Ok(bytes) => Some(bytes),
                Err(e) => {
                    return Err(rollback_and_wrap_error(
                        backup,
                        AppError::io(&stash_target, e),
                    ))
                }
            },
            None => None,
        };

        let combined_res = match (&live_raw, &stash_raw) {
            (Some(live), Some(stash)) => merge_file_bytes(
                managed_kind,
                old_entry.json_filter.as_ref(),
                &target,
                Some(live),
                stash,
            ),
            (Some(live), None) => Ok(live.clone()),
            (None, Some(stash)) => Ok(stash.clone()),
            (None, None) => unreachable!(),
        };
        let combined = match combined_res {
            Ok(bytes) => bytes,
            Err(err) => return Err(rollback_and_wrap_error(backup, err)),
        };

        if managed_kind.is_none() && new_entry.json_filter.is_none() {
            let ref_meta = live_meta.as_ref().or(stash_meta.as_ref());
            match stage_install_prepared_target(&stash_target, |staged_new| {
                write_managed_config_staged(staged_new, &combined, ref_meta)
            }) {
                Ok(applied) => backup.targets.push(applied),
                Err(err) => return Err(rollback_and_wrap_error(backup, err)),
            }
            if live_meta.is_some() {
                match stage_remove_target(&target) {
                    Ok(Some(removed)) => backup.targets.push(removed),
                    Ok(None) => {}
                    Err(err) => return Err(rollback_and_wrap_error(backup, err)),
                }
            }
        } else {
            let new_stash = match strip_file_bytes(
                managed_kind,
                new_entry.json_filter.as_ref(),
                &target,
                &combined,
            ) {
                Ok(bytes) => bytes,
                Err(err) => return Err(rollback_and_wrap_error(backup, err)),
            };
            let empty_remote = match empty_remote_bytes_for_config(&target, managed_kind) {
                Ok(bytes) => bytes,
                Err(err) => return Err(rollback_and_wrap_error(backup, err)),
            };
            let new_live = match merge_file_bytes(
                managed_kind,
                new_entry.json_filter.as_ref(),
                &target,
                Some(&combined),
                empty_remote,
            ) {
                Ok(bytes) => bytes,
                Err(err) => return Err(rollback_and_wrap_error(backup, err)),
            };

            let ref_meta = stash_meta.as_ref().or(live_meta.as_ref());
            match stage_install_prepared_target(&stash_target, |staged_new| {
                write_managed_config_staged(staged_new, &new_stash, ref_meta)
            }) {
                Ok(applied) => backup.targets.push(applied),
                Err(err) => return Err(rollback_and_wrap_error(backup, err)),
            }

            let should_write_live =
                live_meta.is_some() || config_bytes_has_any_keys(&target, managed_kind, &new_live);
            if should_write_live && live_raw.as_deref() != Some(new_live.as_slice()) {
                match stage_install_prepared_target(&target, |staged_new| {
                    write_managed_config_staged(staged_new, &new_live, live_meta.as_ref())
                }) {
                    Ok(applied) => backup.targets.push(applied),
                    Err(err) => return Err(rollback_and_wrap_error(backup, err)),
                }
            }
        }
    }

    Ok(backup)
}

/// 切换单条自定义同步路径在当前设备上的生效状态（写入业务磁盘/配置 vs 移入 `extra-stash`）。
pub fn set_sync_extra_path_local_active(
    db: &crate::database::Database,
    root: SyncExtraRoot,
    raw_path: &str,
    active: bool,
) -> Result<BTreeMap<String, Vec<String>>, AppError> {
    let _state_guard = extra_paths_state_write_guard();
    let norm_path = normalize_and_validate_relative_path(raw_path)?;
    let entries = normalize_and_validate_extra_paths(db.get_sync_extra_paths()?)?;
    let Some(entry) = entries
        .iter()
        .find(|item| item.root == root && item.path.eq_ignore_ascii_case(&norm_path))
    else {
        return Err(localized(
            "sync.extra_paths.not_found",
            format!("未找到该自定义同步路径: {} / {norm_path}", root.as_str()),
            format!(
                "Custom sync path not found: {} / {norm_path}",
                root.as_str()
            ),
        ));
    };

    let currently_disabled =
        crate::settings::is_sync_extra_path_locally_disabled(entry.root.as_str(), &entry.path);
    let stash_base = get_extra_stash_base_dir();
    let managed_skills_dirs = collect_managed_skills_dirs();
    let managed_configs = collect_managed_config_rules();

    set_extra_path_local_active_with_rules(
        entry,
        currently_disabled,
        active,
        &stash_base,
        |r| r.resolve_dir(),
        &managed_skills_dirs,
        &managed_configs,
    )?;

    crate::settings::set_sync_extra_path_locally_disabled(entry.root.as_str(), &entry.path, !active)
}

/// 保存自定义同步路径列表，并同步协调本机停用项的字段筛选变更与孤儿暂存清理。
pub fn save_sync_extra_paths_and_reconcile_local_state(
    db: &crate::database::Database,
    entries: Vec<SyncExtraPathEntry>,
) -> Result<Vec<SyncExtraPathEntry>, AppError> {
    let _state_guard = extra_paths_state_write_guard();
    let old_entries = db
        .get_sync_extra_paths()
        .and_then(normalize_and_validate_extra_paths)
        .unwrap_or_default();
    let normalized_next = normalize_and_validate_extra_paths(entries)?;
    validate_no_resolved_path_overlaps(&normalized_next)?;
    validate_no_managed_skills_overlap(&normalized_next)?;

    let disabled_map = crate::settings::disabled_sync_extra_paths();
    let stash_base = get_extra_stash_base_dir();
    let managed_configs = collect_managed_config_rules();

    let reconcile_backup = reconcile_disabled_entries_on_save_with_rules(
        &old_entries,
        &normalized_next,
        &disabled_map,
        &stash_base,
        |r| r.resolve_dir(),
        &managed_configs,
    )?;

    let saved = match db.set_sync_extra_paths(normalized_next) {
        Ok(saved) => saved,
        Err(err) => return Err(rollback_and_wrap_error(reconcile_backup, err)),
    };

    reconcile_backup.commit();
    prune_orphan_disabled_sync_extra_paths(&saved);
    Ok(saved)
}

/// 清理已从 `sync_extra_paths` 列表中删除的本机停用标记与对应 `extra-stash` 暂存文件。
pub(crate) fn prune_orphan_disabled_sync_extra_paths(entries: &[SyncExtraPathEntry]) {
    let current_disabled = crate::settings::disabled_sync_extra_paths();
    if current_disabled.is_empty() {
        return;
    }
    let stash_base = get_extra_stash_base_dir();
    for (root_str, paths) in &current_disabled {
        for disabled_path in paths {
            let still_exists = entries.iter().any(|entry| {
                entry.root.as_str() == root_str.as_str()
                    && entry.path.eq_ignore_ascii_case(disabled_path)
            });
            if still_exists {
                continue;
            }
            if let (Some(root_enum), Ok(norm_path)) = (
                SyncExtraRoot::from_str_id(root_str),
                normalize_and_validate_relative_path(disabled_path),
            ) {
                let stash_target = stash_entry_path(&stash_base, root_enum, &norm_path);
                if let Ok(meta) = fs::symlink_metadata(&stash_target) {
                    if !meta.file_type().is_symlink() {
                        if meta.is_dir() {
                            let _ = fs::remove_dir_all(&stash_target);
                        } else {
                            let _ = fs::remove_file(&stash_target);
                        }
                        cleanup_empty_stash_ancestors(&stash_base, &stash_target);
                    }
                }
            }
        }
    }

    if let Err(err) =
        crate::settings::retain_disabled_sync_extra_paths(|root_str, disabled_path| {
            entries.iter().any(|entry| {
                entry.root.as_str() == root_str && entry.path.eq_ignore_ascii_case(disabled_path)
            })
        })
    {
        log::warn!("[Sync] Failed to prune orphan disabled custom sync paths: {err}");
    }
}

// ─── 受控配置文件剥离与分域合并 ───────────────────────────────

fn managed_config_error(path: &Path, detail: impl std::fmt::Display) -> AppError {
    localized(
        "sync.extra_paths.managed_config_invalid",
        format!("无法处理受控配置文件 {}: {detail}", path.display()),
        format!(
            "Failed to process managed config file {}: {detail}",
            path.display()
        ),
    )
}

fn managed_config_shape_error(path: &Path, zh: &str, en: &str) -> AppError {
    localized(
        "sync.extra_paths.managed_config_invalid",
        format!("无法处理受控配置文件 {}: {zh}", path.display()),
        format!(
            "Failed to process managed config file {}: {en}",
            path.display()
        ),
    )
}

fn json_filter_directory_error(path: &Path) -> AppError {
    localized(
        "sync.extra_paths.json_filter_on_directory",
        format!("字段筛选仅适用于文件，不能用于目录: {}", path.display()),
        format!(
            "Field filtering applies only to files, not directories: {}",
            path.display()
        ),
    )
}

fn json_config_error(path: &Path, is_managed: bool, detail: impl std::fmt::Display) -> AppError {
    if is_managed {
        managed_config_error(path, detail)
    } else {
        localized(
            "sync.extra_paths.json_filter_invalid",
            format!("无法处理筛选配置文件 {}: {detail}", path.display()),
            format!(
                "Failed to process filtered config file {}: {detail}",
                path.display()
            ),
        )
    }
}

fn json_config_shape_error(path: &Path, is_managed: bool, zh: &str, en: &str) -> AppError {
    if is_managed {
        managed_config_shape_error(path, zh, en)
    } else {
        localized(
            "sync.extra_paths.json_filter_invalid",
            format!("无法处理筛选配置文件 {}: {zh}", path.display()),
            format!(
                "Failed to process filtered config file {}: {en}",
                path.display()
            ),
        )
    }
}

fn strip_file_bytes(
    managed_kind: Option<ManagedConfigKind>,
    json_filter: Option<&SyncExtraJsonFilter>,
    path: &Path,
    raw: &[u8],
) -> Result<Vec<u8>, AppError> {
    let format = resolve_config_format(path, managed_kind).ok_or_else(|| {
        json_config_shape_error(
            path,
            managed_kind.is_some(),
            "该文件类型不支持字段筛选",
            "field filtering is not supported for this file format",
        )
    })?;
    match format {
        SyncExtraConfigFormat::Json => {
            strip_json_config_bytes(managed_kind, json_filter, path, raw)
        }
        SyncExtraConfigFormat::Jsonc => {
            strip_jsonc_config_bytes(managed_kind, json_filter, path, raw)
        }
        SyncExtraConfigFormat::Toml => {
            strip_toml_config_bytes(managed_kind, json_filter, path, raw)
        }
        SyncExtraConfigFormat::Dotenv => {
            strip_dotenv_config_bytes(managed_kind, json_filter, path, raw)
        }
        SyncExtraConfigFormat::Yaml => {
            strip_yaml_config_bytes(managed_kind, json_filter, path, raw)
        }
    }
}

fn merge_managed_config_bytes(
    kind: ManagedConfigKind,
    path: &Path,
    local_bytes: Option<&[u8]>,
    remote_bytes: &[u8],
) -> Result<Vec<u8>, AppError> {
    merge_file_bytes(Some(kind), None, path, local_bytes, remote_bytes)
}

fn merge_file_bytes(
    managed_kind: Option<ManagedConfigKind>,
    json_filter: Option<&SyncExtraJsonFilter>,
    path: &Path,
    local_bytes: Option<&[u8]>,
    remote_bytes: &[u8],
) -> Result<Vec<u8>, AppError> {
    let format = resolve_config_format(path, managed_kind).ok_or_else(|| {
        json_config_shape_error(
            path,
            managed_kind.is_some(),
            "该文件类型不支持字段筛选",
            "field filtering is not supported for this file format",
        )
    })?;
    match format {
        SyncExtraConfigFormat::Json => {
            merge_json_config_bytes(managed_kind, json_filter, path, local_bytes, remote_bytes)
        }
        SyncExtraConfigFormat::Jsonc => {
            merge_jsonc_config_bytes(managed_kind, json_filter, path, local_bytes, remote_bytes)
        }
        SyncExtraConfigFormat::Toml => {
            merge_toml_config_bytes(managed_kind, json_filter, path, local_bytes, remote_bytes)
        }
        SyncExtraConfigFormat::Dotenv => {
            merge_dotenv_config_bytes(managed_kind, json_filter, path, local_bytes, remote_bytes)
        }
        SyncExtraConfigFormat::Yaml => {
            merge_yaml_config_bytes(managed_kind, json_filter, path, local_bytes, remote_bytes)
        }
    }
}

fn serialize_pretty_json_deterministic(doc: &Value) -> Result<Vec<u8>, AppError> {
    let mut out =
        serde_json::to_vec_pretty(doc).map_err(|e| AppError::JsonSerialize { source: e })?;
    out.push(b'\n');
    Ok(out)
}

fn has_non_whitespace_bytes(bytes: Option<&[u8]>) -> bool {
    bytes.is_some_and(|raw| {
        let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw);
        !raw.iter().all(u8::is_ascii_whitespace)
    })
}

fn serialize_json_preserving_local_style(
    path: &Path,
    doc: &Value,
    local_bytes: Option<&[u8]>,
    local_style: &patch_json::JsonStyle,
    is_managed: bool,
) -> Result<Vec<u8>, AppError> {
    if has_non_whitespace_bytes(local_bytes) {
        patch_json::serialize(path, doc, local_style)
            .map_err(|e| json_config_error(path, is_managed, e))
    } else {
        serialize_pretty_json_deterministic(doc)
    }
}

fn is_claude_managed_top(key: &str) -> bool {
    floor::claude_floor_top(key)
}

fn is_claude_managed_env(key: &str) -> bool {
    floor::claude_floor_env(key) || floor::claude_exclusive_env(key)
}

fn is_agy_managed_top(key: &str) -> bool {
    floor::agy_floor_top(key) || floor::AGY_EXCLUSIVE_TOP.contains(&key)
}

fn is_claude_env_root(kind: Option<ManagedConfigKind>, path: &[String]) -> bool {
    kind == Some(ManagedConfigKind::ClaudeSettingsJson) && path.len() == 1 && path[0] == "env"
}

fn json_path_starts_with(path: &[String], prefix: &[&str]) -> bool {
    path.len() >= prefix.len()
        && prefix
            .iter()
            .enumerate()
            .all(|(index, segment)| path[index] == *segment)
}

fn json_path_is_strict_prefix_of(path: &[String], target: &[&str]) -> bool {
    path.len() < target.len()
        && path
            .iter()
            .enumerate()
            .all(|(index, segment)| target[index] == segment.as_str())
}

fn is_managed_json_path(kind: Option<ManagedConfigKind>, path: &[String]) -> bool {
    let Some((first, rest)) = path.split_first() else {
        return false;
    };
    match kind {
        Some(ManagedConfigKind::ClaudeSettingsJson) => {
            if first == "env" {
                rest.first().is_some_and(|key| is_claude_managed_env(key))
            } else {
                is_claude_managed_top(first)
            }
        }
        Some(ManagedConfigKind::GeminiSettingsJson) => {
            first == "mcpServers"
                || floor::GEMINI_FLOOR_SETTINGS
                    .iter()
                    .any(|managed| json_path_starts_with(path, managed))
        }
        Some(ManagedConfigKind::AgyConfigJson) => is_agy_managed_top(first),
        Some(ManagedConfigKind::QoderSettingsJson) => {
            matches!(first.as_str(), "mcpServers" | "providers")
                || json_path_starts_with(path, &["model", "name"])
        }
        Some(ManagedConfigKind::OpenCodeConfigJson | ManagedConfigKind::OpenCodeConfigJsonc) => {
            matches!(first.as_str(), "mcp" | "provider" | "providers" | "model")
        }
        Some(ManagedConfigKind::OpenClawConfigJson5) => {
            json_path_starts_with(path, &["models", "providers"])
        }
        Some(ManagedConfigKind::ZCodeCliConfigJson) => {
            json_path_starts_with(path, &["mcp", "servers"])
        }
        Some(ManagedConfigKind::McpServersJson | ManagedConfigKind::McpServersJsonc) => {
            first == "mcpServers"
        }
        Some(ManagedConfigKind::StepCodeModelsJson) => first == "providers",
        _ => false,
    }
}

fn has_managed_json_descendant(kind: Option<ManagedConfigKind>, path: &[String]) -> bool {
    match kind {
        Some(ManagedConfigKind::ClaudeSettingsJson) => path.len() == 1 && path[0] == "env",
        Some(ManagedConfigKind::GeminiSettingsJson) => floor::GEMINI_FLOOR_SETTINGS
            .iter()
            .any(|managed| json_path_is_strict_prefix_of(path, managed)),
        Some(ManagedConfigKind::QoderSettingsJson) => {
            json_path_is_strict_prefix_of(path, &["model", "name"])
        }
        Some(ManagedConfigKind::OpenClawConfigJson5) => {
            json_path_is_strict_prefix_of(path, &["models", "providers"])
        }
        Some(ManagedConfigKind::ZCodeCliConfigJson) => {
            json_path_is_strict_prefix_of(path, &["mcp", "servers"])
        }
        _ => false,
    }
}

fn json_path_matches_any_prefix(path: &[String], rules: &[Vec<String>]) -> bool {
    rules
        .iter()
        .any(|rule| path.len() >= rule.len() && path[..rule.len()] == rule[..])
}

fn json_path_is_strict_ancestor_of_any(path: &[String], rules: &[Vec<String>]) -> bool {
    rules
        .iter()
        .any(|rule| path.len() < rule.len() && rule[..path.len()] == path[..])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonSyncScope {
    SyncAll,
    KeepLocal,
    Mixed,
}

/// 统一计算某结构化配置路径的同步归属：受控托管字段优先级始终高于用户筛选规则。
fn classify_structured_scope(
    is_managed: bool,
    has_managed_descendant: bool,
    filter: Option<&SyncExtraJsonFilter>,
    path: &[String],
) -> JsonSyncScope {
    if is_managed {
        return JsonSyncScope::KeepLocal;
    }

    let user_scope = match filter {
        None => JsonSyncScope::SyncAll,
        Some(SyncExtraJsonFilter {
            mode: SyncExtraJsonFilterMode::Exclude,
            paths,
        }) => {
            if json_path_matches_any_prefix(path, paths) {
                JsonSyncScope::KeepLocal
            } else if json_path_is_strict_ancestor_of_any(path, paths) {
                JsonSyncScope::Mixed
            } else {
                JsonSyncScope::SyncAll
            }
        }
        Some(SyncExtraJsonFilter {
            mode: SyncExtraJsonFilterMode::Include,
            paths,
        }) => {
            if json_path_matches_any_prefix(path, paths) {
                JsonSyncScope::SyncAll
            } else if json_path_is_strict_ancestor_of_any(path, paths) {
                JsonSyncScope::Mixed
            } else {
                JsonSyncScope::KeepLocal
            }
        }
    };

    match user_scope {
        JsonSyncScope::KeepLocal => JsonSyncScope::KeepLocal,
        JsonSyncScope::Mixed => JsonSyncScope::Mixed,
        JsonSyncScope::SyncAll => {
            if has_managed_descendant {
                JsonSyncScope::Mixed
            } else {
                JsonSyncScope::SyncAll
            }
        }
    }
}

fn classify_json_scope(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    path: &[String],
) -> JsonSyncScope {
    classify_structured_scope(
        is_managed_json_path(kind, path),
        has_managed_json_descendant(kind, path),
        filter,
        path,
    )
}

fn classify_top_level_scope(
    is_managed: bool,
    filter: Option<&SyncExtraJsonFilter>,
    key: &str,
) -> JsonSyncScope {
    if is_managed {
        return JsonSyncScope::KeepLocal;
    }
    match filter {
        None => JsonSyncScope::SyncAll,
        Some(SyncExtraJsonFilter {
            mode: SyncExtraJsonFilterMode::Exclude,
            paths,
        }) => {
            if paths
                .iter()
                .any(|rule| rule.len() == 1 && rule[0].as_str() == key)
            {
                JsonSyncScope::KeepLocal
            } else {
                JsonSyncScope::SyncAll
            }
        }
        Some(SyncExtraJsonFilter {
            mode: SyncExtraJsonFilterMode::Include,
            paths,
        }) => {
            if paths
                .iter()
                .any(|rule| rule.len() == 1 && rule[0].as_str() == key)
            {
                JsonSyncScope::SyncAll
            } else {
                JsonSyncScope::KeepLocal
            }
        }
    }
}

fn validate_claude_env_shape(path: &Path, doc: &Value) -> Result<(), AppError> {
    if let Some(env) = doc.get("env") {
        if !env.is_object() && !env.is_null() {
            return Err(managed_config_shape_error(
                path,
                "env 字段必须是 JSON 对象",
                "env must be a JSON object",
            ));
        }
    }
    Ok(())
}

fn strip_json_map(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    map: &mut Map<String, Value>,
    path_buf: &mut Vec<String>,
) {
    let keys: Vec<String> = map.keys().cloned().collect();
    let is_include = filter.is_some_and(|f| f.mode == SyncExtraJsonFilterMode::Include);

    for key in keys {
        path_buf.push(key.clone());
        match classify_json_scope(kind, filter, path_buf) {
            JsonSyncScope::SyncAll => {}
            JsonSyncScope::KeepLocal => {
                map.shift_remove(&key);
            }
            JsonSyncScope::Mixed => {
                let remove_key = match map.get_mut(&key) {
                    Some(Value::Object(child_map)) => {
                        let was_empty = child_map.is_empty();
                        strip_json_map(kind, filter, child_map, path_buf);
                        if child_map.is_empty() {
                            !was_empty || is_include || is_claude_env_root(kind, path_buf)
                        } else {
                            false
                        }
                    }
                    Some(Value::Null) => true,
                    Some(_) => is_include || has_managed_json_descendant(kind, path_buf),
                    None => false,
                };
                if remove_key {
                    map.shift_remove(&key);
                }
            }
        }
        path_buf.pop();
    }
}

fn build_stripped_remote_object(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    remote_obj: &Map<String, Value>,
    path_buf: &mut Vec<String>,
) -> Option<Map<String, Value>> {
    let is_include = filter.is_some_and(|f| f.mode == SyncExtraJsonFilterMode::Include);
    let was_empty = remote_obj.is_empty();
    let mut cloned = remote_obj.clone();
    strip_json_map(kind, filter, &mut cloned, path_buf);
    if cloned.is_empty() && (!was_empty || is_include || is_claude_env_root(kind, path_buf)) {
        None
    } else {
        Some(cloned)
    }
}

fn object_has_keep_local_content(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    map: &Map<String, Value>,
    path_buf: &mut Vec<String>,
) -> bool {
    for (key, value) in map {
        path_buf.push(key.clone());
        let has_protected = match classify_json_scope(kind, filter, path_buf) {
            JsonSyncScope::KeepLocal => true,
            JsonSyncScope::SyncAll => false,
            JsonSyncScope::Mixed => match value {
                Value::Object(child) => {
                    object_has_keep_local_content(kind, filter, child, path_buf)
                }
                _ => false,
            },
        };
        path_buf.pop();
        if has_protected {
            return true;
        }
    }
    false
}

enum MixedLocalAction {
    Keep,
    Remove,
    Replace(Value),
}

fn merge_json_map(
    file_path: &Path,
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    local_map: &mut Map<String, Value>,
    remote_map: &Map<String, Value>,
    path_buf: &mut Vec<String>,
) -> Result<(), AppError> {
    let is_include = filter.is_some_and(|f| f.mode == SyncExtraJsonFilterMode::Include);
    let local_keys: Vec<String> = local_map.keys().cloned().collect();
    let original_local_keys: HashSet<String> = local_keys.iter().cloned().collect();

    for key in local_keys {
        path_buf.push(key.clone());
        match classify_json_scope(kind, filter, path_buf) {
            JsonSyncScope::KeepLocal => {}
            JsonSyncScope::SyncAll => match remote_map.get(&key) {
                Some(remote_val) => {
                    if let Some(slot) = local_map.get_mut(&key) {
                        *slot = remote_val.clone();
                    }
                }
                None => {
                    local_map.shift_remove(&key);
                }
            },
            JsonSyncScope::Mixed => {
                let remote_val = remote_map.get(&key);
                let action = match (local_map.get_mut(&key), remote_val) {
                    (Some(Value::Object(local_child)), Some(Value::Object(remote_child))) => {
                        let remote_was_empty = remote_child.is_empty();
                        merge_json_map(
                            file_path,
                            kind,
                            filter,
                            local_child,
                            remote_child,
                            path_buf,
                        )?;
                        if local_child.is_empty()
                            && (!remote_was_empty
                                || is_include
                                || is_claude_env_root(kind, path_buf))
                        {
                            MixedLocalAction::Remove
                        } else {
                            MixedLocalAction::Keep
                        }
                    }
                    (Some(Value::Object(local_child)), None) => {
                        let empty_remote = Map::new();
                        merge_json_map(
                            file_path,
                            kind,
                            filter,
                            local_child,
                            &empty_remote,
                            path_buf,
                        )?;
                        if local_child.is_empty() {
                            MixedLocalAction::Remove
                        } else {
                            MixedLocalAction::Keep
                        }
                    }
                    (Some(Value::Object(local_child)), Some(remote_non_obj)) => {
                        if is_include || remote_non_obj.is_null() {
                            let empty_remote = Map::new();
                            merge_json_map(
                                file_path,
                                kind,
                                filter,
                                local_child,
                                &empty_remote,
                                path_buf,
                            )?;
                            if local_child.is_empty() {
                                MixedLocalAction::Remove
                            } else {
                                MixedLocalAction::Keep
                            }
                        } else if object_has_keep_local_content(kind, filter, local_child, path_buf)
                        {
                            let joined = path_buf.join(".");
                            return Err(json_config_shape_error(
                                file_path,
                                kind.is_some(),
                                &format!(
                                    "远端字段 {joined} 不是 JSON 对象，无法保留本地受保护子字段"
                                ),
                                &format!(
                                    "remote field {joined} is not a JSON object and would overwrite protected local subkeys"
                                ),
                            ));
                        } else {
                            MixedLocalAction::Replace(remote_non_obj.clone())
                        }
                    }
                    (Some(Value::Null), Some(Value::Object(remote_child))) => {
                        match build_stripped_remote_object(kind, filter, remote_child, path_buf) {
                            Some(obj) => MixedLocalAction::Replace(Value::Object(obj)),
                            None => MixedLocalAction::Remove,
                        }
                    }
                    (Some(Value::Null), None) => MixedLocalAction::Remove,
                    (Some(Value::Null), Some(remote_non_obj)) => {
                        if is_include || remote_non_obj.is_null() {
                            MixedLocalAction::Remove
                        } else {
                            MixedLocalAction::Replace(remote_non_obj.clone())
                        }
                    }
                    (Some(_local_non_obj), Some(Value::Object(remote_child))) => {
                        let stripped =
                            build_stripped_remote_object(kind, filter, remote_child, path_buf);
                        if is_include {
                            if stripped.is_some() {
                                let joined = path_buf.join(".");
                                return Err(json_config_shape_error(
                                    file_path,
                                    kind.is_some(),
                                    &format!(
                                        "本地字段 {joined} 不是 JSON 对象，无法合并选中的嵌套字段"
                                    ),
                                    &format!(
                                        "local field {joined} is not a JSON object and cannot merge included nested fields"
                                    ),
                                ));
                            }
                            MixedLocalAction::Keep
                        } else {
                            match stripped {
                                Some(obj) => MixedLocalAction::Replace(Value::Object(obj)),
                                None => MixedLocalAction::Remove,
                            }
                        }
                    }
                    (Some(_local_non_obj), None) => {
                        if is_include {
                            MixedLocalAction::Keep
                        } else {
                            MixedLocalAction::Remove
                        }
                    }
                    (Some(_local_non_obj), Some(remote_non_obj)) => {
                        if is_include {
                            MixedLocalAction::Keep
                        } else if remote_non_obj.is_null() {
                            MixedLocalAction::Remove
                        } else {
                            MixedLocalAction::Replace(remote_non_obj.clone())
                        }
                    }
                    (None, _) => MixedLocalAction::Keep,
                };
                match action {
                    MixedLocalAction::Keep => {}
                    MixedLocalAction::Remove => {
                        local_map.shift_remove(&key);
                    }
                    MixedLocalAction::Replace(value) => {
                        local_map.insert(key, value);
                    }
                }
            }
        }
        path_buf.pop();
    }

    for (key, remote_val) in remote_map {
        if original_local_keys.contains(key) {
            continue;
        }
        path_buf.push(key.clone());
        match classify_json_scope(kind, filter, path_buf) {
            JsonSyncScope::KeepLocal => {}
            JsonSyncScope::SyncAll => {
                local_map.insert(key.clone(), remote_val.clone());
            }
            JsonSyncScope::Mixed => match remote_val {
                Value::Object(remote_child) => {
                    if let Some(obj) =
                        build_stripped_remote_object(kind, filter, remote_child, path_buf)
                    {
                        local_map.insert(key.clone(), Value::Object(obj));
                    }
                }
                Value::Null => {}
                other => {
                    if !is_include && !has_managed_json_descendant(kind, path_buf) {
                        local_map.insert(key.clone(), other.clone());
                    }
                }
            },
        }
        path_buf.pop();
    }

    Ok(())
}

fn strip_json_config_bytes(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    path: &Path,
    raw: &[u8],
) -> Result<Vec<u8>, AppError> {
    let (mut doc, _) = patch_json::parse(path, Some(raw))
        .map_err(|e| json_config_error(path, kind.is_some(), e))?;
    if kind == Some(ManagedConfigKind::ClaudeSettingsJson) {
        validate_claude_env_shape(path, &doc)?;
    }
    let root = doc.as_object_mut().ok_or_else(|| {
        json_config_shape_error(
            path,
            kind.is_some(),
            "顶层必须是 JSON 对象",
            "top-level value must be a JSON object",
        )
    })?;

    let mut path_buf = Vec::new();
    strip_json_map(kind, filter, root, &mut path_buf);
    serialize_pretty_json_deterministic(&doc)
}

fn merge_json_config_bytes(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    path: &Path,
    local_bytes: Option<&[u8]>,
    remote_bytes: &[u8],
) -> Result<Vec<u8>, AppError> {
    let (mut local_doc, local_style) = patch_json::parse(path, local_bytes)
        .map_err(|e| json_config_error(path, kind.is_some(), e))?;
    let (remote_doc, _) = patch_json::parse(path, Some(remote_bytes))
        .map_err(|e| json_config_error(path, kind.is_some(), e))?;
    if kind == Some(ManagedConfigKind::ClaudeSettingsJson) {
        validate_claude_env_shape(path, &local_doc)?;
        validate_claude_env_shape(path, &remote_doc)?;
    }

    let remote_root = remote_doc.as_object().ok_or_else(|| {
        json_config_shape_error(
            path,
            kind.is_some(),
            "顶层必须是 JSON 对象",
            "top-level value must be a JSON object",
        )
    })?;
    let local_root = local_doc.as_object_mut().ok_or_else(|| {
        json_config_shape_error(
            path,
            kind.is_some(),
            "顶层必须是 JSON 对象",
            "top-level value must be a JSON object",
        )
    })?;

    let mut path_buf = Vec::new();
    merge_json_map(path, kind, filter, local_root, remote_root, &mut path_buf)?;
    serialize_json_preserving_local_style(
        path,
        &local_doc,
        local_bytes,
        &local_style,
        kind.is_some(),
    )
}

fn parse_jsonc_bytes(path: &Path, raw: &[u8], is_managed: bool) -> Result<JsoncDocument, AppError> {
    let text = std::str::from_utf8(raw).map_err(|e| json_config_error(path, is_managed, e))?;
    let without_bom = text.strip_prefix('\u{feff}').unwrap_or(text);
    JsoncDocument::parse(without_bom).map_err(|e| json_config_error(path, is_managed, e))
}

fn strip_jsonc_config_bytes(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    path: &Path,
    raw: &[u8],
) -> Result<Vec<u8>, AppError> {
    if !has_non_whitespace_bytes(Some(raw)) {
        return Ok(b"{}\n".to_vec());
    }
    let doc = parse_jsonc_bytes(path, raw, kind.is_some())?;
    let mut desired = doc.value().clone();
    let root = desired.as_object_mut().ok_or_else(|| {
        json_config_shape_error(
            path,
            kind.is_some(),
            "顶层必须是 JSON 对象",
            "top-level value must be a JSON object",
        )
    })?;

    let mut path_buf = Vec::new();
    strip_json_map(kind, filter, root, &mut path_buf);
    serialize_pretty_json_deterministic(&desired)
}

fn merge_jsonc_config_bytes(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    path: &Path,
    local_bytes: Option<&[u8]>,
    remote_bytes: &[u8],
) -> Result<Vec<u8>, AppError> {
    let raw_local_text = match local_bytes {
        Some(bytes) => {
            std::str::from_utf8(bytes).map_err(|e| json_config_error(path, kind.is_some(), e))?
        }
        None => "",
    };
    let (local_bom, local_no_bom) = match raw_local_text.strip_prefix('\u{feff}') {
        Some(rest) => (true, rest),
        None => (false, raw_local_text),
    };
    let local_crlf = local_no_bom.contains("\r\n");
    let has_local = has_non_whitespace_bytes(local_bytes);
    let has_remote = has_non_whitespace_bytes(Some(remote_bytes));

    let wrap_bom = |mut content: String, force_crlf: bool| -> Vec<u8> {
        if force_crlf {
            content = content.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        let mut out = if local_bom {
            "\u{feff}".as_bytes().to_vec()
        } else {
            Vec::new()
        };
        out.extend_from_slice(content.as_bytes());
        out
    };

    if !has_local && !has_remote {
        return Ok(wrap_bom("{}\n".to_string(), local_crlf));
    }

    if has_local {
        let mut local_doc = JsoncDocument::parse(local_no_bom)
            .map_err(|e| json_config_error(path, kind.is_some(), e))?;
        let remote_val = if has_remote {
            parse_jsonc_bytes(path, remote_bytes, kind.is_some())?
                .value()
                .clone()
        } else {
            Value::Object(Map::new())
        };
        let remote_root = remote_val.as_object().ok_or_else(|| {
            json_config_shape_error(
                path,
                kind.is_some(),
                "顶层必须是 JSON 对象",
                "top-level value must be a JSON object",
            )
        })?;
        let mut desired = local_doc.value().clone();
        let desired_root = desired.as_object_mut().ok_or_else(|| {
            json_config_shape_error(
                path,
                kind.is_some(),
                "顶层必须是 JSON 对象",
                "top-level value must be a JSON object",
            )
        })?;

        let mut path_buf = Vec::new();
        merge_json_map(path, kind, filter, desired_root, remote_root, &mut path_buf)?;
        local_doc
            .apply(&desired)
            .map_err(|e| json_config_error(path, kind.is_some(), e))?;
        let merged = local_doc
            .validated_source()
            .map_err(|e| json_config_error(path, kind.is_some(), e))?;
        Ok(wrap_bom(merged, false))
    } else {
        let remote_doc = parse_jsonc_bytes(path, remote_bytes, kind.is_some())?;
        let remote_root = remote_doc.value().as_object().ok_or_else(|| {
            json_config_shape_error(
                path,
                kind.is_some(),
                "顶层必须是 JSON 对象",
                "top-level value must be a JSON object",
            )
        })?;
        let mut desired = Value::Object(Map::new());
        let desired_root = desired.as_object_mut().expect("object");
        let mut path_buf = Vec::new();
        merge_json_map(path, kind, filter, desired_root, remote_root, &mut path_buf)?;
        let serialized = String::from_utf8(serialize_pretty_json_deterministic(&desired)?)
            .map_err(|e| json_config_error(path, kind.is_some(), e))?;
        Ok(wrap_bom(serialized, local_crlf))
    }
}

fn parse_dotenv_key_and_value(raw: &str) -> Option<(&str, &str)> {
    let line = raw.trim_start();
    if line.starts_with('#') {
        return None;
    }
    let line = line
        .strip_prefix("export")
        .filter(|rest| rest.starts_with([' ', '\t']))
        .map(str::trim_start)
        .unwrap_or(line);
    let (key, val) = line.split_once('=')?;
    let key = key.trim();
    (!key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then_some((key, val))
}

fn split_dotenv_value_and_comment(raw_val: &str) -> (&str, &str) {
    let leading_ws = raw_val.len() - raw_val.trim_start().len();
    let trimmed_start = &raw_val[leading_ws..];
    let bytes = trimmed_start.as_bytes();

    if let Some(&quote) = bytes.first().filter(|&&b| b == b'\'' || b == b'"') {
        let mut escaped = false;
        for (rel_idx, &byte) in bytes.iter().enumerate().skip(1) {
            if escaped {
                escaped = false;
                continue;
            }
            if quote == b'"' && byte == b'\\' {
                escaped = true;
                continue;
            }
            if byte == quote {
                let end_pos = leading_ws + rel_idx + 1;
                let rest = &raw_val[end_pos..];
                if rest.trim_start().starts_with('#') {
                    return (&raw_val[leading_ws..end_pos], rest);
                }
                return (raw_val.trim(), "");
            }
        }
        return (raw_val.trim(), "");
    }

    let raw_bytes = raw_val.as_bytes();
    let mut prev_ws = false;
    for (idx, &byte) in raw_bytes.iter().enumerate() {
        if byte == b'#' && prev_ws {
            let val_part = raw_val[..idx].trim_end();
            let comment_start = val_part.len();
            return (val_part.trim_start(), &raw_val[comment_start..]);
        }
        prev_ws = byte.is_ascii_whitespace();
    }
    (raw_val.trim(), "")
}

fn unquote_dotenv_preview(raw: &str) -> &str {
    let (trimmed, _) = split_dotenv_value_and_comment(raw);
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

fn is_managed_dotenv_key(kind: Option<ManagedConfigKind>, key: &str) -> bool {
    kind == Some(ManagedConfigKind::GeminiDotenv) && floor::gemini_floor_env(key)
}

fn split_dotenv_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    text.strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect()
}

fn collect_pure_dotenv_sync_entries(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    text: &str,
) -> (Vec<String>, HashMap<String, String>) {
    let mut order: Vec<String> = Vec::new();
    let mut map: HashMap<String, String> = HashMap::new();
    for line in split_dotenv_lines(text) {
        if let Some((key, raw_val)) = parse_dotenv_key_and_value(&line) {
            if classify_top_level_scope(is_managed_dotenv_key(kind, key), filter, key)
                == JsonSyncScope::SyncAll
            {
                let (pure_val, _) = split_dotenv_value_and_comment(raw_val);
                if !map.contains_key(key) {
                    order.push(key.to_string());
                }
                map.insert(key.to_string(), pure_val.to_string());
            }
        }
    }
    (order, map)
}

fn format_local_dotenv_updated_line(local_line: &str, key: &str, new_pure_val: &str) -> String {
    let leading_len = local_line.len() - local_line.trim_start().len();
    let leading = &local_line[..leading_len];
    let after_leading = &local_line[leading_len..];
    let export_prefix = after_leading
        .strip_prefix("export")
        .filter(|rest| rest.starts_with([' ', '\t']))
        .map(|rest| {
            let ws_len = rest.len() - rest.trim_start().len();
            &after_leading[..6 + ws_len]
        })
        .unwrap_or("");
    let local_comment = parse_dotenv_key_and_value(local_line)
        .map(|(_, raw_val)| split_dotenv_value_and_comment(raw_val).1)
        .unwrap_or("");
    format!("{leading}{export_prefix}{key}={new_pure_val}{local_comment}")
}

fn strip_dotenv_config_bytes(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    path: &Path,
    raw: &[u8],
) -> Result<Vec<u8>, AppError> {
    let text = std::str::from_utf8(raw).map_err(|e| json_config_error(path, kind.is_some(), e))?;
    let without_bom = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (order, map) = collect_pure_dotenv_sync_entries(kind, filter, without_bom);
    if order.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = order
        .into_iter()
        .map(|key| {
            let val = map.get(&key).map(String::as_str).unwrap_or("");
            format!("{key}={val}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    out.push('\n');
    Ok(out.into_bytes())
}

fn merge_dotenv_config_bytes(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    path: &Path,
    local_bytes: Option<&[u8]>,
    remote_bytes: &[u8],
) -> Result<Vec<u8>, AppError> {
    let raw_local_text = match local_bytes {
        Some(bytes) => {
            std::str::from_utf8(bytes).map_err(|e| json_config_error(path, kind.is_some(), e))?
        }
        None => "",
    };
    let (local_bom, local_text) = match raw_local_text.strip_prefix('\u{feff}') {
        Some(rest) => (true, rest),
        None => (false, raw_local_text),
    };
    let crlf = local_text.contains("\r\n");
    let trailing_newline =
        local_bytes.is_none() || local_text.is_empty() || local_text.ends_with('\n');
    let has_local = has_non_whitespace_bytes(local_bytes);

    let raw_remote_text = std::str::from_utf8(remote_bytes)
        .map_err(|e| json_config_error(path, kind.is_some(), e))?;
    let remote_no_bom = raw_remote_text
        .strip_prefix('\u{feff}')
        .unwrap_or(raw_remote_text);
    let (remote_order, remote_sync_map) =
        collect_pure_dotenv_sync_entries(kind, filter, remote_no_bom);

    let merged_lines = if !has_local {
        remote_order
            .into_iter()
            .map(|key| {
                let val = remote_sync_map.get(&key).map(String::as_str).unwrap_or("");
                format!("{key}={val}")
            })
            .collect()
    } else {
        let mut consumed: HashSet<String> = HashSet::new();
        let mut lines = Vec::new();
        for line in split_dotenv_lines(local_text) {
            match parse_dotenv_key_and_value(&line) {
                None => lines.push(line),
                Some((key, _)) => {
                    match classify_top_level_scope(is_managed_dotenv_key(kind, key), filter, key) {
                        JsonSyncScope::KeepLocal => lines.push(line),
                        JsonSyncScope::SyncAll | JsonSyncScope::Mixed => {
                            if let Some(remote_val) = remote_sync_map.get(key) {
                                if consumed.insert(key.to_string()) {
                                    lines.push(format_local_dotenv_updated_line(
                                        &line, key, remote_val,
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        for key in remote_order {
            if !consumed.contains(&key) {
                if let Some(remote_val) = remote_sync_map.get(&key) {
                    lines.push(format!("{key}={remote_val}"));
                }
            }
        }
        lines
    };

    if merged_lines.is_empty() {
        return Ok(if local_bom {
            "\u{feff}".as_bytes().to_vec()
        } else {
            Vec::new()
        });
    }
    let separator = if crlf { "\r\n" } else { "\n" };
    let mut out = if local_bom {
        String::from("\u{feff}")
    } else {
        String::new()
    };
    out.push_str(&merged_lines.join(separator));
    if trailing_newline {
        out.push_str(separator);
    }
    Ok(out.into_bytes())
}

fn normalize_toml_line_endings(text: String, crlf: bool) -> Vec<u8> {
    let lf = text.replace("\r\n", "\n");
    if crlf {
        lf.replace('\n', "\r\n").into_bytes()
    } else {
        lf.into_bytes()
    }
}

fn clean_toml_value_for_sync(value: &TomlValue) -> TomlValue {
    match value {
        TomlValue::InlineTable(inline) => {
            let mut out = InlineTable::new();
            for (k, v) in inline.iter() {
                out.insert(k, clean_toml_value_for_sync(v));
            }
            out.fmt();
            TomlValue::InlineTable(out)
        }
        TomlValue::Array(arr) => {
            let mut out = Array::new();
            for elem in arr.iter() {
                out.push(clean_toml_value_for_sync(elem));
            }
            out.fmt();
            TomlValue::Array(out)
        }
        other => {
            let mut cloned = other.clone();
            cloned.decor_mut().clear();
            cloned
        }
    }
}

fn copy_toml_table_without_positions(source: &Table) -> Table {
    let mut table = Table::new();
    let only_subtables = !source.is_empty()
        && source
            .iter()
            .all(|(_, item)| matches!(item, Item::Table(_) | Item::ArrayOfTables(_)));
    table.set_implicit(only_subtables);
    for (key, item) in source.iter() {
        let copied = copy_toml_item_without_positions(item);
        if !copied.is_none() {
            table.insert(key, copied);
        }
    }
    table
}

fn copy_toml_item_without_positions(item: &Item) -> Item {
    match item {
        Item::Value(value) => Item::Value(clean_toml_value_for_sync(value)),
        Item::Table(sub) => Item::Table(copy_toml_table_without_positions(sub)),
        Item::ArrayOfTables(array) => {
            let mut copy = ArrayOfTables::new();
            for sub in array.iter() {
                copy.push(copy_toml_table_without_positions(sub));
            }
            Item::ArrayOfTables(copy)
        }
        Item::None => Item::None,
    }
}

fn build_pure_toml_document(source: &Table) -> DocumentMut {
    let mut out_doc = DocumentMut::new();
    for (key, item) in source.iter() {
        let cleaned = copy_toml_item_without_positions(item);
        if !cleaned.is_none() {
            out_doc.as_table_mut().insert(key, cleaned);
        }
    }
    out_doc
}

fn toml_table_to_inline_table(table: &Table) -> Option<InlineTable> {
    let mut inline = InlineTable::new();
    for (key, item) in table.iter() {
        match item {
            Item::Value(val) => {
                inline.insert(key, clean_toml_value_for_sync(val));
            }
            Item::Table(sub) => {
                let nested = toml_table_to_inline_table(sub)?;
                inline.insert(key, TomlValue::InlineTable(nested));
            }
            Item::ArrayOfTables(_) => return None,
            Item::None => {}
        }
    }
    inline.fmt();
    Some(inline)
}

fn is_toml_managed_top(kind: ManagedConfigKind, key: &str) -> bool {
    match kind {
        ManagedConfigKind::CodexConfigToml => {
            floor::CODEX_FLOOR_TOP.contains(&key)
                || floor::CODEX_EXCLUSIVE_TOP.contains(&key)
                || matches!(key, "model_providers" | "mcp_servers")
        }
        ManagedConfigKind::GrokConfigToml => matches!(key, "model" | "mcp_servers"),
        ManagedConfigKind::KimiConfigToml => {
            matches!(key, "providers" | "models" | "default_model")
        }
        ManagedConfigKind::StepCodeConfigToml => {
            matches!(key, "defaultProvider" | "defaultModel" | "mcp_servers")
        }
        _ => false,
    }
}

fn toml_managed_nested(kind: ManagedConfigKind) -> &'static [&'static [&'static str]] {
    const GROK_NESTED: &[&[&str]] = &[&["models", "default"]];
    match kind {
        ManagedConfigKind::CodexConfigToml => floor::CODEX_FLOOR_NESTED,
        ManagedConfigKind::GrokConfigToml => GROK_NESTED,
        _ => &[],
    }
}

fn is_managed_toml_path(kind: Option<ManagedConfigKind>, path: &[String]) -> bool {
    let Some(kind) = kind else {
        return false;
    };
    let Some(first) = path.first() else {
        return false;
    };
    is_toml_managed_top(kind, first)
        || toml_managed_nested(kind)
            .iter()
            .any(|managed| json_path_starts_with(path, managed))
}

fn has_managed_toml_descendant(kind: Option<ManagedConfigKind>, path: &[String]) -> bool {
    let Some(kind) = kind else {
        return false;
    };
    toml_managed_nested(kind)
        .iter()
        .any(|managed| json_path_is_strict_prefix_of(path, managed))
}

fn classify_toml_scope(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    path: &[String],
) -> JsonSyncScope {
    classify_structured_scope(
        is_managed_toml_path(kind, path),
        has_managed_toml_descendant(kind, path),
        filter,
        path,
    )
}

fn strip_toml_table(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    table: &mut dyn TableLike,
    path_buf: &mut Vec<String>,
) {
    let keys: Vec<String> = table.iter().map(|(k, _)| k.to_string()).collect();
    let is_include = filter.is_some_and(|f| f.mode == SyncExtraJsonFilterMode::Include);

    for key in keys {
        path_buf.push(key.clone());
        match classify_toml_scope(kind, filter, path_buf) {
            JsonSyncScope::SyncAll => {}
            JsonSyncScope::KeepLocal => {
                table.remove(&key);
            }
            JsonSyncScope::Mixed => {
                let remove_key = match table.get_mut(&key) {
                    Some(item) => match item.as_table_like_mut() {
                        Some(child) => {
                            let was_empty = child.is_empty();
                            strip_toml_table(kind, filter, child, path_buf);
                            child.is_empty() && (!was_empty || is_include)
                        }
                        None => is_include || has_managed_toml_descendant(kind, path_buf),
                    },
                    None => false,
                };
                if remove_key {
                    table.remove(&key);
                }
            }
        }
        path_buf.pop();
    }
}

fn build_stripped_remote_toml_item(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    remote_item: &Item,
    path_buf: &mut Vec<String>,
) -> Option<Item> {
    let is_include = filter.is_some_and(|f| f.mode == SyncExtraJsonFilterMode::Include);
    let was_empty = remote_item
        .as_table_like()
        .is_some_and(|table| table.is_empty());
    let mut cloned = copy_toml_item_without_positions(remote_item);
    let child = cloned.as_table_like_mut()?;
    strip_toml_table(kind, filter, child, path_buf);
    if child.is_empty() && (!was_empty || is_include) {
        None
    } else {
        Some(cloned)
    }
}

fn toml_table_has_keep_local_content(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    table: &dyn TableLike,
    path_buf: &mut Vec<String>,
) -> bool {
    for (key, item) in table.iter() {
        if item.is_none() {
            continue;
        }
        path_buf.push(key.to_string());
        let has_local = match classify_toml_scope(kind, filter, path_buf) {
            JsonSyncScope::KeepLocal => true,
            JsonSyncScope::SyncAll => false,
            JsonSyncScope::Mixed => match item.as_table_like() {
                Some(child) => toml_table_has_keep_local_content(kind, filter, child, path_buf),
                None => filter.is_some_and(|f| f.mode == SyncExtraJsonFilterMode::Include),
            },
        };
        path_buf.pop();
        if has_local {
            return true;
        }
    }
    false
}

fn toml_values_semantically_equal(a: &TomlValue, b: &TomlValue) -> bool {
    match (a, b) {
        (TomlValue::String(x), TomlValue::String(y)) => x.value() == y.value(),
        (TomlValue::Integer(x), TomlValue::Integer(y)) => x.value() == y.value(),
        (TomlValue::Float(x), TomlValue::Float(y)) => x.value().to_bits() == y.value().to_bits(),
        (TomlValue::Boolean(x), TomlValue::Boolean(y)) => x.value() == y.value(),
        (TomlValue::Datetime(x), TomlValue::Datetime(y)) => {
            x.value().to_string() == y.value().to_string()
        }
        (TomlValue::Array(x), TomlValue::Array(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|(xv, yv)| toml_values_semantically_equal(xv, yv))
        }
        (TomlValue::InlineTable(x), TomlValue::InlineTable(y)) => {
            toml_tables_semantically_equal(x, y)
        }
        _ => false,
    }
}

fn toml_tables_semantically_equal(a: &dyn TableLike, b: &dyn TableLike) -> bool {
    let a_count = a.iter().filter(|(_, item)| !item.is_none()).count();
    let b_count = b.iter().filter(|(_, item)| !item.is_none()).count();
    if a_count != b_count {
        return false;
    }
    a.iter()
        .filter(|(_, item)| !item.is_none())
        .all(|(k, a_item)| {
            b.get(k)
                .filter(|item| !item.is_none())
                .is_some_and(|b_item| toml_items_semantically_equal(a_item, b_item))
        })
}

fn toml_items_semantically_equal(a: &Item, b: &Item) -> bool {
    match (a, b) {
        (Item::None, Item::None) => true,
        (Item::Value(x), Item::Value(y)) => toml_values_semantically_equal(x, y),
        (Item::ArrayOfTables(x), Item::ArrayOfTables(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|(xt, yt)| toml_tables_semantically_equal(xt, yt))
        }
        _ => match (a.as_table_like(), b.as_table_like()) {
            (Some(xt), Some(yt)) => toml_tables_semantically_equal(xt, yt),
            _ => false,
        },
    }
}

fn merge_toml_table(
    file_path: &Path,
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    local_table: &mut Table,
    remote_table: &dyn TableLike,
    path_buf: &mut Vec<String>,
) -> Result<(), AppError> {
    let is_include = filter.is_some_and(|f| f.mode == SyncExtraJsonFilterMode::Include);
    let local_keys: Vec<String> = local_table.iter().map(|(k, _)| k.to_string()).collect();
    let original_local_keys: HashSet<String> = local_keys.iter().cloned().collect();

    for key in local_keys {
        path_buf.push(key.clone());
        match classify_toml_scope(kind, filter, path_buf) {
            JsonSyncScope::KeepLocal => {}
            JsonSyncScope::SyncAll => match remote_table.get(&key) {
                Some(remote_item) if !remote_item.is_none() => {
                    let same = local_table.get(&key).is_some_and(|local_item| {
                        toml_items_semantically_equal(local_item, remote_item)
                    });
                    if !same {
                        let both_tables = matches!(
                            (local_table.get(&key), remote_item.as_table_like()),
                            (Some(Item::Table(_)), Some(_))
                        );
                        if both_tables {
                            let r_child = remote_item.as_table_like().expect("table");
                            let l_child = match local_table.get_mut(&key) {
                                Some(Item::Table(t)) => t,
                                _ => unreachable!(),
                            };
                            merge_toml_table(file_path, kind, filter, l_child, r_child, path_buf)?;
                        } else if let (Some(Item::Value(local_val)), Item::Value(remote_val)) =
                            (local_table.get_mut(&key), remote_item)
                        {
                            let mut next_val = clean_toml_value_for_sync(remote_val);
                            *next_val.decor_mut() = local_val.decor().clone();
                            *local_val = next_val;
                        } else {
                            local_table.insert(&key, copy_toml_item_without_positions(remote_item));
                        }
                    }
                }
                _ => {
                    local_table.remove(&key);
                }
            },
            JsonSyncScope::Mixed => {
                enum MixedTomlAction {
                    Keep,
                    Remove,
                    Replace(Item),
                }

                let remote_item = remote_table.get(&key).filter(|item| !item.is_none());
                let local_is_inline = matches!(
                    local_table.get(&key),
                    Some(Item::Value(TomlValue::InlineTable(_)))
                );
                let local_is_table = local_table
                    .get(&key)
                    .and_then(Item::as_table_like)
                    .is_some();

                let action = match (local_is_table, remote_item) {
                    (true, Some(r_item)) if r_item.as_table_like().is_some() => {
                        let r_child = r_item.as_table_like().expect("table");
                        if local_is_inline {
                            let inline = match local_table.get(&key) {
                                Some(Item::Value(TomlValue::InlineTable(t))) => t.clone(),
                                _ => unreachable!(),
                            };
                            let original_decor = inline.decor().clone();
                            let was_empty = inline.is_empty();
                            let mut tmp_table = inline.into_table();
                            merge_toml_table(
                                file_path,
                                kind,
                                filter,
                                &mut tmp_table,
                                r_child,
                                path_buf,
                            )?;
                            if tmp_table.is_empty() && !was_empty && !r_child.is_empty() {
                                MixedTomlAction::Remove
                            } else if let Some(mut re_inline) =
                                toml_table_to_inline_table(&tmp_table)
                            {
                                *re_inline.decor_mut() = original_decor;
                                MixedTomlAction::Replace(Item::Value(TomlValue::InlineTable(
                                    re_inline,
                                )))
                            } else {
                                MixedTomlAction::Replace(Item::Table(tmp_table))
                            }
                        } else {
                            let l_child = match local_table.get_mut(&key) {
                                Some(Item::Table(t)) => t,
                                _ => unreachable!(),
                            };
                            let was_empty = l_child.is_empty();
                            merge_toml_table(file_path, kind, filter, l_child, r_child, path_buf)?;
                            if l_child.is_empty() && !was_empty && !r_child.is_empty() {
                                MixedTomlAction::Remove
                            } else {
                                MixedTomlAction::Keep
                            }
                        }
                    }
                    (true, None) => {
                        let empty_remote = Table::new();
                        if local_is_inline {
                            let inline = match local_table.get(&key) {
                                Some(Item::Value(TomlValue::InlineTable(t))) => t.clone(),
                                _ => unreachable!(),
                            };
                            let original_decor = inline.decor().clone();
                            let mut tmp_table = inline.into_table();
                            merge_toml_table(
                                file_path,
                                kind,
                                filter,
                                &mut tmp_table,
                                &empty_remote,
                                path_buf,
                            )?;
                            if tmp_table.is_empty() {
                                MixedTomlAction::Remove
                            } else if let Some(mut re_inline) =
                                toml_table_to_inline_table(&tmp_table)
                            {
                                *re_inline.decor_mut() = original_decor;
                                MixedTomlAction::Replace(Item::Value(TomlValue::InlineTable(
                                    re_inline,
                                )))
                            } else {
                                MixedTomlAction::Replace(Item::Table(tmp_table))
                            }
                        } else {
                            let l_child = match local_table.get_mut(&key) {
                                Some(Item::Table(t)) => t,
                                _ => unreachable!(),
                            };
                            merge_toml_table(
                                file_path,
                                kind,
                                filter,
                                l_child,
                                &empty_remote,
                                path_buf,
                            )?;
                            if l_child.is_empty() {
                                MixedTomlAction::Remove
                            } else {
                                MixedTomlAction::Keep
                            }
                        }
                    }
                    (true, Some(r_non_table)) => {
                        if is_include {
                            let empty_remote = Table::new();
                            if local_is_inline {
                                let inline = match local_table.get(&key) {
                                    Some(Item::Value(TomlValue::InlineTable(t))) => t.clone(),
                                    _ => unreachable!(),
                                };
                                let original_decor = inline.decor().clone();
                                let mut tmp_table = inline.into_table();
                                merge_toml_table(
                                    file_path,
                                    kind,
                                    filter,
                                    &mut tmp_table,
                                    &empty_remote,
                                    path_buf,
                                )?;
                                if tmp_table.is_empty() {
                                    MixedTomlAction::Remove
                                } else if let Some(mut re_inline) =
                                    toml_table_to_inline_table(&tmp_table)
                                {
                                    *re_inline.decor_mut() = original_decor;
                                    MixedTomlAction::Replace(Item::Value(TomlValue::InlineTable(
                                        re_inline,
                                    )))
                                } else {
                                    MixedTomlAction::Replace(Item::Table(tmp_table))
                                }
                            } else {
                                let l_child = match local_table.get_mut(&key) {
                                    Some(Item::Table(t)) => t,
                                    _ => unreachable!(),
                                };
                                merge_toml_table(
                                    file_path,
                                    kind,
                                    filter,
                                    l_child,
                                    &empty_remote,
                                    path_buf,
                                )?;
                                if l_child.is_empty() {
                                    MixedTomlAction::Remove
                                } else {
                                    MixedTomlAction::Keep
                                }
                            }
                        } else {
                            let l_child = local_table
                                .get(&key)
                                .and_then(Item::as_table_like)
                                .expect("table");
                            if toml_table_has_keep_local_content(kind, filter, l_child, path_buf) {
                                let joined = path_buf.join(".");
                                return Err(json_config_shape_error(
                                    file_path,
                                    kind.is_some(),
                                    &format!(
                                        "远端字段 {joined} 不是 TOML 表，无法与本地保留的嵌套字段合并"
                                    ),
                                    &format!(
                                        "remote field {joined} is not a TOML table and cannot be merged with kept local nested fields"
                                    ),
                                ));
                            } else {
                                MixedTomlAction::Replace(copy_toml_item_without_positions(
                                    r_non_table,
                                ))
                            }
                        }
                    }
                    (false, Some(r_item)) if r_item.as_table_like().is_some() => {
                        let stripped =
                            build_stripped_remote_toml_item(kind, filter, r_item, path_buf);
                        if is_include {
                            if stripped.is_some() {
                                let joined = path_buf.join(".");
                                return Err(json_config_shape_error(
                                    file_path,
                                    kind.is_some(),
                                    &format!(
                                        "本地字段 {joined} 不是 TOML 表，无法合并选中的嵌套字段"
                                    ),
                                    &format!(
                                        "local field {joined} is not a TOML table and cannot merge included nested fields"
                                    ),
                                ));
                            }
                            MixedTomlAction::Keep
                        } else {
                            match stripped {
                                Some(item) => MixedTomlAction::Replace(item),
                                None => MixedTomlAction::Remove,
                            }
                        }
                    }
                    (false, None) => {
                        if is_include {
                            MixedTomlAction::Keep
                        } else {
                            MixedTomlAction::Remove
                        }
                    }
                    (false, Some(r_non_table)) => {
                        if is_include {
                            MixedTomlAction::Keep
                        } else {
                            MixedTomlAction::Replace(copy_toml_item_without_positions(r_non_table))
                        }
                    }
                };

                match action {
                    MixedTomlAction::Keep => {}
                    MixedTomlAction::Remove => {
                        local_table.remove(&key);
                    }
                    MixedTomlAction::Replace(item) => {
                        local_table.insert(&key, item);
                    }
                }
            }
        }
        path_buf.pop();
    }

    for (key, remote_item) in remote_table.iter() {
        if remote_item.is_none() || original_local_keys.contains(key) {
            continue;
        }
        path_buf.push(key.to_string());
        match classify_toml_scope(kind, filter, path_buf) {
            JsonSyncScope::KeepLocal => {}
            JsonSyncScope::SyncAll => {
                local_table.insert(key, copy_toml_item_without_positions(remote_item));
            }
            JsonSyncScope::Mixed => {
                if remote_item.as_table_like().is_some() {
                    if let Some(item) =
                        build_stripped_remote_toml_item(kind, filter, remote_item, path_buf)
                    {
                        local_table.insert(key, item);
                    }
                } else if !is_include && !has_managed_toml_descendant(kind, path_buf) {
                    local_table.insert(key, copy_toml_item_without_positions(remote_item));
                }
            }
        }
        path_buf.pop();
    }

    Ok(())
}

fn strip_toml_config_bytes(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    path: &Path,
    raw: &[u8],
) -> Result<Vec<u8>, AppError> {
    let mut doc = patch_toml::parse(path, Some(raw))
        .map_err(|e| json_config_error(path, kind.is_some(), e))?;
    let mut path_buf = Vec::new();
    strip_toml_table(kind, filter, doc.as_table_mut(), &mut path_buf);
    let pure_doc = build_pure_toml_document(doc.as_table());
    Ok(normalize_toml_line_endings(pure_doc.to_string(), false))
}

fn merge_toml_config_bytes(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    path: &Path,
    local_bytes: Option<&[u8]>,
    remote_bytes: &[u8],
) -> Result<Vec<u8>, AppError> {
    let local_crlf = local_bytes
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .is_some_and(|text| text.contains("\r\n"));

    if !has_non_whitespace_bytes(local_bytes) {
        let mut remote_doc = patch_toml::parse(path, Some(remote_bytes))
            .map_err(|e| json_config_error(path, kind.is_some(), e))?;
        let mut path_buf = Vec::new();
        strip_toml_table(kind, filter, remote_doc.as_table_mut(), &mut path_buf);
        let pure_doc = build_pure_toml_document(remote_doc.as_table());
        return Ok(normalize_toml_line_endings(
            pure_doc.to_string(),
            local_crlf,
        ));
    }

    let mut local_doc = patch_toml::parse(path, local_bytes)
        .map_err(|e| json_config_error(path, kind.is_some(), e))?;
    let remote_doc = patch_toml::parse(path, Some(remote_bytes))
        .map_err(|e| json_config_error(path, kind.is_some(), e))?;
    let mut path_buf = Vec::new();
    merge_toml_table(
        path,
        kind,
        filter,
        local_doc.as_table_mut(),
        remote_doc.as_table(),
        &mut path_buf,
    )?;
    Ok(normalize_toml_line_endings(
        local_doc.to_string(),
        local_crlf,
    ))
}

fn yaml_managed_top_keys(kind: ManagedConfigKind) -> &'static [&'static str] {
    match kind {
        ManagedConfigKind::HermesConfigYaml => &["mcp_servers", "custom_providers", "model"],
        ManagedConfigKind::MCodeConfigYaml => &["custom_provider"],
        ManagedConfigKind::OmpModelsYaml => &["providers"],
        _ => &[],
    }
}

fn is_managed_yaml_key(kind: Option<ManagedConfigKind>, key: &str) -> bool {
    kind.is_some_and(|managed| yaml_managed_top_keys(managed).contains(&key))
}

fn parse_yaml_top_mapping_with_flag(
    path: &Path,
    text: &str,
    is_managed: bool,
) -> Result<serde_yaml::Mapping, AppError> {
    if text.trim().is_empty() {
        return Ok(serde_yaml::Mapping::new());
    }
    let value: serde_yaml::Value =
        serde_yaml::from_str(text).map_err(|e| json_config_error(path, is_managed, e))?;
    match value {
        serde_yaml::Value::Null => Ok(serde_yaml::Mapping::new()),
        serde_yaml::Value::Mapping(map) => Ok(map),
        _ => Err(json_config_shape_error(
            path,
            is_managed,
            "顶层必须是 YAML 映射",
            "top-level value must be a YAML mapping",
        )),
    }
}

fn parse_yaml_top_level_key(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let first = *bytes.first()?;
    if matches!(
        first,
        b' ' | b'\t' | b'#' | b'-' | b'?' | b':' | b'{' | b'[' | b'}' | b']' | b'!' | b'&' | b'*'
    ) {
        return None;
    }
    if line == "---" || line == "..." {
        return None;
    }
    if first == b'\'' || first == b'"' {
        let mut idx = 1usize;
        while idx < bytes.len() {
            if first == b'\'' {
                if bytes[idx] == b'\'' {
                    if idx + 1 < bytes.len() && bytes[idx + 1] == b'\'' {
                        idx += 2;
                        continue;
                    }
                    let colon_pos = idx + 1;
                    if bytes.get(colon_pos) != Some(&b':') {
                        return None;
                    }
                    let after = &line[colon_pos + 1..];
                    if !after.is_empty() && !after.starts_with([' ', '\t']) {
                        return None;
                    }
                    let parsed: serde_yaml::Value =
                        serde_yaml::from_str(&line[..colon_pos]).ok()?;
                    return parsed.as_str().map(str::to_string);
                }
                idx += 1;
            } else {
                if bytes[idx] == b'\\' {
                    idx += 2;
                    continue;
                }
                if bytes[idx] == b'"' {
                    let colon_pos = idx + 1;
                    if bytes.get(colon_pos) != Some(&b':') {
                        return None;
                    }
                    let after = &line[colon_pos + 1..];
                    if !after.is_empty() && !after.starts_with([' ', '\t']) {
                        return None;
                    }
                    let parsed: serde_yaml::Value =
                        serde_yaml::from_str(&line[..colon_pos]).ok()?;
                    return parsed.as_str().map(str::to_string);
                }
                idx += 1;
            }
        }
        return None;
    }
    let colon_pos = line
        .match_indices(':')
        .find(|&(pos, _)| {
            let after = &line[pos + 1..];
            after.is_empty() || after.starts_with([' ', '\t'])
        })
        .map(|(pos, _)| pos)?;
    let key = &line[..colon_pos];
    if key.is_empty() || key != key.trim() || key.contains(['{', '}', '[', ']', ',']) {
        return None;
    }
    Some(key.to_string())
}

#[derive(Debug)]
struct YamlTopSection {
    key: String,
    start: usize,
    end: usize,
}

fn scan_yaml_top_sections(text: &str) -> (Vec<YamlTopSection>, Option<usize>) {
    let mut lines: Vec<(usize, usize, &str)> = Vec::new();
    let mut offset = 0usize;
    for chunk in text.split_inclusive('\n') {
        let end = offset + chunk.len();
        let line = chunk.strip_suffix('\n').unwrap_or(chunk);
        lines.push((offset, end, line));
        offset = end;
    }

    let mut boundaries: Vec<(usize, Option<String>)> = Vec::new();
    let mut doc_end_byte: Option<usize> = None;
    for (idx, (line_start, _, line)) in lines.iter().enumerate() {
        if *line == "..." {
            boundaries.push((idx, None));
            if doc_end_byte.is_none() {
                doc_end_byte = Some(*line_start);
            }
        } else if let Some(key) = parse_yaml_top_level_key(line) {
            boundaries.push((idx, Some(key)));
        }
    }

    let mut sections = Vec::new();
    for (pos, &(start_idx, ref key_opt)) in boundaries.iter().enumerate() {
        let Some(key) = key_opt.as_ref() else {
            continue;
        };
        let raw_end_idx = boundaries
            .get(pos + 1)
            .map(|&(next_idx, _)| next_idx)
            .unwrap_or(lines.len());
        let mut end_idx = raw_end_idx;
        if raw_end_idx < lines.len() {
            // 将紧贴在下一个顶层键/文档结束标记前的空行与列 0 注释留给后续区段。
            while end_idx > start_idx + 1 {
                let (_, _, prev_line) = lines[end_idx - 1];
                if prev_line.trim().is_empty() || prev_line.starts_with('#') {
                    end_idx -= 1;
                } else {
                    break;
                }
            }
        }
        let start = lines[start_idx].0;
        let end = lines[end_idx - 1].1;
        sections.push(YamlTopSection {
            key: key.clone(),
            start,
            end,
        });
    }

    (sections, doc_end_byte)
}

fn ensure_yaml_string_keys(
    path: &Path,
    mapping: &serde_yaml::Mapping,
    is_managed: bool,
) -> Result<(), AppError> {
    for key_val in mapping.keys() {
        if key_val.as_str().is_none() {
            return Err(json_config_shape_error(
                path,
                is_managed,
                "YAML 顶层键必须为标准块级字符串键名",
                "YAML top-level keys must be standard block-style string keys",
            ));
        }
    }
    Ok(())
}

fn ensure_all_yaml_top_keys_locatable(
    path: &Path,
    mapping: &serde_yaml::Mapping,
    sections: &[YamlTopSection],
    is_managed: bool,
) -> Result<(), AppError> {
    ensure_yaml_string_keys(path, mapping, is_managed)?;
    for key_val in mapping.keys() {
        let key = key_val.as_str().expect("checked string key");
        if !sections.iter().any(|section| section.key == key) {
            return Err(json_config_shape_error(
                path,
                is_managed,
                &format!("字段 {key} 未使用标准块级顶层 YAML 语法，拒绝修改"),
                &format!("field {key} does not use standard block-style top-level YAML syntax"),
            ));
        }
    }
    Ok(())
}

fn serialize_yaml_mapping_pure(
    path: &Path,
    mapping: &serde_yaml::Mapping,
    is_managed: bool,
) -> Result<String, AppError> {
    if mapping.is_empty() {
        return Ok(String::new());
    }
    let raw = serde_yaml::to_string(&serde_yaml::Value::Mapping(mapping.clone()))
        .map_err(|e| json_config_error(path, is_managed, e))?;
    let trimmed = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
        .unwrap_or(&raw);
    let mut normalized = trimmed.replace("\r\n", "\n");
    if !normalized.ends_with('\n') {
        normalized.push('\n');
    }
    Ok(normalized)
}

fn serialize_single_yaml_entry(
    path: &Path,
    key: &str,
    value: &serde_yaml::Value,
    is_managed: bool,
) -> Result<String, AppError> {
    let mut single = serde_yaml::Mapping::new();
    single.insert(serde_yaml::Value::String(key.to_string()), value.clone());
    serialize_yaml_mapping_pure(path, &single, is_managed)
}

fn filter_yaml_sync_mapping(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    mapping: &serde_yaml::Mapping,
) -> serde_yaml::Mapping {
    let mut out = serde_yaml::Mapping::new();
    for (key_val, value) in mapping {
        let keep = match key_val.as_str() {
            Some(key) => {
                classify_top_level_scope(is_managed_yaml_key(kind, key), filter, key)
                    == JsonSyncScope::SyncAll
            }
            None => filter.is_none_or(|f| f.mode == SyncExtraJsonFilterMode::Exclude),
        };
        if keep {
            out.insert(key_val.clone(), value.clone());
        }
    }
    out
}

fn strip_yaml_config_bytes(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    path: &Path,
    raw: &[u8],
) -> Result<Vec<u8>, AppError> {
    let is_managed = kind.is_some();
    let raw_text = std::str::from_utf8(raw).map_err(|e| json_config_error(path, is_managed, e))?;
    let normalized = raw_text
        .strip_prefix('\u{feff}')
        .unwrap_or(raw_text)
        .replace("\r\n", "\n");
    let mapping = parse_yaml_top_mapping_with_flag(path, &normalized, is_managed)?;
    ensure_yaml_string_keys(path, &mapping, is_managed)?;
    let filtered = filter_yaml_sync_mapping(kind, filter, &mapping);
    let pure = serialize_yaml_mapping_pure(path, &filtered, is_managed)?;
    Ok(pure.into_bytes())
}

fn finalize_yaml_bytes(
    mut merged: String,
    local_bom: bool,
    local_crlf: bool,
    local_trailing_newline: bool,
) -> Vec<u8> {
    if merged.trim().is_empty() {
        return if local_bom {
            "\u{feff}".as_bytes().to_vec()
        } else {
            Vec::new()
        };
    }
    if local_trailing_newline && !merged.ends_with('\n') {
        merged.push('\n');
    } else if !local_trailing_newline && merged.ends_with('\n') {
        merged.pop();
    }
    let final_text = if local_crlf {
        merged.replace('\n', "\r\n")
    } else {
        merged
    };
    let mut out = if local_bom {
        "\u{feff}".as_bytes().to_vec()
    } else {
        Vec::new()
    };
    out.extend_from_slice(final_text.as_bytes());
    out
}

fn merge_yaml_config_bytes(
    kind: Option<ManagedConfigKind>,
    filter: Option<&SyncExtraJsonFilter>,
    path: &Path,
    local_bytes: Option<&[u8]>,
    remote_bytes: &[u8],
) -> Result<Vec<u8>, AppError> {
    let is_managed = kind.is_some();

    let raw_local = match local_bytes {
        Some(bytes) => {
            std::str::from_utf8(bytes).map_err(|e| json_config_error(path, is_managed, e))?
        }
        None => "",
    };
    let (local_bom, local_no_bom) = match raw_local.strip_prefix('\u{feff}') {
        Some(rest) => (true, rest),
        None => (false, raw_local),
    };
    let local_crlf = local_no_bom.contains("\r\n");
    let local_trailing_newline =
        local_bytes.is_none() || local_no_bom.is_empty() || local_no_bom.ends_with('\n');
    let local_norm = local_no_bom.replace("\r\n", "\n");

    let raw_remote =
        std::str::from_utf8(remote_bytes).map_err(|e| json_config_error(path, is_managed, e))?;
    let remote_norm = raw_remote
        .strip_prefix('\u{feff}')
        .unwrap_or(raw_remote)
        .replace("\r\n", "\n");
    let remote_mapping = parse_yaml_top_mapping_with_flag(path, &remote_norm, is_managed)?;
    ensure_yaml_string_keys(path, &remote_mapping, is_managed)?;
    let filtered_remote = filter_yaml_sync_mapping(kind, filter, &remote_mapping);

    if !has_non_whitespace_bytes(local_bytes) {
        let pure = serialize_yaml_mapping_pure(path, &filtered_remote, is_managed)?;
        return Ok(finalize_yaml_bytes(
            pure,
            local_bom,
            local_crlf,
            local_trailing_newline,
        ));
    }

    let local_mapping = parse_yaml_top_mapping_with_flag(path, &local_norm, is_managed)?;
    let (local_sections, local_doc_end) = scan_yaml_top_sections(&local_norm);
    ensure_all_yaml_top_keys_locatable(path, &local_mapping, &local_sections, is_managed)?;

    let mut remote_order: Vec<String> = Vec::new();
    let mut remote_sync_blocks: HashMap<String, String> = HashMap::new();
    for (key_val, value) in &filtered_remote {
        let key = key_val.as_str().expect("checked string key");
        let block = serialize_single_yaml_entry(path, key, value, is_managed)?;
        remote_order.push(key.to_string());
        remote_sync_blocks.insert(key.to_string(), block);
    }

    let body_end = local_doc_end.unwrap_or(local_norm.len());
    let tail = &local_norm[body_end..];

    let mut local_key_counts: HashMap<&str, usize> = HashMap::new();
    for section in &local_sections {
        if section.start < body_end {
            *local_key_counts.entry(section.key.as_str()).or_insert(0) += 1;
        }
    }

    let mut consumed: HashSet<String> = HashSet::new();
    let mut merged = String::with_capacity(local_norm.len() + remote_norm.len());
    let mut cursor = 0usize;

    for section in &local_sections {
        if section.start >= body_end {
            break;
        }
        match classify_top_level_scope(
            is_managed_yaml_key(kind, &section.key),
            filter,
            &section.key,
        ) {
            JsonSyncScope::KeepLocal => {}
            JsonSyncScope::SyncAll | JsonSyncScope::Mixed => {
                let key_val = serde_yaml::Value::String(section.key.clone());
                let unchanged_unique = local_key_counts.get(section.key.as_str()) == Some(&1)
                    && !consumed.contains(&section.key)
                    && filtered_remote.contains_key(&key_val)
                    && local_mapping.get(&key_val) == filtered_remote.get(&key_val);
                if unchanged_unique {
                    consumed.insert(section.key.clone());
                    continue;
                }
                if section.start > cursor {
                    merged.push_str(&local_norm[cursor..section.start]);
                }
                if let Some(remote_block) = remote_sync_blocks.get(&section.key) {
                    if consumed.insert(section.key.clone()) {
                        if !merged.is_empty() && !merged.ends_with('\n') {
                            merged.push('\n');
                        }
                        merged.push_str(remote_block);
                    }
                }
                cursor = section.end;
            }
        }
    }
    if cursor < body_end {
        merged.push_str(&local_norm[cursor..body_end]);
    }
    for key in remote_order {
        if !consumed.contains(&key) {
            if let Some(remote_block) = remote_sync_blocks.get(&key) {
                if !merged.is_empty() && !merged.ends_with('\n') {
                    merged.push('\n');
                }
                merged.push_str(remote_block);
            }
        }
    }
    if !tail.is_empty() {
        if !merged.is_empty() && !merged.ends_with('\n') {
            merged.push('\n');
        }
        merged.push_str(tail);
    }

    parse_yaml_top_mapping_with_flag(path, &merged, is_managed)?;
    Ok(finalize_yaml_bytes(
        merged,
        local_bom,
        local_crlf,
        local_trailing_newline,
    ))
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

fn comparable_path_components(path: &Path) -> Vec<String> {
    let mut parts = Vec::new();
    let mut root_depth = 0usize;
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => {
                let raw = prefix.as_os_str().to_string_lossy();
                let stripped = raw
                    .strip_prefix(r"\\?\UNC\")
                    .map(|rest| format!(r"\\{rest}"))
                    .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_string))
                    .unwrap_or_else(|| raw.into_owned());
                parts.push(stripped.to_lowercase());
                root_depth = parts.len();
            }
            Component::RootDir => {
                parts.push("/".to_string());
                root_depth = parts.len();
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.len() > root_depth {
                    parts.pop();
                }
            }
            Component::Normal(seg) => {
                parts.push(seg.to_string_lossy().to_lowercase());
            }
        }
    }
    parts
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    let a_parts = comparable_path_components(a);
    let b_parts = comparable_path_components(b);
    !a_parts.is_empty() && a_parts == b_parts
}

fn path_is_within_root(target: &Path, root: &Path) -> bool {
    let target_parts = comparable_path_components(target);
    let root_parts = comparable_path_components(root);
    !root_parts.is_empty()
        && target_parts.len() >= root_parts.len()
        && target_parts[..root_parts.len()] == root_parts[..]
}

fn path_strictly_contains(ancestor: &Path, descendant: &Path) -> bool {
    let ancestor_parts = comparable_path_components(ancestor);
    let descendant_parts = comparable_path_components(descendant);
    !ancestor_parts.is_empty()
        && descendant_parts.len() > ancestor_parts.len()
        && descendant_parts[..ancestor_parts.len()] == ancestor_parts[..]
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    let a_parts = comparable_path_components(a);
    let b_parts = comparable_path_components(b);
    if a_parts.is_empty() || b_parts.is_empty() {
        return false;
    }
    let shared = a_parts.len().min(b_parts.len());
    a_parts[..shared] == b_parts[..shared]
}

fn mark_visited_dir(path: &Path, visited: &mut HashSet<PathBuf>) -> Result<bool, AppError> {
    let canonical = fs::canonicalize(path).map_err(|e| AppError::io(path, e))?;
    Ok(visited.insert(canonical))
}

fn is_safe_archive_segment(segment: &str) -> bool {
    !segment.chars().any(char::is_control)
        && !segment.contains('/')
        && !segment.contains('\\')
        && validate_path_segment(segment, segment).is_ok()
}

#[cfg(unix)]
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
            json_filter: None,
        }
    }

    fn entry_with_filter(
        root: SyncExtraRoot,
        path: &str,
        enabled: bool,
        mode: SyncExtraJsonFilterMode,
        paths: &[&[&str]],
    ) -> SyncExtraPathEntry {
        SyncExtraPathEntry {
            root,
            path: path.to_string(),
            enabled,
            json_filter: Some(SyncExtraJsonFilter {
                mode,
                paths: paths
                    .iter()
                    .map(|segments| segments.iter().map(|s| (*s).to_string()).collect())
                    .collect(),
            }),
        }
    }

    fn expected_roots_for_app(app: &AppType) -> &'static [SyncExtraRoot] {
        match app {
            AppType::Claude => &[SyncExtraRoot::Claude],
            AppType::ClaudeDesktop => &[SyncExtraRoot::ClaudeDesktop],
            AppType::Codex => &[SyncExtraRoot::Codex],
            AppType::Gemini => &[SyncExtraRoot::Gemini],
            AppType::GrokBuild => &[SyncExtraRoot::Grokbuild, SyncExtraRoot::GrokbuildDesktop],
            AppType::OpenCode => &[SyncExtraRoot::Opencode],
            AppType::OpenClaw => &[SyncExtraRoot::Openclaw],
            AppType::Hermes => &[SyncExtraRoot::Hermes],
            AppType::Pi => &[SyncExtraRoot::Pi],
            AppType::Mcode => &[SyncExtraRoot::Mcode],
            AppType::Kimi => &[SyncExtraRoot::Kimi],
            AppType::Dsh => &[SyncExtraRoot::Dsh],
            AppType::Agy => &[
                SyncExtraRoot::AgyCli,
                SyncExtraRoot::AgyConfig,
                SyncExtraRoot::AgyDesktop,
            ],
            AppType::Omp => &[SyncExtraRoot::Omp],
            AppType::Copilot => &[SyncExtraRoot::Copilot],
            AppType::WorkBuddy => &[SyncExtraRoot::Workbuddy, SyncExtraRoot::WorkbuddyAi],
            AppType::Codebuddy => &[SyncExtraRoot::Codebuddy],
            AppType::ZCode => &[SyncExtraRoot::Zcode],
            AppType::Qoder => &[SyncExtraRoot::Qoder, SyncExtraRoot::QoderCn],
            AppType::StepCode => &[SyncExtraRoot::Stepcode],
        }
    }

    #[test]
    fn all_app_types_are_covered_and_roots_roundtrip() {
        let mut expected_all = Vec::new();
        for app in AppType::ALL.iter() {
            let roots = expected_roots_for_app(app);
            assert!(
                !roots.is_empty(),
                "app {} must map to at least one SyncExtraRoot",
                app.as_str()
            );
            for &root in roots {
                assert_eq!(root.app_type(), *app);
                expected_all.push(root);
            }
        }
        assert_eq!(SyncExtraRoot::ALL.as_slice(), expected_all.as_slice());

        let mut seen_ids = HashSet::new();
        for root in SyncExtraRoot::ALL {
            let id = root.as_str();
            assert!(seen_ids.insert(id), "duplicate SyncExtraRoot id: {id}");
            assert_eq!(SyncExtraRoot::from_str_id(id), Some(root));

            let serialized = serde_json::to_value(root).unwrap();
            assert_eq!(serialized, serde_json::Value::String(id.to_string()));
            let deserialized: SyncExtraRoot = serde_json::from_value(serialized).unwrap();
            assert_eq!(deserialized, root);
        }

        let listed = list_sync_extra_roots();
        assert_eq!(listed.len(), SyncExtraRoot::ALL.len());
        for (info, expected) in listed.iter().zip(SyncExtraRoot::ALL.iter()) {
            assert_eq!(info.id, *expected);
            assert!(
                !info.resolved_dir.is_empty(),
                "expected non-empty resolved_dir for {}",
                expected.as_str()
            );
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
            entry(SyncExtraRoot::Codex, "hooks", true),
            entry(SyncExtraRoot::Workbuddy, "hooks", true),
            entry(SyncExtraRoot::WorkbuddyAi, "hooks", true),
            entry(SyncExtraRoot::Qoder, "hooks", true),
            entry(SyncExtraRoot::QoderCn, "hooks", true),
            entry(SyncExtraRoot::Codebuddy, "statusline.exe", true),
        ])
        .unwrap();
        assert_eq!(same_name_diff_root.len(), 7);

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
    fn validate_rejects_cross_root_resolved_path_overlaps() {
        let tmp = tempdir().unwrap();
        let gemini_dir = tmp.path().join(".gemini");
        let resolve = |root: SyncExtraRoot| -> Result<PathBuf, AppError> {
            Ok(match root {
                SyncExtraRoot::Gemini => gemini_dir.clone(),
                SyncExtraRoot::AgyCli => gemini_dir.join("antigravity-cli"),
                SyncExtraRoot::AgyConfig => gemini_dir.join("config"),
                SyncExtraRoot::AgyDesktop => gemini_dir.join("antigravity"),
                other => tmp.path().join(other.as_str()),
            })
        };

        // Gemini 的 config 与 AgyConfig 的子文件物理重叠
        assert!(validate_no_resolved_path_overlaps_with_roots(
            &[
                entry(SyncExtraRoot::Gemini, "config", true),
                entry(SyncExtraRoot::AgyConfig, "hooks.json", true),
            ],
            resolve,
            true,
        )
        .is_err());

        // 指向同一物理文件（含大小写差异）
        assert!(validate_no_resolved_path_overlaps_with_roots(
            &[
                entry(
                    SyncExtraRoot::Gemini,
                    "antigravity-cli/StatusLine.exe",
                    true
                ),
                entry(SyncExtraRoot::AgyCli, "statusline.exe", true),
            ],
            resolve,
            true,
        )
        .is_err());

        // 其中一条禁用时允许共存
        assert!(validate_no_resolved_path_overlaps_with_roots(
            &[
                entry(SyncExtraRoot::Gemini, "config", false),
                entry(SyncExtraRoot::AgyConfig, "hooks.json", true),
            ],
            resolve,
            true,
        )
        .is_ok());

        // 同在 ~/.gemini 家族但互不重叠的路径正常通过
        assert!(validate_no_resolved_path_overlaps_with_roots(
            &[
                entry(SyncExtraRoot::Gemini, "settings.json", true),
                entry(SyncExtraRoot::AgyCli, "statusline.exe", true),
                entry(SyncExtraRoot::AgyConfig, "hooks.json", true),
                entry(SyncExtraRoot::AgyDesktop, "global_workflows", true),
            ],
            resolve,
            true,
        )
        .is_ok());
    }

    #[test]
    fn zip_and_restore_multi_root_preserves_dotfiles_and_rolls_back() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();

        let src_dir = |root: SyncExtraRoot| src_tmp.path().join(root.as_str());
        let dst_dir = |root: SyncExtraRoot| dst_tmp.path().join(root.as_str());

        fs::create_dir_all(src_dir(SyncExtraRoot::Claude).join("plugins/demo/.claude-plugin"))
            .unwrap();
        fs::write(
            src_dir(SyncExtraRoot::Claude).join("plugins/demo/.claude-plugin/plugin.json"),
            r#"{"name":"demo"}"#,
        )
        .unwrap();
        fs::create_dir_all(src_dir(SyncExtraRoot::Codex).join("rules")).unwrap();
        fs::write(
            src_dir(SyncExtraRoot::Codex).join("rules/default.rules"),
            "allow-git",
        )
        .unwrap();
        fs::create_dir_all(src_dir(SyncExtraRoot::Opencode)).unwrap();
        fs::write(
            src_dir(SyncExtraRoot::Opencode).join("oh-my-opencode.json"),
            r#"{"ok":true}"#,
        )
        .unwrap();
        fs::create_dir_all(src_dir(SyncExtraRoot::Pi).join("extensions")).unwrap();
        fs::write(
            src_dir(SyncExtraRoot::Pi).join("extensions/helper.ts"),
            "export const x = 1;",
        )
        .unwrap();
        fs::create_dir_all(src_dir(SyncExtraRoot::AgyCli)).unwrap();
        fs::write(
            src_dir(SyncExtraRoot::AgyCli).join("statusline.exe"),
            b"MZ-agy",
        )
        .unwrap();
        fs::create_dir_all(src_dir(SyncExtraRoot::AgyConfig)).unwrap();
        fs::write(
            src_dir(SyncExtraRoot::AgyConfig).join("hooks.json"),
            r#"{"hooks":[]}"#,
        )
        .unwrap();
        fs::create_dir_all(src_dir(SyncExtraRoot::AgyDesktop).join("global_workflows")).unwrap();
        fs::write(
            src_dir(SyncExtraRoot::AgyDesktop).join("global_workflows/review.md"),
            "# review",
        )
        .unwrap();
        fs::create_dir_all(src_dir(SyncExtraRoot::Codebuddy)).unwrap();
        fs::write(
            src_dir(SyncExtraRoot::Codebuddy).join("statusline.sh"),
            "#!/bin/sh\necho ok\n",
        )
        .unwrap();
        fs::create_dir_all(src_dir(SyncExtraRoot::Qoder).join("rules")).unwrap();
        fs::write(
            src_dir(SyncExtraRoot::Qoder).join("rules/style.md"),
            "# style",
        )
        .unwrap();
        fs::create_dir_all(src_dir(SyncExtraRoot::QoderCn).join("rules")).unwrap();
        fs::write(
            src_dir(SyncExtraRoot::QoderCn).join("rules/cn-style.md"),
            "# cn",
        )
        .unwrap();

        let entries = vec![
            entry(SyncExtraRoot::Claude, "plugins", true),
            entry(SyncExtraRoot::Codex, "rules", true),
            entry(SyncExtraRoot::Opencode, "oh-my-opencode.json", true),
            entry(SyncExtraRoot::Pi, "extensions", true),
            entry(SyncExtraRoot::AgyCli, "statusline.exe", true),
            entry(SyncExtraRoot::AgyConfig, "hooks.json", true),
            entry(SyncExtraRoot::AgyDesktop, "global_workflows", true),
            entry(SyncExtraRoot::Codebuddy, "statusline.sh", true),
            entry(SyncExtraRoot::Qoder, "rules", true),
            entry(SyncExtraRoot::QoderCn, "rules", true),
            entry(SyncExtraRoot::Qoder, "missing-file.txt", true),
        ];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        let has_content =
            zip_extra_paths_with_roots(&entries, &zip_path, |root| Ok(src_dir(root)), &[]).unwrap();
        assert!(has_content);

        // 在目标端预置旧文件和本机独有文件，验证覆盖与回滚
        fs::create_dir_all(dst_dir(SyncExtraRoot::AgyCli)).unwrap();
        fs::write(
            dst_dir(SyncExtraRoot::AgyCli).join("statusline.exe"),
            b"OLD-BIN",
        )
        .unwrap();
        fs::write(
            dst_dir(SyncExtraRoot::AgyCli).join("local-only.txt"),
            "keep me",
        )
        .unwrap();

        let raw = fs::read(&zip_path).unwrap();
        let staged = extract_extra_zip_to_staging(&raw).unwrap();
        let backup =
            apply_staged_extra_paths_with_roots(&staged, &entries, |root| Ok(dst_dir(root)), &[])
                .unwrap();

        assert_eq!(
            fs::read_to_string(
                dst_dir(SyncExtraRoot::Claude).join("plugins/demo/.claude-plugin/plugin.json")
            )
            .unwrap(),
            r#"{"name":"demo"}"#
        );
        assert_eq!(
            fs::read_to_string(dst_dir(SyncExtraRoot::Codex).join("rules/default.rules")).unwrap(),
            "allow-git"
        );
        assert_eq!(
            fs::read_to_string(dst_dir(SyncExtraRoot::Opencode).join("oh-my-opencode.json"))
                .unwrap(),
            r#"{"ok":true}"#
        );
        assert_eq!(
            fs::read_to_string(dst_dir(SyncExtraRoot::Pi).join("extensions/helper.ts")).unwrap(),
            "export const x = 1;"
        );
        assert_eq!(
            fs::read(dst_dir(SyncExtraRoot::AgyCli).join("statusline.exe")).unwrap(),
            b"MZ-agy"
        );
        assert_eq!(
            fs::read_to_string(dst_dir(SyncExtraRoot::AgyConfig).join("hooks.json")).unwrap(),
            r#"{"hooks":[]}"#
        );
        assert_eq!(
            fs::read_to_string(
                dst_dir(SyncExtraRoot::AgyDesktop).join("global_workflows/review.md")
            )
            .unwrap(),
            "# review"
        );
        assert_eq!(
            fs::read_to_string(dst_dir(SyncExtraRoot::Codebuddy).join("statusline.sh")).unwrap(),
            "#!/bin/sh\necho ok\n"
        );
        assert_eq!(
            fs::read_to_string(dst_dir(SyncExtraRoot::Qoder).join("rules/style.md")).unwrap(),
            "# style"
        );
        assert_eq!(
            fs::read_to_string(dst_dir(SyncExtraRoot::QoderCn).join("rules/cn-style.md")).unwrap(),
            "# cn"
        );
        assert_eq!(
            fs::read_to_string(dst_dir(SyncExtraRoot::AgyCli).join("local-only.txt")).unwrap(),
            "keep me"
        );

        // 模拟后续 DB 导入失败，触发回滚
        backup.rollback().unwrap();
        assert_eq!(
            fs::read(dst_dir(SyncExtraRoot::AgyCli).join("statusline.exe")).unwrap(),
            b"OLD-BIN"
        );
        assert!(!dst_dir(SyncExtraRoot::Claude).join("plugins").exists());
        assert!(!dst_dir(SyncExtraRoot::Claude).exists());
        assert!(!dst_dir(SyncExtraRoot::Codex).join("rules").exists());
        assert!(!dst_dir(SyncExtraRoot::Codex).exists());
        assert!(!dst_dir(SyncExtraRoot::Qoder).join("rules").exists());
        assert!(!dst_dir(SyncExtraRoot::Qoder).exists());
        assert!(!dst_dir(SyncExtraRoot::QoderCn).join("rules").exists());
        assert!(!dst_dir(SyncExtraRoot::QoderCn).exists());
        assert_eq!(
            fs::read_to_string(dst_dir(SyncExtraRoot::AgyCli).join("local-only.txt")).unwrap(),
            "keep me"
        );
    }

    #[test]
    fn zip_and_apply_reject_cross_root_overlaps_without_touching_disk() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();

        // 源端分开，可合法打成一个归档
        let src_claude = src_tmp.path().join("claude");
        let src_gemini = src_tmp.path().join("gemini");
        let src_agy_cfg = src_tmp.path().join("agy_config");
        fs::create_dir_all(&src_claude).unwrap();
        fs::write(src_claude.join("hooks.json"), "new-claude").unwrap();
        fs::create_dir_all(src_gemini.join("config")).unwrap();
        fs::write(src_gemini.join("config/hooks.json"), "from-gemini").unwrap();
        fs::create_dir_all(&src_agy_cfg).unwrap();
        fs::write(src_agy_cfg.join("hooks.json"), "from-agy").unwrap();

        let entries = vec![
            entry(SyncExtraRoot::Claude, "hooks.json", true),
            entry(SyncExtraRoot::Gemini, "config", true),
            entry(SyncExtraRoot::AgyConfig, "hooks.json", true),
        ];

        // 若源端本身也存在重叠，打包阶段直接报错且不产生 zip
        let overlapping_zip = src_tmp.path().join("overlap.zip");
        let overlap_dir = src_tmp.path().join("shared-gemini");
        fs::create_dir_all(overlap_dir.join("config")).unwrap();
        fs::write(overlap_dir.join("config/hooks.json"), "both").unwrap();
        assert!(zip_extra_paths_with_roots(
            &entries[1..],
            &overlapping_zip,
            |root| Ok(match root {
                SyncExtraRoot::Gemini => overlap_dir.clone(),
                SyncExtraRoot::AgyConfig => overlap_dir.join("config"),
                other => src_tmp.path().join(other.as_str()),
            }),
            &[],
        )
        .is_err());
        assert!(!overlapping_zip.exists());

        // 源端不重叠，成功打包；目标端 gemini 与 agy_config 重叠，还原前预检拒绝且不改动 claude 旧文件
        let valid_zip = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(zip_extra_paths_with_roots(
            &entries,
            &valid_zip,
            |root| Ok(match root {
                SyncExtraRoot::Claude => src_claude.clone(),
                SyncExtraRoot::Gemini => src_gemini.clone(),
                SyncExtraRoot::AgyConfig => src_agy_cfg.clone(),
                other => src_tmp.path().join(other.as_str()),
            }),
            &[],
        )
        .unwrap());

        let dst_claude = dst_tmp.path().join("claude");
        let dst_gemini = dst_tmp.path().join(".gemini");
        fs::create_dir_all(&dst_claude).unwrap();
        fs::write(dst_claude.join("hooks.json"), "old-claude").unwrap();

        let staged = extract_extra_zip_to_staging(&fs::read(&valid_zip).unwrap()).unwrap();
        assert!(apply_staged_extra_paths_with_roots(
            &staged,
            &entries,
            |root| Ok(match root {
                SyncExtraRoot::Claude => dst_claude.clone(),
                SyncExtraRoot::Gemini => dst_gemini.clone(),
                SyncExtraRoot::AgyConfig => dst_gemini.join("config"),
                other => dst_tmp.path().join(other.as_str()),
            }),
            &[],
        )
        .is_err());
        assert_eq!(
            fs::read_to_string(dst_claude.join("hooks.json")).unwrap(),
            "old-claude"
        );
    }

    #[test]
    fn zip_returns_false_when_no_enabled_targets_exist() {
        let tmp = tempdir().unwrap();
        let zip_path = tmp.path().join(REMOTE_EXTRA_ZIP);
        let has_content = zip_extra_paths_with_roots(
            &[entry(SyncExtraRoot::Claude, "nonexistent", true)],
            &zip_path,
            |_| Ok(tmp.path().join("claude")),
            &[],
        )
        .unwrap();
        assert!(!has_content);
        assert!(!zip_path.exists());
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
                entry(SyncExtraRoot::Codex, "rules/default.rules", true),
                entry(SyncExtraRoot::AgyDesktop, "global_workflows", true),
                entry(SyncExtraRoot::Workbuddy, "hooks", true),
                entry(SyncExtraRoot::WorkbuddyAi, "hooks", false),
                entry(SyncExtraRoot::Qoder, "statusline.exe", false),
                entry(SyncExtraRoot::QoderCn, "rules", true),
            ])
            .unwrap();
        assert_eq!(saved[0].path, "hooks/guard.sh");
        assert_eq!(db.get_sync_extra_paths().unwrap(), saved);

        let cleared = db.set_sync_extra_paths(Vec::new()).unwrap();
        assert!(cleared.is_empty());
        assert!(db.get_sync_extra_paths().unwrap().is_empty());

        // 启用的托管 Skills 目录应被保存校验拒绝，禁用态允许保留以便用户清理
        assert!(db
            .set_sync_extra_paths(vec![entry(SyncExtraRoot::Claude, "skills", true)])
            .is_err());
        assert!(db
            .set_sync_extra_paths(vec![entry(SyncExtraRoot::Claude, "skills", false)])
            .is_ok());
    }

    #[test]
    fn browse_root_lists_sorted_entries_and_blocks_unsafe_subpaths() {
        let tmp = tempdir().unwrap();
        let root_dir = tmp.path().join("claude");
        let ssot_dir = root_dir.join("skills");
        let no_hints = ManagedFileHints::default();
        fs::create_dir_all(root_dir.join(".claude-plugin")).unwrap();
        fs::create_dir_all(root_dir.join("hooks/sub")).unwrap();
        fs::create_dir_all(&ssot_dir).unwrap();
        fs::write(root_dir.join("hooks/guard.sh"), "echo ok").unwrap();
        fs::write(root_dir.join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        fs::write(root_dir.join("Zed.json"), "{}").unwrap();
        fs::write(root_dir.join("alpha.txt"), "12345").unwrap();
        fs::write(root_dir.join(" leading-space.txt"), "x").unwrap();
        fs::create_dir_all(root_dir.join(" leading-dir")).unwrap();

        let root_listing = list_sync_extra_root_entries_with_root(
            SyncExtraRoot::Claude,
            None,
            |_| Ok(root_dir.clone()),
            std::slice::from_ref(&ssot_dir),
            &no_hints,
        )
        .unwrap();
        assert!(root_listing.exists);
        assert!(!root_listing.truncated);
        assert_eq!(root_listing.current_dir, "");

        let names: Vec<&str> = root_listing
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                " leading-dir",
                ".claude-plugin",
                "hooks",
                "skills",
                " leading-space.txt",
                ".mcp.json",
                "alpha.txt",
                "Zed.json"
            ]
        );
        assert!(!root_listing.entries[0].selectable);
        assert_eq!(
            root_listing.entries[0].disabled_reason,
            Some(SyncExtraBrowseDisabledReason::InvalidName)
        );
        assert_eq!(root_listing.entries[1].kind, SyncExtraBrowseEntryKind::Dir);
        assert!(root_listing.entries[1].selectable);
        assert_eq!(root_listing.entries[3].name, "skills");
        assert!(!root_listing.entries[3].selectable);
        assert_eq!(
            root_listing.entries[3].disabled_reason,
            Some(SyncExtraBrowseDisabledReason::SkillsSsot)
        );
        assert_eq!(root_listing.entries[4].name, " leading-space.txt");
        assert!(!root_listing.entries[4].selectable);
        assert_eq!(
            root_listing.entries[4].disabled_reason,
            Some(SyncExtraBrowseDisabledReason::InvalidName)
        );
        assert_eq!(root_listing.entries[6].name, "alpha.txt");
        assert_eq!(root_listing.entries[6].kind, SyncExtraBrowseEntryKind::File);
        assert_eq!(root_listing.entries[6].size_bytes, Some(5));

        let sub_listing = list_sync_extra_root_entries_with_root(
            SyncExtraRoot::Claude,
            Some("hooks/"),
            |_| Ok(root_dir.clone()),
            std::slice::from_ref(&ssot_dir),
            &no_hints,
        )
        .unwrap();
        assert_eq!(sub_listing.current_dir, "hooks");
        assert_eq!(
            sub_listing
                .entries
                .iter()
                .map(|e| (e.relative_path.as_str(), e.kind))
                .collect::<Vec<_>>(),
            vec![
                ("hooks/sub", SyncExtraBrowseEntryKind::Dir),
                ("hooks/guard.sh", SyncExtraBrowseEntryKind::File),
            ]
        );

        // 不存在的根目录或子目录返回 exists = false，不报错
        let missing_root = list_sync_extra_root_entries_with_root(
            SyncExtraRoot::Codex,
            None,
            |_| Ok(tmp.path().join("missing-root")),
            &[],
            &no_hints,
        )
        .unwrap();
        assert!(!missing_root.exists);
        assert!(missing_root.entries.is_empty());

        let missing_sub = list_sync_extra_root_entries_with_root(
            SyncExtraRoot::Claude,
            Some("not-created-yet"),
            |_| Ok(root_dir.clone()),
            &[],
            &no_hints,
        )
        .unwrap();
        assert!(!missing_sub.exists);

        // 拒绝越界路径、含首尾空白的目录名与将文件当作子目录浏览
        for bad_sub in [
            "../outside",
            "/etc",
            "C:/Windows",
            "alpha.txt",
            " leading-dir",
            "hooks ",
        ] {
            assert!(
                list_sync_extra_root_entries_with_root(
                    SyncExtraRoot::Claude,
                    Some(bad_sub),
                    |_| Ok(root_dir.clone()),
                    &[],
                    &no_hints,
                )
                .is_err(),
                "expected error for subdir {bad_sub:?}"
            );
        }

        // 若当前环境允许创建符号链接，验证符号链接被标记为不可选且无法进入
        let external = tmp.path().join("external");
        fs::create_dir_all(&external).unwrap();
        let link_path = root_dir.join("linked-dir");
        #[cfg(unix)]
        let symlink_created = std::os::unix::fs::symlink(&external, &link_path).is_ok();
        #[cfg(windows)]
        let symlink_created = std::os::windows::fs::symlink_dir(&external, &link_path).is_ok();

        if symlink_created {
            let listing = list_sync_extra_root_entries_with_root(
                SyncExtraRoot::Claude,
                None,
                |_| Ok(root_dir.clone()),
                &[],
                &no_hints,
            )
            .unwrap();
            let linked = listing
                .entries
                .iter()
                .find(|e| e.name == "linked-dir")
                .expect("linked-dir entry should be listed");
            assert_eq!(linked.kind, SyncExtraBrowseEntryKind::Symlink);
            assert!(!linked.selectable);
            assert_eq!(
                linked.disabled_reason,
                Some(SyncExtraBrowseDisabledReason::Symlink)
            );
            assert!(list_sync_extra_root_entries_with_root(
                SyncExtraRoot::Claude,
                Some("linked-dir"),
                |_| Ok(root_dir.clone()),
                &[],
                &no_hints,
            )
            .is_err());
        }
    }

    #[test]
    fn browse_root_truncates_large_directories() {
        let tmp = tempdir().unwrap();
        let root_dir = tmp.path().join("large");
        fs::create_dir_all(&root_dir).unwrap();
        for idx in 0..(MAX_BROWSE_ENTRIES + 5) {
            fs::write(root_dir.join(format!("item-{idx:04}.txt")), "").unwrap();
        }

        let result = list_sync_extra_root_entries_with_root(
            SyncExtraRoot::Claude,
            None,
            |_| Ok(root_dir.clone()),
            &[],
            &ManagedFileHints::default(),
        )
        .unwrap();
        assert!(result.exists);
        assert!(result.truncated);
        assert_eq!(result.entries.len(), MAX_BROWSE_ENTRIES);
    }

    #[test]
    fn zip_archive_segment_guard_blocks_unportable_nested_names() {
        assert!(is_safe_archive_segment(".mcp.json"));
        assert!(is_safe_archive_segment("guard.sh"));
        for bad in [
            "",
            ".",
            "..",
            "aux.js",
            "CON.txt",
            "nul",
            "2026-04-01T12:00:00.json",
            "trailing.",
            "trailing ",
            "a\\b",
            "bad\x07name",
        ] {
            assert!(
                !is_safe_archive_segment(bad),
                "expected archive segment rejection for {bad:?}"
            );
        }

        #[cfg(unix)]
        {
            let tmp = tempdir().unwrap();
            let root_dir = tmp.path().join("claude");
            fs::create_dir_all(root_dir.join("plugins")).unwrap();
            fs::write(root_dir.join("plugins/good.json"), "{}").unwrap();
            fs::write(root_dir.join("plugins/aux.js"), "bad").unwrap();
            fs::write(root_dir.join("plugins/2026-04-01T12:00:00.json"), "bad").unwrap();

            let zip_path = tmp.path().join(REMOTE_EXTRA_ZIP);
            let entries = vec![entry(SyncExtraRoot::Claude, "plugins", true)];
            assert!(
                zip_extra_paths_with_roots(&entries, &zip_path, |_| Ok(root_dir.clone()), &[],)
                    .unwrap()
            );

            let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
            let extracted_plugins = staged.entry_source(SyncExtraRoot::Claude, "plugins");
            assert!(extracted_plugins.join("good.json").exists());
            assert!(!extracted_plugins.join("aux.js").exists());
            assert!(!extracted_plugins.join("2026-04-01T12:00:00.json").exists());
        }
    }

    #[test]
    fn apply_skips_identical_file_without_creating_backup_entry() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_claude = src_tmp.path().join("claude");
        let dst_claude = dst_tmp.path().join("claude");
        fs::create_dir_all(&src_claude).unwrap();
        fs::create_dir_all(&dst_claude).unwrap();

        let large_bin = vec![0x5Au8; 100_000];
        fs::write(src_claude.join("statusline.exe"), &large_bin).unwrap();
        fs::write(dst_claude.join("statusline.exe"), &large_bin).unwrap();
        fs::write(src_claude.join("empty.txt"), b"").unwrap();
        fs::write(dst_claude.join("empty.txt"), b"").unwrap();
        fs::write(src_claude.join("hooks.json"), r#"{"v":2}"#).unwrap();
        fs::write(dst_claude.join("hooks.json"), r#"{"v":1}"#).unwrap();

        let entries = vec![
            entry(SyncExtraRoot::Claude, "statusline.exe", true),
            entry(SyncExtraRoot::Claude, "empty.txt", true),
            entry(SyncExtraRoot::Claude, "hooks.json", true),
        ];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(
            zip_extra_paths_with_roots(&entries, &zip_path, |_| Ok(src_claude.clone()), &[])
                .unwrap()
        );

        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        let backup =
            apply_staged_extra_paths_with_roots(&staged, &entries, |_| Ok(dst_claude.clone()), &[])
                .unwrap();

        assert_eq!(backup.targets.len(), 1);
        assert_eq!(backup.targets[0].target, dst_claude.join("hooks.json"));
        assert_eq!(
            fs::read_to_string(dst_claude.join("hooks.json")).unwrap(),
            r#"{"v":2}"#
        );
        assert_eq!(
            fs::read(dst_claude.join("statusline.exe")).unwrap(),
            large_bin
        );
        assert!(fs::read(dst_claude.join("empty.txt")).unwrap().is_empty());

        let tx_dirs = fs::read_dir(&dst_claude)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".extra-restore-")
            })
            .count();
        assert_eq!(tx_dirs, 1);

        backup.rollback().unwrap();
        assert_eq!(
            fs::read_to_string(dst_claude.join("hooks.json")).unwrap(),
            r#"{"v":1}"#
        );
        assert_eq!(
            fs::read(dst_claude.join("statusline.exe")).unwrap(),
            large_bin
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let script_src = src_claude.join("guard.sh");
            let script_dst = dst_claude.join("guard.sh");
            fs::write(&script_src, "#!/bin/sh\necho ok\n").unwrap();
            fs::write(&script_dst, "#!/bin/sh\necho ok\n").unwrap();
            fs::set_permissions(&script_src, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&script_dst, fs::Permissions::from_mode(0o644)).unwrap();

            let script_entries = vec![entry(SyncExtraRoot::Claude, "guard.sh", true)];
            let script_zip = src_tmp.path().join("script.zip");
            assert!(zip_extra_paths_with_roots(
                &script_entries,
                &script_zip,
                |_| Ok(src_claude.clone()),
                &[],
            )
            .unwrap());

            let script_staged =
                extract_extra_zip_to_staging(&fs::read(&script_zip).unwrap()).unwrap();
            let script_backup = apply_staged_extra_paths_with_roots(
                &script_staged,
                &script_entries,
                |_| Ok(dst_claude.clone()),
                &[],
            )
            .unwrap();
            assert_eq!(script_backup.targets.len(), 1);
            let mode = fs::metadata(&script_dst).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
            script_backup.commit();
        }
    }

    #[test]
    fn retry_on_windows_lock_retries_only_lock_errors_within_budget() {
        let mut attempts = 0usize;
        let mut delays = Vec::new();
        retry_on_windows_lock(
            || {
                attempts += 1;
                match attempts {
                    1 => Err(std::io::Error::from_raw_os_error(
                        WINDOWS_ERROR_ACCESS_DENIED,
                    )),
                    2 => Err(std::io::Error::from_raw_os_error(
                        WINDOWS_ERROR_SHARING_VIOLATION,
                    )),
                    _ => Ok(()),
                }
            },
            &[100, 200, 300],
            |d| delays.push(d.as_millis() as u64),
        )
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(delays, vec![100, 200]);

        let mut exhausted_attempts = 0usize;
        let mut exhausted_delays = Vec::new();
        let err = retry_on_windows_lock(
            || {
                exhausted_attempts += 1;
                Err(std::io::Error::from_raw_os_error(
                    WINDOWS_ERROR_ACCESS_DENIED,
                ))
            },
            &[10, 20, 30],
            |d| exhausted_delays.push(d.as_millis() as u64),
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(WINDOWS_ERROR_ACCESS_DENIED));
        assert_eq!(exhausted_attempts, 4);
        assert_eq!(exhausted_delays, vec![10, 20, 30]);

        let mut non_retryable_attempts = 0usize;
        let mut non_retryable_delays = Vec::new();
        let err = retry_on_windows_lock(
            || {
                non_retryable_attempts += 1;
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
            },
            &[10, 20],
            |d| non_retryable_delays.push(d.as_millis() as u64),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(non_retryable_attempts, 1);
        assert!(non_retryable_delays.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn apply_handles_windows_locked_file_via_skip_and_retry() {
        use std::os::windows::fs::OpenOptionsExt;

        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_claude = src_tmp.path().join("claude");
        let dst_claude = dst_tmp.path().join("claude");
        fs::create_dir_all(&src_claude).unwrap();
        fs::create_dir_all(&dst_claude).unwrap();

        let src_bin = src_claude.join("statusline.exe");
        let dst_bin = dst_claude.join("statusline.exe");

        // 1. 内容一致且目标被只读共享锁（禁止 rename/delete）持有时直接跳过
        fs::write(&src_bin, b"MZ-same").unwrap();
        fs::write(&dst_bin, b"MZ-same").unwrap();
        let bin_entries = vec![entry(SyncExtraRoot::Claude, "statusline.exe", true)];
        let same_zip = src_tmp.path().join("same.zip");
        assert!(zip_extra_paths_with_roots(
            &bin_entries,
            &same_zip,
            |_| Ok(src_claude.clone()),
            &[]
        )
        .unwrap());
        let same_staged = extract_extra_zip_to_staging(&fs::read(&same_zip).unwrap()).unwrap();

        let read_only_lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&dst_bin)
            .unwrap();
        assert!(fs::rename(&dst_bin, dst_claude.join("probe.exe")).is_err());

        let backup = apply_staged_extra_paths_with_roots(
            &same_staged,
            &bin_entries,
            |_| Ok(dst_claude.clone()),
            &[],
        )
        .unwrap();
        assert!(backup.targets.is_empty());
        drop(read_only_lock);

        // 2. 内容不同且目标被短暂独占锁持有 250ms，重试后应成功替换
        fs::write(&src_bin, b"MZ-new").unwrap();
        let update_zip = src_tmp.path().join("update.zip");
        assert!(zip_extra_paths_with_roots(
            &bin_entries,
            &update_zip,
            |_| Ok(src_claude.clone()),
            &[],
        )
        .unwrap());
        let update_staged = extract_extra_zip_to_staging(&fs::read(&update_zip).unwrap()).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let lock_path = dst_bin.clone();
        let holder = std::thread::spawn(move || {
            let _lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&lock_path)
                .unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(250));
        });
        rx.recv().unwrap();

        let backup = apply_staged_extra_paths_with_roots(
            &update_staged,
            &bin_entries,
            |_| Ok(dst_claude.clone()),
            &[],
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 1);
        assert_eq!(fs::read(&dst_bin).unwrap(), b"MZ-new");
        backup.commit();
        holder.join().unwrap();

        // 3. 持续持锁超出重试预算时，返回错误并回滚前面已替换的项
        fs::write(src_claude.join("hooks.json"), r#"{"v":2}"#).unwrap();
        fs::write(dst_claude.join("hooks.json"), r#"{"v":1}"#).unwrap();
        fs::write(&src_bin, b"MZ-v3").unwrap();
        let multi_entries = vec![
            entry(SyncExtraRoot::Claude, "hooks.json", true),
            entry(SyncExtraRoot::Claude, "statusline.exe", true),
        ];
        let fail_zip = src_tmp.path().join("fail.zip");
        assert!(zip_extra_paths_with_roots(
            &multi_entries,
            &fail_zip,
            |_| Ok(src_claude.clone()),
            &[],
        )
        .unwrap());
        let fail_staged = extract_extra_zip_to_staging(&fs::read(&fail_zip).unwrap()).unwrap();

        let persistent_lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&dst_bin)
            .unwrap();
        let result = apply_staged_extra_paths_with_roots(
            &fail_staged,
            &multi_entries,
            |_| Ok(dst_claude.clone()),
            &[],
        );
        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(dst_claude.join("hooks.json")).unwrap(),
            r#"{"v":1}"#
        );
        drop(persistent_lock);
    }

    #[test]
    fn browse_root_marks_app_skills_ancestor_and_managed_file_hints() {
        let tmp = tempdir().unwrap();
        let gemini_dir = tmp.path().join(".gemini");
        let agy_skills = gemini_dir.join("config/skills");
        fs::create_dir_all(&agy_skills).unwrap();
        fs::create_dir_all(gemini_dir.join("skills")).unwrap();
        fs::write(gemini_dir.join("GEMINI.md"), "# prompt").unwrap();
        fs::write(gemini_dir.join("settings.json"), "{}").unwrap();
        fs::write(gemini_dir.join("custom.txt"), "ok").unwrap();
        fs::write(gemini_dir.join("config/AGENTS.md"), "# agy").unwrap();
        fs::write(gemini_dir.join("config/mcp_config.json"), "{}").unwrap();
        fs::write(gemini_dir.join("config/hooks.json"), "{}").unwrap();

        let managed_skills = vec![gemini_dir.join("skills"), agy_skills];
        let hints = ManagedFileHints {
            prompts: vec![
                gemini_dir.join("GEMINI.md"),
                gemini_dir.join("config/AGENTS.md"),
            ],
            mcp: vec![gemini_dir.join("config/mcp_config.json")],
            user_fields_only: vec![gemini_dir.join("settings.json")],
            builtin_config: vec![gemini_dir.join("config/hooks.json")],
        };

        // 根目录：skills 直接禁用为 SkillsSsot；config 包含下级 skills 标为 ContainsSkills；文件标对应 hint 且仍可选
        let root_listing = list_sync_extra_root_entries_with_root(
            SyncExtraRoot::Gemini,
            None,
            |_| Ok(gemini_dir.clone()),
            &managed_skills,
            &hints,
        )
        .unwrap();

        fn find<'a>(listing: &'a SyncExtraBrowseResult, name: &str) -> &'a SyncExtraBrowseEntry {
            listing
                .entries
                .iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("missing entry {name}"))
        }

        let skills_entry = find(&root_listing, "skills");
        assert!(!skills_entry.selectable);
        assert_eq!(
            skills_entry.disabled_reason,
            Some(SyncExtraBrowseDisabledReason::SkillsSsot)
        );

        let config_entry = find(&root_listing, "config");
        assert!(!config_entry.selectable);
        assert_eq!(
            config_entry.disabled_reason,
            Some(SyncExtraBrowseDisabledReason::ContainsSkills)
        );

        let prompt_entry = find(&root_listing, "GEMINI.md");
        assert!(prompt_entry.selectable);
        assert_eq!(
            prompt_entry.managed_hint,
            Some(SyncExtraBrowseManagedHint::Prompts)
        );

        let settings_entry = find(&root_listing, "settings.json");
        assert!(settings_entry.selectable);
        assert_eq!(
            settings_entry.managed_hint,
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );

        let custom_entry = find(&root_listing, "custom.txt");
        assert!(custom_entry.selectable);
        assert_eq!(custom_entry.managed_hint, None);

        // 进入 config 后，可勾选内部非 skills 文件并正确标注 Prompts / MCP / BuiltinConfig 提示，skills 本身被禁选
        let sub_listing = list_sync_extra_root_entries_with_root(
            SyncExtraRoot::Gemini,
            Some("config"),
            |_| Ok(gemini_dir.clone()),
            &managed_skills,
            &hints,
        )
        .unwrap();
        assert_eq!(
            find(&sub_listing, "skills").disabled_reason,
            Some(SyncExtraBrowseDisabledReason::SkillsSsot)
        );
        assert_eq!(
            find(&sub_listing, "AGENTS.md").managed_hint,
            Some(SyncExtraBrowseManagedHint::Prompts)
        );
        assert_eq!(
            find(&sub_listing, "mcp_config.json").managed_hint,
            Some(SyncExtraBrowseManagedHint::Mcp)
        );
        assert!(find(&sub_listing, "hooks.json").selectable);
        assert_eq!(
            find(&sub_listing, "hooks.json").managed_hint,
            Some(SyncExtraBrowseManagedHint::BuiltinConfig)
        );
    }

    #[test]
    fn validate_and_sync_exclude_app_skills_dirs() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_claude = src_tmp.path().join("claude");
        let dst_claude = dst_tmp.path().join("claude");
        fs::create_dir_all(src_claude.join("skills/demo")).unwrap();
        fs::write(src_claude.join("skills/demo/SKILL.md"), "# remote").unwrap();
        fs::write(src_claude.join("hooks.json"), r#"{"ok":true}"#).unwrap();
        fs::create_dir_all(dst_claude.join("skills/local")).unwrap();
        fs::write(dst_claude.join("skills/local/SKILL.md"), "# local").unwrap();

        let src_skills = vec![src_claude.join("skills")];
        let dst_skills = vec![dst_claude.join("skills")];

        // 保存校验拦截启用的 skills 及其子路径，允许禁用项通过
        assert!(validate_no_managed_skills_overlap_with_roots(
            &[entry(SyncExtraRoot::Claude, "skills", true)],
            |_| Ok(src_claude.clone()),
            &src_skills,
        )
        .is_err());
        assert!(validate_no_managed_skills_overlap_with_roots(
            &[entry(SyncExtraRoot::Claude, "skills/demo", true)],
            |_| Ok(src_claude.clone()),
            &src_skills,
        )
        .is_err());
        assert!(validate_no_managed_skills_overlap_with_roots(
            &[
                entry(SyncExtraRoot::Claude, "skills", false),
                entry(SyncExtraRoot::Claude, "hooks.json", true),
            ],
            |_| Ok(src_claude.clone()),
            &src_skills,
        )
        .is_ok());

        // 打包阶段自动跳过托管 skills 目录，仅打包其他有效项
        let entries = vec![
            entry(SyncExtraRoot::Claude, "skills", true),
            entry(SyncExtraRoot::Claude, "hooks.json", true),
        ];
        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(zip_extra_paths_with_roots(
            &entries,
            &zip_path,
            |_| Ok(src_claude.clone()),
            &src_skills,
        )
        .unwrap());
        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        assert!(!staged
            .entry_source(SyncExtraRoot::Claude, "skills")
            .exists());
        assert!(staged
            .entry_source(SyncExtraRoot::Claude, "hooks.json")
            .exists());

        // 即使旧快照里夹带了 skills 目录，还原阶段也会跳过，不覆盖本机 skills
        let legacy_zip = src_tmp.path().join("legacy.zip");
        assert!(
            zip_extra_paths_with_roots(&entries, &legacy_zip, |_| Ok(src_claude.clone()), &[],)
                .unwrap()
        );
        let legacy_staged = extract_extra_zip_to_staging(&fs::read(&legacy_zip).unwrap()).unwrap();
        let backup = apply_staged_extra_paths_with_roots(
            &legacy_staged,
            &entries,
            |_| Ok(dst_claude.clone()),
            &dst_skills,
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 1);
        assert!(dst_claude.join("skills/local/SKILL.md").exists());
        assert!(!dst_claude.join("skills/demo").exists());
        assert_eq!(
            fs::read_to_string(dst_claude.join("hooks.json")).unwrap(),
            r#"{"ok":true}"#
        );
        backup.commit();
    }

    #[test]
    fn collect_managed_paths_cover_apps_and_skip_pi_prompt() {
        let skills_dirs = collect_managed_skills_dirs();
        let claude_skills = canonical_or_normalized_path(
            &SyncExtraRoot::Claude.resolve_dir().unwrap().join("skills"),
        );
        let qoder_skills = canonical_or_normalized_path(
            &SyncExtraRoot::Qoder.resolve_dir().unwrap().join("skills"),
        );
        let qoder_cn_skills = canonical_or_normalized_path(
            &SyncExtraRoot::QoderCn.resolve_dir().unwrap().join("skills"),
        );
        let workbuddy_dir = SyncExtraRoot::Workbuddy.resolve_dir().unwrap();
        let workbuddy_ai_dir = SyncExtraRoot::WorkbuddyAi.resolve_dir().unwrap();
        assert_ne!(
            canonical_or_normalized_path(&workbuddy_dir),
            canonical_or_normalized_path(&workbuddy_ai_dir)
        );
        let workbuddy_skills = canonical_or_normalized_path(&workbuddy_dir.join("skills"));
        let workbuddy_ai_skills = canonical_or_normalized_path(&workbuddy_ai_dir.join("skills"));
        assert!(skills_dirs.iter().any(|d| paths_equal(d, &claude_skills)));
        assert!(skills_dirs.iter().any(|d| paths_equal(d, &qoder_skills)));
        assert!(skills_dirs.iter().any(|d| paths_equal(d, &qoder_cn_skills)));
        assert!(skills_dirs
            .iter()
            .any(|d| paths_equal(d, &workbuddy_skills)));
        assert!(skills_dirs
            .iter()
            .any(|d| paths_equal(d, &workbuddy_ai_skills)));

        let hints = collect_managed_file_hints().normalized();
        let claude_prompt = canonical_or_normalized_path(
            &SyncExtraRoot::Claude
                .resolve_dir()
                .unwrap()
                .join("CLAUDE.md"),
        );
        assert_eq!(
            hints.classify(&claude_prompt),
            Some(SyncExtraBrowseManagedHint::Prompts)
        );
        for wb_dir in [&workbuddy_dir, &workbuddy_ai_dir] {
            let wb_prompt = canonical_or_normalized_path(&wb_dir.join("MEMORY.md"));
            assert_eq!(
                hints.classify(&wb_prompt),
                Some(SyncExtraBrowseManagedHint::Prompts)
            );
            let wb_mcp = canonical_or_normalized_path(&wb_dir.join("mcp.json"));
            assert_eq!(
                hints.classify(&wb_mcp),
                Some(SyncExtraBrowseManagedHint::Mcp)
            );
            let wb_models = canonical_or_normalized_path(&wb_dir.join("models.json"));
            assert_eq!(
                hints.classify(&wb_models),
                Some(SyncExtraBrowseManagedHint::BuiltinConfig)
            );
        }
        let codebuddy_mcp = canonical_or_normalized_path(
            &SyncExtraRoot::Codebuddy
                .resolve_dir()
                .unwrap()
                .join(".mcp.json"),
        );
        assert_eq!(
            hints.classify(&codebuddy_mcp),
            Some(SyncExtraBrowseManagedHint::Mcp)
        );
        let claude_settings =
            canonical_or_normalized_path(&crate::config::get_claude_settings_path());
        assert_eq!(
            hints.classify(&claude_settings),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        let codex_config =
            canonical_or_normalized_path(&crate::codex_config::get_codex_config_path());
        assert_eq!(
            hints.classify(&codex_config),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        let codex_auth = canonical_or_normalized_path(&crate::codex_config::get_codex_auth_path());
        assert_eq!(
            hints.classify(&codex_auth),
            Some(SyncExtraBrowseManagedHint::BuiltinConfig)
        );
        let gemini_settings =
            canonical_or_normalized_path(&crate::gemini_config::get_gemini_settings_path());
        assert_eq!(
            hints.classify(&gemini_settings),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        let gemini_env = canonical_or_normalized_path(&crate::gemini_config::get_gemini_env_path());
        assert_eq!(
            hints.classify(&gemini_env),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        let grok_config = canonical_or_normalized_path(&crate::grok_config::get_grok_config_path());
        assert_eq!(
            hints.classify(&grok_config),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        let agy_config = canonical_or_normalized_path(&crate::agy_config::gateway_config_path());
        assert_eq!(
            hints.classify(&agy_config),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        for edition in crate::qoder_config::QoderEdition::ALL {
            let qoder_settings = canonical_or_normalized_path(
                &crate::qoder_config::data_dir(edition).join("settings.json"),
            );
            assert_eq!(
                hints.classify(&qoder_settings),
                Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
            );
        }
        let opencode_json = canonical_or_normalized_path(
            &crate::opencode_config::get_opencode_dir().join("opencode.json"),
        );
        assert_eq!(
            hints.classify(&opencode_json),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        let opencode_jsonc = canonical_or_normalized_path(
            &crate::opencode_config::get_opencode_dir().join("opencode.jsonc"),
        );
        assert_eq!(
            hints.classify(&opencode_jsonc),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        let openclaw_json =
            canonical_or_normalized_path(&crate::openclaw_config::get_openclaw_config_path());
        assert_eq!(
            hints.classify(&openclaw_json),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        if let Ok(omp_dir) = crate::omp_config::get_omp_agent_dir() {
            let omp_models = canonical_or_normalized_path(&omp_dir.join("models.yml"));
            assert_eq!(
                hints.classify(&omp_models),
                Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
            );
        }
        let kimi_toml = canonical_or_normalized_path(&crate::kimi_config::config_path());
        assert_eq!(
            hints.classify(&kimi_toml),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        let hermes_yaml =
            canonical_or_normalized_path(&crate::hermes_config::get_hermes_config_path());
        assert_eq!(
            hints.classify(&hermes_yaml),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        let mcode_yaml = canonical_or_normalized_path(&crate::mcode_config::config_path());
        assert_eq!(
            hints.classify(&mcode_yaml),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        let zcode_cli =
            canonical_or_normalized_path(&crate::zcode_config::get_zcode_cli_config_path());
        assert_eq!(
            hints.classify(&zcode_cli),
            Some(SyncExtraBrowseManagedHint::Mcp)
        );
        let normalized_rules = normalize_managed_config_rules(&collect_managed_config_rules());
        assert_eq!(
            find_managed_config_kind(&zcode_cli, &normalized_rules),
            Some(ManagedConfigKind::ZCodeCliConfigJson)
        );
        let agy_mcp = canonical_or_normalized_path(
            &crate::agy_config::customizations_dir().join("mcp_config.json"),
        );
        assert_eq!(
            hints.classify(&agy_mcp),
            Some(SyncExtraBrowseManagedHint::Mcp)
        );
        assert_eq!(
            find_managed_config_kind(&agy_mcp, &normalized_rules),
            Some(ManagedConfigKind::McpServersJson)
        );
        if let Ok(pi_dir) = SyncExtraRoot::Pi.resolve_dir() {
            let pi_prompt = canonical_or_normalized_path(&pi_dir.join("AGENTS.md"));
            assert_eq!(hints.classify(&pi_prompt), None);
        }
    }

    #[test]
    fn claude_settings_json_strips_managed_fields_and_merges_preserving_proxy() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_claude = src_tmp.path().join(".claude");
        let dst_claude = dst_tmp.path().join(".claude");
        fs::create_dir_all(&src_claude).unwrap();
        fs::create_dir_all(&dst_claude).unwrap();

        let src_settings = src_claude.join("settings.json");
        let dst_settings = dst_claude.join("settings.json");
        fs::write(
            &src_settings,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://src-relay.example",
                    "ANTHROPIC_AUTH_TOKEN": "sk-src-secret",
                    "CLAUDE_CODE_USE_BEDROCK": "1",
                    "CLAUDE_CODE_MAX_CONTEXT_TOKENS": "200000",
                    "API_TIMEOUT_MS": "300000",
                    "CUSTOM_USER_FLAG": "enabled"
                },
                "model": "claude-sonnet-4-6",
                "apiKeyHelper": "/usr/local/bin/helper",
                "hooks": {
                    "PreToolUse": [
                        {
                            "matcher": "Bash",
                            "hooks": [{ "type": "command", "command": "node ~/.claude/hooks/guard.js" }]
                        }
                    ]
                },
                "statusLine": { "type": "command", "command": "cc-status" },
                "permissions": { "allow": ["Read"] }
            }))
            .unwrap(),
        )
        .unwrap();

        // 目标机正处于本地代理接管模式，且使用 4 空格缩进 + CRLF
        let dst_initial = "{\r\n    \"env\": {\r\n        \"ANTHROPIC_BASE_URL\": \"http://127.0.0.1:18888\",\r\n        \"ANTHROPIC_AUTH_TOKEN\": \"PROXY_MANAGED\",\r\n        \"CLAUDE_CODE_DISABLE_THINKING\": \"1\",\r\n        \"OBSOLETE_USER_VAR\": \"old\"\r\n    },\r\n    \"model\": \"claude-opus-4-6\",\r\n    \"obsoleteTop\": true\r\n}\r\n";
        fs::write(&dst_settings, dst_initial).unwrap();

        let entries = vec![entry(SyncExtraRoot::Claude, "settings.json", true)];
        let src_rules = vec![ManagedConfigRule {
            path: src_settings.clone(),
            kind: ManagedConfigKind::ClaudeSettingsJson,
        }];
        let dst_rules = vec![ManagedConfigRule {
            path: dst_settings.clone(),
            kind: ManagedConfigKind::ClaudeSettingsJson,
        }];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |_| Ok(src_claude.clone()),
            &[],
            &src_rules,
        )
        .unwrap());

        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        let archived: Value = serde_json::from_str(
            &fs::read_to_string(staged.entry_source(SyncExtraRoot::Claude, "settings.json"))
                .unwrap(),
        )
        .unwrap();
        assert!(archived.get("model").is_none());
        assert!(archived.get("apiKeyHelper").is_none());
        assert!(archived["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert!(archived["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert!(archived["env"].get("CLAUDE_CODE_USE_BEDROCK").is_none());
        assert!(archived["env"]
            .get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .is_none());
        assert_eq!(archived["env"]["API_TIMEOUT_MS"], "300000");
        assert_eq!(archived["env"]["CUSTOM_USER_FLAG"], "enabled");
        assert!(archived["hooks"]["PreToolUse"].is_array());
        assert_eq!(archived["statusLine"]["command"], "cc-status");

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_claude.clone()),
            &[],
            &dst_rules,
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 1);
        backup.commit();

        let merged_raw = fs::read_to_string(&dst_settings).unwrap();
        assert!(merged_raw.contains("\r\n"), "should preserve CRLF style");
        assert!(
            merged_raw.contains("\r\n    \"env\""),
            "should preserve 4-space indent"
        );
        let merged: Value = serde_json::from_str(&merged_raw).unwrap();
        assert_eq!(
            merged["env"]["ANTHROPIC_BASE_URL"],
            "http://127.0.0.1:18888"
        );
        assert_eq!(merged["env"]["ANTHROPIC_AUTH_TOKEN"], "PROXY_MANAGED");
        assert_eq!(merged["env"]["CLAUDE_CODE_DISABLE_THINKING"], "1");
        assert_eq!(merged["model"], "claude-opus-4-6");
        assert_eq!(merged["env"]["API_TIMEOUT_MS"], "300000");
        assert_eq!(merged["env"]["CUSTOM_USER_FLAG"], "enabled");
        assert!(merged["env"].get("OBSOLETE_USER_VAR").is_none());
        assert!(merged.get("obsoleteTop").is_none());
        assert!(merged["hooks"]["PreToolUse"].is_array());
        assert_eq!(merged["statusLine"]["command"], "cc-status");
        assert_eq!(merged["permissions"]["allow"][0], "Read");

        // 二次还原必须幂等（跳过写盘）
        let idempotent = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_claude.clone()),
            &[],
            &dst_rules,
        )
        .unwrap();
        assert!(idempotent.targets.is_empty());

        // 即使远端归档未经剥离（模拟旧版快照或被篡改），还原端也必须保护本地托管字段
        let unstripped_zip = src_tmp.path().join("unstripped.zip");
        assert!(zip_extra_paths_with_roots(
            &entries,
            &unstripped_zip,
            |_| Ok(src_claude.clone()),
            &[],
        )
        .unwrap());
        let unstripped_staged =
            extract_extra_zip_to_staging(&fs::read(&unstripped_zip).unwrap()).unwrap();
        let defensive = apply_staged_extra_paths_with_rules(
            &unstripped_staged,
            &entries,
            |_| Ok(dst_claude.clone()),
            &[],
            &dst_rules,
        )
        .unwrap();
        assert!(defensive.targets.is_empty());
        let after_defensive: Value =
            serde_json::from_str(&fs::read_to_string(&dst_settings).unwrap()).unwrap();
        assert_eq!(
            after_defensive["env"]["ANTHROPIC_BASE_URL"],
            "http://127.0.0.1:18888"
        );
        assert_eq!(after_defensive["model"], "claude-opus-4-6");

        // 源机删除全部用户字段仅保留托管字段时，目标机同步清除用户字段且本地托管字段不变
        fs::write(
            &src_settings,
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"sk-only"},"model":"claude-sonnet-4-6"}"#,
        )
        .unwrap();
        let cleared_zip = src_tmp.path().join("cleared.zip");
        assert!(zip_extra_paths_with_rules(
            &entries,
            &cleared_zip,
            |_| Ok(src_claude.clone()),
            &[],
            &src_rules,
        )
        .unwrap());
        let cleared_staged =
            extract_extra_zip_to_staging(&fs::read(&cleared_zip).unwrap()).unwrap();
        let cleared_backup = apply_staged_extra_paths_with_rules(
            &cleared_staged,
            &entries,
            |_| Ok(dst_claude.clone()),
            &[],
            &dst_rules,
        )
        .unwrap();
        assert_eq!(cleared_backup.targets.len(), 1);
        cleared_backup.commit();

        let after_clear: Value =
            serde_json::from_str(&fs::read_to_string(&dst_settings).unwrap()).unwrap();
        assert_eq!(
            after_clear["env"]["ANTHROPIC_BASE_URL"],
            "http://127.0.0.1:18888"
        );
        assert_eq!(after_clear["env"]["ANTHROPIC_AUTH_TOKEN"], "PROXY_MANAGED");
        assert_eq!(after_clear["model"], "claude-opus-4-6");
        assert!(after_clear["env"].get("API_TIMEOUT_MS").is_none());
        assert!(after_clear.get("hooks").is_none());
        assert!(after_clear.get("statusLine").is_none());

        // 目标机原本没有 settings.json 时，正常写入纯净的用户配置
        let fresh_claude = dst_tmp.path().join("fresh-claude");
        let fresh_settings = fresh_claude.join("settings.json");
        let fresh_rules = vec![ManagedConfigRule {
            path: fresh_settings.clone(),
            kind: ManagedConfigKind::ClaudeSettingsJson,
        }];
        let fresh_backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(fresh_claude.clone()),
            &[],
            &fresh_rules,
        )
        .unwrap();
        fresh_backup.commit();
        let fresh_doc: Value =
            serde_json::from_str(&fs::read_to_string(&fresh_settings).unwrap()).unwrap();
        assert!(fresh_doc.get("model").is_none());
        assert_eq!(fresh_doc["env"]["API_TIMEOUT_MS"], "300000");
        assert!(fresh_doc["hooks"]["PreToolUse"].is_array());
    }

    #[test]
    fn codex_and_grok_toml_strip_and_merge_preserve_local_providers() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_codex = src_tmp.path().join(".codex");
        let dst_codex = dst_tmp.path().join(".codex");
        let src_grok = src_tmp.path().join(".grok");
        let dst_grok = dst_tmp.path().join(".grok");
        fs::create_dir_all(&src_codex).unwrap();
        fs::create_dir_all(&dst_codex).unwrap();
        fs::create_dir_all(&src_grok).unwrap();
        fs::create_dir_all(&dst_grok).unwrap();

        let src_codex_cfg = src_codex.join("config.toml");
        let dst_codex_cfg = dst_codex.join("config.toml");
        fs::write(
            &src_codex_cfg,
            r#"model_provider = "custom"
model = "gpt-remote"
web_search = "disabled"
approval_policy = "on-request"

[model_providers.custom]
name = "Remote"
base_url = "https://remote.example/v1"
experimental_bearer_token = "sk-remote"

[agents]
default_subagent_model = "gpt-remote-mini"
max_threads = 8

[memories]
extract_model = "gpt-remote-nano"
enabled = true

[features]
shell_snapshot = true
"#,
        )
        .unwrap();
        fs::write(
            &dst_codex_cfg,
            r#"model_provider = "custom"
model = "gpt-local"
sandbox_mode = "danger"

[model_providers.custom]
name = "LocalProxy"
base_url = "http://127.0.0.1:15721/v1"
experimental_bearer_token = "PROXY_MANAGED"

[agents]
default_subagent_model = "gpt-local-mini"
max_threads = 2
"#,
        )
        .unwrap();

        let src_grok_cfg = src_grok.join("config.toml");
        let dst_grok_cfg = dst_grok.join("config.toml");
        fs::write(
            &src_grok_cfg,
            r#"theme = "dark"

[models]
default = "remote-card"
temperature = 0.7

[model.remote-card]
model = "grok-4"
base_url = "https://remote-grok.example/v1"
api_key = "sk-grok-remote"
"#,
        )
        .unwrap();
        fs::write(
            &dst_grok_cfg,
            r#"theme = "light"

[models]
default = "local-proxy"

[model.local-proxy]
model = "grok-local"
base_url = "http://127.0.0.1:15721/v1"
api_key = "PROXY_MANAGED"
"#,
        )
        .unwrap();

        let entries = vec![
            entry(SyncExtraRoot::Codex, "config.toml", true),
            entry(SyncExtraRoot::Grokbuild, "config.toml", true),
        ];
        let src_rules = vec![
            ManagedConfigRule {
                path: src_codex_cfg.clone(),
                kind: ManagedConfigKind::CodexConfigToml,
            },
            ManagedConfigRule {
                path: src_grok_cfg.clone(),
                kind: ManagedConfigKind::GrokConfigToml,
            },
        ];
        let dst_rules = vec![
            ManagedConfigRule {
                path: dst_codex_cfg.clone(),
                kind: ManagedConfigKind::CodexConfigToml,
            },
            ManagedConfigRule {
                path: dst_grok_cfg.clone(),
                kind: ManagedConfigKind::GrokConfigToml,
            },
        ];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |root| match root {
                SyncExtraRoot::Codex => Ok(src_codex.clone()),
                SyncExtraRoot::Grokbuild => Ok(src_grok.clone()),
                _ => unreachable!(),
            },
            &[],
            &src_rules,
        )
        .unwrap());

        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        let archived_codex =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Codex, "config.toml")).unwrap();
        assert!(!archived_codex.contains("sk-remote"));
        assert!(!archived_codex.contains("model_providers"));
        assert!(!archived_codex.contains("gpt-remote"));
        assert!(!archived_codex.contains("web_search"));
        assert!(archived_codex.contains("approval_policy = \"on-request\""));
        assert!(archived_codex.contains("max_threads = 8"));
        assert!(archived_codex.contains("shell_snapshot = true"));

        let archived_grok =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Grokbuild, "config.toml"))
                .unwrap();
        assert!(!archived_grok.contains("sk-grok-remote"));
        assert!(!archived_grok.contains("remote-card"));
        assert!(archived_grok.contains("theme = \"dark\""));
        assert!(archived_grok.contains("temperature = 0.7"));

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Codex => Ok(dst_codex.clone()),
                SyncExtraRoot::Grokbuild => Ok(dst_grok.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 2);
        backup.commit();

        let merged_codex: DocumentMut = fs::read_to_string(&dst_codex_cfg)
            .unwrap()
            .parse()
            .expect("merged codex toml must be valid");
        assert_eq!(merged_codex["model_provider"].as_str(), Some("custom"));
        assert_eq!(merged_codex["model"].as_str(), Some("gpt-local"));
        assert_eq!(
            merged_codex["model_providers"]["custom"]["base_url"].as_str(),
            Some("http://127.0.0.1:15721/v1")
        );
        assert_eq!(
            merged_codex["model_providers"]["custom"]["experimental_bearer_token"].as_str(),
            Some("PROXY_MANAGED")
        );
        assert_eq!(
            merged_codex["agents"]["default_subagent_model"].as_str(),
            Some("gpt-local-mini")
        );
        assert_eq!(merged_codex["agents"]["max_threads"].as_integer(), Some(8));
        assert_eq!(merged_codex["memories"]["enabled"].as_bool(), Some(true));
        assert!(merged_codex["memories"].get("extract_model").is_none());
        assert_eq!(merged_codex["approval_policy"].as_str(), Some("on-request"));
        assert!(merged_codex.get("sandbox_mode").is_none());
        assert_eq!(
            merged_codex["features"]["shell_snapshot"].as_bool(),
            Some(true)
        );

        let merged_grok: DocumentMut = fs::read_to_string(&dst_grok_cfg)
            .unwrap()
            .parse()
            .expect("merged grok toml must be valid");
        assert_eq!(merged_grok["theme"].as_str(), Some("dark"));
        assert_eq!(
            merged_grok["models"]["default"].as_str(),
            Some("local-proxy")
        );
        assert_eq!(merged_grok["models"]["temperature"].as_float(), Some(0.7));
        assert_eq!(
            merged_grok["model"]["local-proxy"]["base_url"].as_str(),
            Some("http://127.0.0.1:15721/v1")
        );
        assert!(merged_grok["model"].get("remote-card").is_none());

        // 二次还原完全幂等
        let second = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Codex => Ok(dst_codex.clone()),
                SyncExtraRoot::Grokbuild => Ok(dst_grok.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert!(second.targets.is_empty());
    }

    #[test]
    fn gemini_and_agy_configs_strip_merge_including_nested_directory() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_gemini = src_tmp.path().join(".gemini");
        let dst_gemini = dst_tmp.path().join(".gemini");
        fs::create_dir_all(src_gemini.join("config")).unwrap();
        fs::create_dir_all(dst_gemini.join("config")).unwrap();

        let src_settings = src_gemini.join("settings.json");
        let dst_settings = dst_gemini.join("settings.json");
        fs::write(
            &src_settings,
            r#"{"security":{"auth":{"selectedType":"gemini-api-key","useExternal":true}},"model":{"name":"gemini-remote","compressionThreshold":0.6},"ui":{"theme":"dark"}}"#,
        )
        .unwrap();
        fs::write(
            &dst_settings,
            r#"{"security":{"auth":{"selectedType":"oauth-personal"}},"model":{"name":"gemini-local"},"ui":{"theme":"light"},"stale":1}"#,
        )
        .unwrap();

        let src_env = src_gemini.join(".env");
        let dst_env = dst_gemini.join(".env");
        fs::write(
            &src_env,
            "\u{feff}# shared env\r\nGEMINI_API_KEY=sk-remote\r\nGOOGLE_GEMINI_BASE_URL=https://remote.example\r\nGEMINI_SANDBOX=docker\r\nDEBUG=1\r\n",
        )
        .unwrap();
        fs::write(
            &dst_env,
            "\u{feff}export GEMINI_API_KEY=PROXY_MANAGED\r\nGOOGLE_GEMINI_BASE_URL=http://127.0.0.1:15721\r\nDEBUG=0\r\n",
        )
        .unwrap();

        let src_agy = src_gemini.join("config/config.json");
        let dst_agy = dst_gemini.join("config/config.json");
        fs::write(
            &src_agy,
            r#"{"gateway":{"enabled":true,"apiKey":"sk-agy-remote"},"models":{"list":[]},"caCertPath":"/remote/ca.pem","plugins":{"enabled":["p1"]},"userSettings":{"telemetry":false}}"#,
        )
        .unwrap();
        fs::write(src_gemini.join("config/custom.txt"), "synced-sibling").unwrap();
        fs::write(
            &dst_agy,
            r#"{"gateway":{"enabled":true,"url":"http://127.0.0.1:15721/agy","apiKey":"PROXY_MANAGED"},"caCertPath":"/local/ca.pem","plugins":{"enabled":["old"]}}"#,
        )
        .unwrap();

        let entries = vec![
            entry(SyncExtraRoot::Gemini, "settings.json", true),
            entry(SyncExtraRoot::Gemini, ".env", true),
            entry(SyncExtraRoot::Gemini, "config", true),
        ];
        let src_rules = vec![
            ManagedConfigRule {
                path: src_settings.clone(),
                kind: ManagedConfigKind::GeminiSettingsJson,
            },
            ManagedConfigRule {
                path: src_env.clone(),
                kind: ManagedConfigKind::GeminiDotenv,
            },
            ManagedConfigRule {
                path: src_agy.clone(),
                kind: ManagedConfigKind::AgyConfigJson,
            },
        ];
        let dst_rules = vec![
            ManagedConfigRule {
                path: dst_settings.clone(),
                kind: ManagedConfigKind::GeminiSettingsJson,
            },
            ManagedConfigRule {
                path: dst_env.clone(),
                kind: ManagedConfigKind::GeminiDotenv,
            },
            ManagedConfigRule {
                path: dst_agy.clone(),
                kind: ManagedConfigKind::AgyConfigJson,
            },
        ];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |_| Ok(src_gemini.clone()),
            &[],
            &src_rules,
        )
        .unwrap());

        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        let archived_settings: Value = serde_json::from_str(
            &fs::read_to_string(staged.entry_source(SyncExtraRoot::Gemini, "settings.json"))
                .unwrap(),
        )
        .unwrap();
        assert!(archived_settings
            .pointer("/security/auth/selectedType")
            .is_none());
        assert!(archived_settings.pointer("/model/name").is_none());
        assert_eq!(archived_settings["security"]["auth"]["useExternal"], true);
        assert_eq!(archived_settings["model"]["compressionThreshold"], 0.6);

        let archived_env =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Gemini, ".env")).unwrap();
        assert!(!archived_env.contains("# shared env"));
        assert!(!archived_env.contains("sk-remote"));
        assert!(!archived_env.contains("GOOGLE_GEMINI_BASE_URL"));
        assert!(archived_env.contains("GEMINI_SANDBOX=docker"));

        let archived_agy: Value = serde_json::from_str(
            &fs::read_to_string(staged.entry_source(SyncExtraRoot::Gemini, "config/config.json"))
                .unwrap(),
        )
        .unwrap();
        assert!(archived_agy.get("gateway").is_none());
        assert!(archived_agy.get("models").is_none());
        assert!(archived_agy.get("caCertPath").is_none());
        assert_eq!(archived_agy["plugins"]["enabled"][0], "p1");

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_gemini.clone()),
            &[],
            &dst_rules,
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 3);
        backup.commit();

        let merged_settings: Value =
            serde_json::from_str(&fs::read_to_string(&dst_settings).unwrap()).unwrap();
        assert_eq!(
            merged_settings["security"]["auth"]["selectedType"],
            "oauth-personal"
        );
        assert_eq!(merged_settings["security"]["auth"]["useExternal"], true);
        assert_eq!(merged_settings["model"]["name"], "gemini-local");
        assert_eq!(merged_settings["model"]["compressionThreshold"], 0.6);
        assert_eq!(merged_settings["ui"]["theme"], "dark");
        assert!(merged_settings.get("stale").is_none());

        let merged_env = fs::read_to_string(&dst_env).unwrap();
        assert!(merged_env.starts_with('\u{feff}'), "should preserve BOM");
        assert!(merged_env.contains("\r\n"), "should preserve CRLF");
        assert!(merged_env.contains("GEMINI_SANDBOX=docker"));
        assert!(merged_env.contains("DEBUG=1"));
        assert!(!merged_env.contains("DEBUG=0"));
        assert!(merged_env.contains("export GEMINI_API_KEY=PROXY_MANAGED"));
        assert!(merged_env.contains("GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:15721"));

        let merged_agy: Value =
            serde_json::from_str(&fs::read_to_string(&dst_agy).unwrap()).unwrap();
        assert_eq!(merged_agy["gateway"]["url"], "http://127.0.0.1:15721/agy");
        assert_eq!(merged_agy["gateway"]["apiKey"], "PROXY_MANAGED");
        assert_eq!(merged_agy["caCertPath"], "/local/ca.pem");
        assert_eq!(merged_agy["plugins"]["enabled"][0], "p1");
        assert_eq!(merged_agy["userSettings"]["telemetry"], false);
        assert_eq!(
            fs::read_to_string(dst_gemini.join("config/custom.txt")).unwrap(),
            "synced-sibling"
        );

        // 单文件项二次还原幂等
        let single_entries = vec![
            entry(SyncExtraRoot::Gemini, "settings.json", true),
            entry(SyncExtraRoot::Gemini, ".env", true),
        ];
        let second = apply_staged_extra_paths_with_rules(
            &staged,
            &single_entries,
            |_| Ok(dst_gemini.clone()),
            &[],
            &dst_rules,
        )
        .unwrap();
        assert!(second.targets.is_empty());
    }

    #[test]
    fn managed_config_rejects_malformed_files_and_supports_rollback() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_claude = src_tmp.path().join(".claude");
        let dst_claude = dst_tmp.path().join(".claude");
        fs::create_dir_all(&src_claude).unwrap();
        fs::create_dir_all(&dst_claude).unwrap();

        let src_settings = src_claude.join("settings.json");
        let dst_settings = dst_claude.join("settings.json");
        let src_rules = vec![ManagedConfigRule {
            path: src_settings.clone(),
            kind: ManagedConfigKind::ClaudeSettingsJson,
        }];
        let dst_rules = vec![ManagedConfigRule {
            path: dst_settings.clone(),
            kind: ManagedConfigKind::ClaudeSettingsJson,
        }];
        let entries = vec![entry(SyncExtraRoot::Claude, "settings.json", true)];

        // 1. 损坏的 JSON 在打包阶段直接报错，绝不原样上传含密钥文本
        fs::write(
            &src_settings,
            "{ broken json \"ANTHROPIC_AUTH_TOKEN\":\"sk\" ",
        )
        .unwrap();
        let bad_zip = src_tmp.path().join("bad.zip");
        assert!(zip_extra_paths_with_rules(
            &entries,
            &bad_zip,
            |_| Ok(src_claude.clone()),
            &[],
            &src_rules,
        )
        .is_err());

        // 2. env 非对象在打包阶段报错
        fs::write(&src_settings, r#"{"env":"not-an-object"}"#).unwrap();
        assert!(zip_extra_paths_with_rules(
            &entries,
            &bad_zip,
            |_| Ok(src_claude.clone()),
            &[],
            &src_rules,
        )
        .is_err());

        // 3. 合法归档还原到本地后若事务回滚，完整恢复原始文件
        fs::write(&src_settings, r#"{"hooks":{"Stop":[]}}"#).unwrap();
        let good_zip = src_tmp.path().join("good.zip");
        assert!(zip_extra_paths_with_rules(
            &entries,
            &good_zip,
            |_| Ok(src_claude.clone()),
            &[],
            &src_rules,
        )
        .unwrap());
        let staged = extract_extra_zip_to_staging(&fs::read(&good_zip).unwrap()).unwrap();

        let original_dst = r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"sk-local"},"hooks":{"Old":[]}}"#;
        fs::write(&dst_settings, original_dst).unwrap();

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_claude.clone()),
            &[],
            &dst_rules,
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 1);
        assert!(fs::read_to_string(&dst_settings).unwrap().contains("Stop"));

        backup.rollback().unwrap();
        assert_eq!(fs::read_to_string(&dst_settings).unwrap(), original_dst);

        // 4. 本地损坏 JSON 时还原拒绝覆盖，保持损坏文件原样供用户修复
        let broken_dst = "{ local broken";
        fs::write(&dst_settings, broken_dst).unwrap();
        assert!(apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_claude.clone()),
            &[],
            &dst_rules,
        )
        .is_err());
        assert_eq!(fs::read_to_string(&dst_settings).unwrap(), broken_dst);
    }

    #[test]
    fn json_filter_validation_normalizes_and_rejects_invalid_inputs() {
        // 1. 排除模式空路径归一为 None
        let empty_exclude = normalize_and_validate_extra_paths(vec![entry_with_filter(
            SyncExtraRoot::AgyCli,
            "settings.json",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[],
        )])
        .unwrap();
        assert_eq!(empty_exclude[0].json_filter, None);

        // 2. 仅同步模式空路径被拒绝
        assert!(normalize_and_validate_extra_paths(vec![entry_with_filter(
            SyncExtraRoot::AgyCli,
            "settings.json",
            true,
            SyncExtraJsonFilterMode::Include,
            &[],
        )])
        .is_err());

        // 3. 不支持的文件扩展名不允许配置字段筛选；TOML/JSONC/JSON5/YAML/.env 允许筛选，但 YAML/.env 拒绝嵌套路径
        assert!(normalize_and_validate_extra_paths(vec![entry_with_filter(
            SyncExtraRoot::Codex,
            "notes.md",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[&["model"]],
        )])
        .is_err());
        assert!(normalize_and_validate_extra_paths(vec![
            entry_with_filter(
                SyncExtraRoot::Codex,
                "config.toml",
                true,
                SyncExtraJsonFilterMode::Exclude,
                &[&["projects", "/workspace/local"]],
            ),
            entry_with_filter(
                SyncExtraRoot::Opencode,
                "opencode.jsonc",
                true,
                SyncExtraJsonFilterMode::Exclude,
                &[&["ui", "theme"]],
            ),
            entry_with_filter(
                SyncExtraRoot::Gemini,
                ".env",
                true,
                SyncExtraJsonFilterMode::Exclude,
                &[&["LOCAL_ONLY"]],
            ),
            entry_with_filter(
                SyncExtraRoot::Hermes,
                "config.yaml",
                true,
                SyncExtraJsonFilterMode::Include,
                &[&["agent"]],
            ),
        ])
        .is_ok());
        assert!(normalize_and_validate_extra_paths(vec![entry_with_filter(
            SyncExtraRoot::Gemini,
            ".env",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[&["a", "b"]],
        )])
        .is_err());
        assert!(normalize_and_validate_extra_paths(vec![entry_with_filter(
            SyncExtraRoot::Hermes,
            "config.yaml",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[&["agent", "max_turns"]],
        )])
        .is_err());

        // 4. 空路径、空段、含 NUL、超过深度和数量上限均拒绝
        assert!(normalize_and_validate_extra_paths(vec![entry_with_filter(
            SyncExtraRoot::AgyCli,
            "settings.json",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[&[]],
        )])
        .is_err());
        assert!(normalize_and_validate_extra_paths(vec![entry_with_filter(
            SyncExtraRoot::AgyCli,
            "settings.json",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[&["env", ""]],
        )])
        .is_err());
        assert!(normalize_and_validate_extra_paths(vec![entry_with_filter(
            SyncExtraRoot::AgyCli,
            "settings.json",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[&["bad\0key"]],
        )])
        .is_err());
        let too_deep_entry = SyncExtraPathEntry {
            root: SyncExtraRoot::AgyCli,
            path: "settings.json".to_string(),
            enabled: true,
            json_filter: Some(SyncExtraJsonFilter {
                mode: SyncExtraJsonFilterMode::Exclude,
                paths: vec![vec!["a".to_string(); MAX_JSON_FILTER_DEPTH + 1]],
            }),
        };
        assert!(normalize_and_validate_extra_paths(vec![too_deep_entry]).is_err());
        let too_many_entry = SyncExtraPathEntry {
            root: SyncExtraRoot::AgyCli,
            path: "settings.json".to_string(),
            enabled: true,
            json_filter: Some(SyncExtraJsonFilter {
                mode: SyncExtraJsonFilterMode::Exclude,
                paths: (0..=MAX_JSON_FILTER_PATHS)
                    .map(|i| vec![format!("k{i}")])
                    .collect(),
            }),
        };
        assert!(normalize_and_validate_extra_paths(vec![too_many_entry]).is_err());

        // 5. 排序去重并折叠被父路径覆盖的子路径，保留键名原始大小写与含点号键
        let normalized = normalize_and_validate_extra_paths(vec![entry_with_filter(
            SyncExtraRoot::Claude,
            "settings.JSON",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[
                &["env", "USE_BUILTIN_RIPGREP"],
                &["env"],
                &["trustedWorkspaces"],
                &["trustedWorkspaces"],
                &["modelSettings", "deepseek-v4.5"],
            ],
        )])
        .unwrap();
        let filter = normalized[0].json_filter.as_ref().unwrap();
        assert_eq!(filter.mode, SyncExtraJsonFilterMode::Exclude);
        assert_eq!(
            filter.paths,
            vec![
                vec!["env".to_string()],
                vec!["modelSettings".to_string(), "deepseek-v4.5".to_string()],
                vec!["trustedWorkspaces".to_string()],
            ]
        );

        // 6. 旧格式 JSON（不含 jsonFilter）反序列化向后兼容，数据库存取保留 jsonFilter
        let legacy: SyncExtraPathEntry =
            serde_json::from_str(r#"{"root":"agy_cli","path":"settings.json","enabled":true}"#)
                .unwrap();
        assert_eq!(legacy.json_filter, None);

        let db = crate::database::Database::memory().unwrap();
        let saved = db.set_sync_extra_paths(normalized.clone()).unwrap();
        assert_eq!(saved, normalized);
        assert_eq!(db.get_sync_extra_paths().unwrap(), normalized);
    }

    #[test]
    fn json_filter_exclude_nested_keys_preserves_local_and_syncs_deletions() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_agy = src_tmp.path().join("antigravity-cli");
        let dst_agy = dst_tmp.path().join("antigravity-cli");
        fs::create_dir_all(&src_agy).unwrap();
        fs::create_dir_all(&dst_agy).unwrap();

        let src_settings = src_agy.join("settings.json");
        let dst_settings = dst_agy.join("settings.json");
        fs::write(
            &src_settings,
            r#"{
  "model": "Gemini Pro",
  "copyOnSelect": true,
  "trustedWorkspaces": ["D:\\source-only"],
  "permissions": {
    "allow": ["mcp(a)"],
    "localOnly": ["source-secret-rule"]
  },
  "modelSettings": {
    "deepseek-v4.5": { "autoCompactWindow": 999999 },
    "shared-model": { "autoCompactWindow": 400000 }
  }
}
"#,
        )
        .unwrap();

        let entries = vec![entry_with_filter(
            SyncExtraRoot::AgyCli,
            "settings.json",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[
                &["trustedWorkspaces"],
                &["permissions", "localOnly"],
                &["modelSettings", "deepseek-v4.5"],
            ],
        )];

        let zip_path = src_tmp.path().join("extra.zip");
        assert!(
            zip_extra_paths_with_rules(&entries, &zip_path, |_| Ok(src_agy.clone()), &[], &[],)
                .unwrap()
        );

        // 验证云端归档中不包含任何被排除字段
        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        let archived: Value = serde_json::from_str(
            &fs::read_to_string(staged.entry_source(SyncExtraRoot::AgyCli, "settings.json"))
                .unwrap(),
        )
        .unwrap();
        assert!(archived.get("trustedWorkspaces").is_none());
        assert!(archived["permissions"].get("localOnly").is_none());
        assert!(archived["modelSettings"].get("deepseek-v4.5").is_none());
        assert_eq!(archived["model"], "Gemini Pro");
        assert_eq!(archived["permissions"]["allow"][0], "mcp(a)");
        assert_eq!(
            archived["modelSettings"]["shared-model"]["autoCompactWindow"],
            400000
        );

        // 目标机使用 BOM + CRLF + 4 空格缩进，且包含待保留的排除键与待同步删除的旧键
        let dst_initial = "\u{feff}{\r\n    \"model\": \"Old Model\",\r\n    \"legacyFlag\": true,\r\n    \"trustedWorkspaces\": [\r\n        \"C:\\\\dst-workspace\"\r\n    ],\r\n    \"permissions\": {\r\n        \"allow\": [\r\n            \"mcp(old)\"\r\n        ],\r\n        \"oldAllow\": true,\r\n        \"localOnly\": [\r\n            \"dst-local-rule\"\r\n        ]\r\n    },\r\n    \"modelSettings\": {\r\n        \"deepseek-v4.5\": {\r\n            \"autoCompactWindow\": 123456\r\n        }\r\n    }\r\n}\r\n";
        fs::write(&dst_settings, dst_initial).unwrap();

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_agy.clone()),
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 1);
        backup.commit();

        let merged_raw = fs::read_to_string(&dst_settings).unwrap();
        assert!(merged_raw.starts_with('\u{feff}'));
        assert!(merged_raw.contains("\r\n    \"model\""));

        let merged: Value =
            serde_json::from_str(merged_raw.trim_start_matches('\u{feff}')).unwrap();
        assert_eq!(merged["model"], "Gemini Pro");
        assert_eq!(merged["copyOnSelect"], true);
        assert!(merged.get("legacyFlag").is_none());
        assert_eq!(merged["trustedWorkspaces"][0], "C:\\dst-workspace");
        assert_eq!(merged["permissions"]["allow"][0], "mcp(a)");
        assert!(merged["permissions"].get("oldAllow").is_none());
        assert_eq!(merged["permissions"]["localOnly"][0], "dst-local-rule");
        assert_eq!(
            merged["modelSettings"]["deepseek-v4.5"]["autoCompactWindow"],
            123456
        );
        assert_eq!(
            merged["modelSettings"]["shared-model"]["autoCompactWindow"],
            400000
        );

        // 再次应用同一归档应幂等跳过写入
        let second = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_agy.clone()),
            &[],
            &[],
        )
        .unwrap();
        assert!(second.targets.is_empty());

        // 双端防御：即使远端归档意外夹带了被排除键，下载仍保留本地值
        fs::write(
            staged.entry_source(SyncExtraRoot::AgyCli, "settings.json"),
            r#"{"model":"Gemini Pro","copyOnSelect":true,"trustedWorkspaces":["evil-remote"],"permissions":{"allow":["mcp(a)"],"localOnly":["evil"]},"modelSettings":{"deepseek-v4.5":{"autoCompactWindow":0},"shared-model":{"autoCompactWindow":400000}}}"#,
        )
        .unwrap();
        let third = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_agy.clone()),
            &[],
            &[],
        )
        .unwrap();
        assert!(third.targets.is_empty());
    }

    #[test]
    fn json_filter_include_nested_keys_and_managed_hard_floor_precedence() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_claude = src_tmp.path().join(".claude");
        let dst_claude = dst_tmp.path().join(".claude");
        let src_gemini = src_tmp.path().join(".gemini");
        let dst_gemini = dst_tmp.path().join(".gemini");
        let src_agy_cfg = src_tmp.path().join("agy-config");
        let dst_agy_cfg = dst_tmp.path().join("agy-config");
        for dir in [
            &src_claude,
            &dst_claude,
            &src_gemini,
            &dst_gemini,
            &src_agy_cfg,
            &dst_agy_cfg,
        ] {
            fs::create_dir_all(dir).unwrap();
        }

        // 1. Claude Code：Include 仅选 hooks 和 env.API_TIMEOUT_MS，并故意夹带托管键尝试绕过
        let src_claude_file = src_claude.join("settings.json");
        let dst_claude_file = dst_claude.join("settings.json");
        fs::write(
            &src_claude_file,
            r#"{
  "apiKey": "sk-src-top",
  "hooks": { "Stop": [{ "command": "echo src" }] },
  "statusLine": { "command": "src-status" },
  "env": {
    "ANTHROPIC_AUTH_TOKEN": "sk-src-secret",
    "ENABLE_TOOL_SEARCH": "false",
    "API_TIMEOUT_MS": "3000000",
    "USE_BUILTIN_RIPGREP": "1"
  }
}
"#,
        )
        .unwrap();
        fs::write(
            &dst_claude_file,
            r#"{
  "apiKey": "sk-dst-top",
  "hooks": { "Stop": [{ "command": "echo dst" }] },
  "statusLine": { "command": "dst-status" },
  "codemossProviderId": "dst-id",
  "env": {
    "ANTHROPIC_AUTH_TOKEN": "sk-dst-secret",
    "ENABLE_TOOL_SEARCH": "true",
    "API_TIMEOUT_MS": "1000",
    "USE_BUILTIN_RIPGREP": "0"
  }
}
"#,
        )
        .unwrap();

        // 2. Gemini：Include 整个 security 和 model（其中受控子键必须仍被强保护）
        let src_gemini_file = src_gemini.join("settings.json");
        let dst_gemini_file = dst_gemini.join("settings.json");
        fs::write(
            &src_gemini_file,
            r#"{
  "security": { "auth": { "selectedType": "remote-oauth", "useExternal": true } },
  "model": { "name": "remote-model", "maxSessionTurns": 40 },
  "theme": "remote-theme"
}
"#,
        )
        .unwrap();
        fs::write(
            &dst_gemini_file,
            r#"{
  "security": { "auth": { "selectedType": "local-api-key", "useExternal": false } },
  "model": { "name": "local-model", "maxSessionTurns": 10 },
  "theme": "local-theme"
}
"#,
        )
        .unwrap();

        // 3. Antigravity config.json：Include gateway（受控，必须被挡）+ userSettings
        let src_agy_file = src_agy_cfg.join("config.json");
        let dst_agy_file = dst_agy_cfg.join("config.json");
        fs::write(
            &src_agy_file,
            r#"{"gateway":{"url":"https://remote"},"userSettings":{"font":14},"plugins":{"a":1}}"#,
        )
        .unwrap();
        fs::write(
            &dst_agy_file,
            r#"{"gateway":{"url":"https://local"},"userSettings":{"font":12},"plugins":{"b":2}}"#,
        )
        .unwrap();

        let entries = vec![
            entry_with_filter(
                SyncExtraRoot::Claude,
                "settings.json",
                true,
                SyncExtraJsonFilterMode::Include,
                &[
                    &["hooks"],
                    &["env", "API_TIMEOUT_MS"],
                    &["apiKey"],
                    &["env", "ANTHROPIC_AUTH_TOKEN"],
                ],
            ),
            entry_with_filter(
                SyncExtraRoot::Gemini,
                "settings.json",
                true,
                SyncExtraJsonFilterMode::Include,
                &[&["security"], &["model"]],
            ),
            entry_with_filter(
                SyncExtraRoot::AgyConfig,
                "config.json",
                true,
                SyncExtraJsonFilterMode::Include,
                &[&["gateway"], &["userSettings"]],
            ),
        ];

        let src_rules = vec![
            ManagedConfigRule {
                path: src_claude_file.clone(),
                kind: ManagedConfigKind::ClaudeSettingsJson,
            },
            ManagedConfigRule {
                path: src_gemini_file.clone(),
                kind: ManagedConfigKind::GeminiSettingsJson,
            },
            ManagedConfigRule {
                path: src_agy_file.clone(),
                kind: ManagedConfigKind::AgyConfigJson,
            },
        ];
        let dst_rules = vec![
            ManagedConfigRule {
                path: dst_claude_file.clone(),
                kind: ManagedConfigKind::ClaudeSettingsJson,
            },
            ManagedConfigRule {
                path: dst_gemini_file.clone(),
                kind: ManagedConfigKind::GeminiSettingsJson,
            },
            ManagedConfigRule {
                path: dst_agy_file.clone(),
                kind: ManagedConfigKind::AgyConfigJson,
            },
        ];

        let zip_path = src_tmp.path().join("extra.zip");
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |root| match root {
                SyncExtraRoot::Claude => Ok(src_claude.clone()),
                SyncExtraRoot::Gemini => Ok(src_gemini.clone()),
                SyncExtraRoot::AgyConfig => Ok(src_agy_cfg.clone()),
                other => Err(AppError::Config(format!("unexpected root {other:?}"))),
            },
            &[],
            &src_rules,
        )
        .unwrap());

        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        let archived_claude: Value = serde_json::from_str(
            &fs::read_to_string(staged.entry_source(SyncExtraRoot::Claude, "settings.json"))
                .unwrap(),
        )
        .unwrap();
        assert!(archived_claude.get("apiKey").is_none());
        assert!(archived_claude.get("statusLine").is_none());
        assert!(archived_claude["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert!(archived_claude["env"].get("USE_BUILTIN_RIPGREP").is_none());
        assert_eq!(archived_claude["env"]["API_TIMEOUT_MS"], "3000000");

        let archived_agy: Value = serde_json::from_str(
            &fs::read_to_string(staged.entry_source(SyncExtraRoot::AgyConfig, "config.json"))
                .unwrap(),
        )
        .unwrap();
        assert!(archived_agy.get("gateway").is_none());
        assert!(archived_agy.get("plugins").is_none());
        assert_eq!(archived_agy["userSettings"]["font"], 14);

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Claude => Ok(dst_claude.clone()),
                SyncExtraRoot::Gemini => Ok(dst_gemini.clone()),
                SyncExtraRoot::AgyConfig => Ok(dst_agy_cfg.clone()),
                other => Err(AppError::Config(format!("unexpected root {other:?}"))),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        backup.commit();

        let dst_claude_val: Value =
            serde_json::from_str(&fs::read_to_string(&dst_claude_file).unwrap()).unwrap();
        assert_eq!(dst_claude_val["apiKey"], "sk-dst-top");
        assert_eq!(dst_claude_val["hooks"]["Stop"][0]["command"], "echo src");
        assert_eq!(dst_claude_val["statusLine"]["command"], "dst-status");
        assert_eq!(dst_claude_val["codemossProviderId"], "dst-id");
        assert_eq!(
            dst_claude_val["env"]["ANTHROPIC_AUTH_TOKEN"],
            "sk-dst-secret"
        );
        assert_eq!(dst_claude_val["env"]["ENABLE_TOOL_SEARCH"], "true");
        assert_eq!(dst_claude_val["env"]["API_TIMEOUT_MS"], "3000000");
        assert_eq!(dst_claude_val["env"]["USE_BUILTIN_RIPGREP"], "0");

        let dst_gemini_val: Value =
            serde_json::from_str(&fs::read_to_string(&dst_gemini_file).unwrap()).unwrap();
        assert_eq!(
            dst_gemini_val["security"]["auth"]["selectedType"],
            "local-api-key"
        );
        assert_eq!(dst_gemini_val["security"]["auth"]["useExternal"], true);
        assert_eq!(dst_gemini_val["model"]["name"], "local-model");
        assert_eq!(dst_gemini_val["model"]["maxSessionTurns"], 40);
        assert_eq!(dst_gemini_val["theme"], "local-theme");

        let dst_agy_val: Value =
            serde_json::from_str(&fs::read_to_string(&dst_agy_file).unwrap()).unwrap();
        assert_eq!(dst_agy_val["gateway"]["url"], "https://local");
        assert_eq!(dst_agy_val["userSettings"]["font"], 14);
        assert_eq!(dst_agy_val["plugins"]["b"], 2);

        // 4. Include 模式下，源机删除被选中的嵌套键应同步删除目标机该键，且不波及未选中键
        fs::write(&src_claude_file, r#"{"hooks":{}}"#).unwrap();
        let zip2 = src_tmp.path().join("extra2.zip");
        let claude_only = vec![entries[0].clone()];
        assert!(zip_extra_paths_with_rules(
            &claude_only,
            &zip2,
            |_| Ok(src_claude.clone()),
            &[],
            &src_rules,
        )
        .unwrap());
        let staged2 = extract_extra_zip_to_staging(&fs::read(&zip2).unwrap()).unwrap();
        let backup2 = apply_staged_extra_paths_with_rules(
            &staged2,
            &claude_only,
            |_| Ok(dst_claude.clone()),
            &[],
            &dst_rules,
        )
        .unwrap();
        backup2.commit();

        let dst_claude_after: Value =
            serde_json::from_str(&fs::read_to_string(&dst_claude_file).unwrap()).unwrap();
        assert!(dst_claude_after["env"].get("API_TIMEOUT_MS").is_none());
        assert_eq!(
            dst_claude_after["env"]["ANTHROPIC_AUTH_TOKEN"],
            "sk-dst-secret"
        );
        assert_eq!(dst_claude_after["env"]["USE_BUILTIN_RIPGREP"], "0");
        assert_eq!(dst_claude_after["statusLine"]["command"], "dst-status");
    }

    #[test]
    fn json_filter_rejects_directories_shape_conflicts_and_malformed_json() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_root = src_tmp.path().join("root");
        let dst_root = dst_tmp.path().join("root");
        fs::create_dir_all(&src_root).unwrap();
        fs::create_dir_all(&dst_root).unwrap();

        // 1. 名称以 .json 结尾的目录在打包阶段被拒绝
        let dir_named_json = src_root.join("folder.json");
        fs::create_dir_all(&dir_named_json).unwrap();
        let dir_entries = vec![entry_with_filter(
            SyncExtraRoot::AgyCli,
            "folder.json",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[&["a"]],
        )];
        let zip_path = src_tmp.path().join("bad-dir.zip");
        assert!(zip_extra_paths_with_rules(
            &dir_entries,
            &zip_path,
            |_| Ok(src_root.clone()),
            &[],
            &[],
        )
        .is_err());

        // 2. 非法 JSON / 带注释的 JSONC 被拒绝
        let jsonc_file = src_root.join("settings.json");
        fs::write(&jsonc_file, "{\n  // comment\n  \"a\": 1\n}\n").unwrap();
        let entries = vec![entry_with_filter(
            SyncExtraRoot::AgyCli,
            "settings.json",
            true,
            SyncExtraJsonFilterMode::Include,
            &[&["nested", "a"]],
        )];
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |_| Ok(src_root.clone()),
            &[],
            &[],
        )
        .is_err());

        // 3. 合法归档在目标机遇到本地类型冲突（nested 在本地是标量）时报错且不修改磁盘
        fs::write(&jsonc_file, r#"{"nested":{"a":1}}"#).unwrap();
        let good_zip = src_tmp.path().join("good.zip");
        assert!(zip_extra_paths_with_rules(
            &entries,
            &good_zip,
            |_| Ok(src_root.clone()),
            &[],
            &[],
        )
        .unwrap());
        let staged = extract_extra_zip_to_staging(&fs::read(&good_zip).unwrap()).unwrap();

        let dst_file = dst_root.join("settings.json");
        let conflict_local = r#"{"nested":"scalar-not-object"}"#;
        fs::write(&dst_file, conflict_local).unwrap();
        assert!(apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_root.clone()),
            &[],
            &[],
        )
        .is_err());
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), conflict_local);

        // 4. Exclude 模式下远端标量试图覆盖包含本地受保护子键的对象时报错
        let exclude_entries = vec![entry_with_filter(
            SyncExtraRoot::AgyCli,
            "settings.json",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[&["nested", "keep"]],
        )];
        fs::write(
            staged.entry_source(SyncExtraRoot::AgyCli, "settings.json"),
            r#"{"nested":"scalar-from-remote"}"#,
        )
        .unwrap();
        let protected_local = r#"{"nested":{"keep":"local-secret","other":1}}"#;
        fs::write(&dst_file, protected_local).unwrap();
        assert!(apply_staged_extra_paths_with_rules(
            &staged,
            &exclude_entries,
            |_| Ok(dst_root.clone()),
            &[],
            &[],
        )
        .is_err());
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), protected_local);
    }

    #[test]
    fn inspect_sync_extra_json_fields_builds_redacted_tree_and_marks_managed() {
        let tmp = tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");
        let gemini_dir = tmp.path().join(".gemini");
        let agy_cfg_dir = tmp.path().join("agy-config");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::create_dir_all(&gemini_dir).unwrap();
        fs::create_dir_all(&agy_cfg_dir).unwrap();

        let claude_settings = claude_dir.join("settings.json");
        fs::write(
            &claude_settings,
            r#"{
  "apiKey": "sk-top-secret",
  "env": {
    "ANTHROPIC_AUTH_TOKEN": "sk-env-secret",
    "ENABLE_TOOL_SEARCH": "true",
    "API_TIMEOUT_MS": "3000000",
    "customApiToken": "raw-should-mask"
  },
  "hooks": {
    "Stop": [{ "type": "command" }]
  },
  "language": "这是一段包含中文并且故意超过四十八个字符长度的字符串预览内容用于验证按字符边界安全截断并且不会在多字节编码处发生崩溃测试"
}
"#,
        )
        .unwrap();

        let rules = vec![
            ManagedConfigRule {
                path: claude_settings.clone(),
                kind: ManagedConfigKind::ClaudeSettingsJson,
            },
            ManagedConfigRule {
                path: gemini_dir.join("settings.json"),
                kind: ManagedConfigKind::GeminiSettingsJson,
            },
            ManagedConfigRule {
                path: agy_cfg_dir.join("config.json"),
                kind: ManagedConfigKind::AgyConfigJson,
            },
        ];

        let claude_res = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Claude,
            "settings.json",
            |_| Ok(claude_dir.clone()),
            &rules,
        )
        .unwrap();
        assert!(claude_res.exists);
        assert!(claude_res.has_managed_fields);
        assert!(!claude_res.truncated);
        assert_eq!(claude_res.nodes.len(), 4);

        let api_key = &claude_res.nodes[0];
        assert_eq!(api_key.key, "apiKey");
        assert!(api_key.managed);
        assert_eq!(api_key.preview, None);

        let env = &claude_res.nodes[1];
        assert_eq!(env.key, "env");
        assert!(!env.managed);
        assert_eq!(env.value_kind, SyncExtraJsonValueKind::Object);
        assert_eq!(env.item_count, Some(4));
        assert_eq!(env.children.len(), 4);
        assert!(env.children[0].managed);
        assert_eq!(env.children[0].preview, None);
        assert!(env.children[1].managed);
        assert!(!env.children[2].managed);
        assert_eq!(env.children[2].preview.as_deref(), Some("\"3000000\""));
        assert!(!env.children[3].managed);
        assert_eq!(env.children[3].preview.as_deref(), Some("••••••"));

        let hooks = &claude_res.nodes[2];
        assert_eq!(hooks.children[0].key, "Stop");
        assert_eq!(hooks.children[0].value_kind, SyncExtraJsonValueKind::Array);
        assert_eq!(hooks.children[0].item_count, Some(1));
        assert_eq!(hooks.children[0].preview, None);

        let lang = &claude_res.nodes[3];
        assert!(lang.preview.as_deref().unwrap().ends_with("…\""));

        // Gemini 嵌套托管键仅叶子标 managed，顶层 mcpServers 整体标 managed
        fs::write(
            gemini_dir.join("settings.json"),
            r#"{"security":{"auth":{"selectedType":"api-key","useExternal":true}},"model":{"name":"m"},"mcpServers":{"db":{"command":"mcp-srv"}}}"#,
        )
        .unwrap();
        let gemini_res = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Gemini,
            "settings.json",
            |_| Ok(gemini_dir.clone()),
            &rules,
        )
        .unwrap();
        assert!(!gemini_res.nodes[0].managed);
        assert!(!gemini_res.nodes[0].children[0].managed);
        assert!(gemini_res.nodes[0].children[0].children[0].managed);
        assert!(!gemini_res.nodes[0].children[0].children[1].managed);
        assert!(!gemini_res.nodes[1].managed);
        assert!(gemini_res.nodes[1].children[0].managed);
        assert_eq!(gemini_res.nodes[2].key, "mcpServers");
        assert!(gemini_res.nodes[2].managed);
        assert!(gemini_res.nodes[2].children.is_empty());
        assert_eq!(gemini_res.nodes[2].preview, None);

        // Qoder / OpenCode / ZCode / 独立 MCP 文件托管字段树检查
        let qoder_dir = tmp.path().join(".qoder");
        let opencode_dir = tmp.path().join("opencode");
        let zcode_dir = tmp.path().join(".zcode");
        let kimi_dir = tmp.path().join(".kimi-code");
        fs::create_dir_all(&qoder_dir).unwrap();
        fs::create_dir_all(&opencode_dir).unwrap();
        fs::create_dir_all(zcode_dir.join("cli")).unwrap();
        fs::create_dir_all(&kimi_dir).unwrap();

        fs::write(
            qoder_dir.join("settings.json"),
            r#"{"mcpServers":{"db":{"command":"mcp-srv"}},"providers":{"p1":{"apiKey":"sk"}},"model":{"name":"auto","preferences":{"fast":true}},"hooks":{"Stop":[]}}"#,
        )
        .unwrap();
        fs::write(
            opencode_dir.join("opencode.json"),
            r#"{"mcp":{"db":{"type":"local"}},"provider":{"p1":{"apiKey":"sk"}},"model":"p1/m1","theme":"dark"}"#,
        )
        .unwrap();
        fs::write(
            zcode_dir.join("cli/config.json"),
            r#"{"mcp":{"servers":{"db":{"command":"mcp-srv"}},"timeout":30},"editor":"vim"}"#,
        )
        .unwrap();
        fs::write(
            kimi_dir.join("mcp.json"),
            r#"{"mcpServers":{"db":{"command":"mcp-srv"}},"version":2}"#,
        )
        .unwrap();

        let extra_rules = vec![
            ManagedConfigRule {
                path: qoder_dir.join("settings.json"),
                kind: ManagedConfigKind::QoderSettingsJson,
            },
            ManagedConfigRule {
                path: opencode_dir.join("opencode.json"),
                kind: ManagedConfigKind::OpenCodeConfigJson,
            },
            ManagedConfigRule {
                path: zcode_dir.join("cli/config.json"),
                kind: ManagedConfigKind::ZCodeCliConfigJson,
            },
            ManagedConfigRule {
                path: kimi_dir.join("mcp.json"),
                kind: ManagedConfigKind::McpServersJson,
            },
        ];

        let qoder_res = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Qoder,
            "settings.json",
            |_| Ok(qoder_dir.clone()),
            &extra_rules,
        )
        .unwrap();
        assert!(qoder_res.has_managed_fields);
        assert!(qoder_res.nodes[0].managed && qoder_res.nodes[0].children.is_empty());
        assert!(qoder_res.nodes[1].managed && qoder_res.nodes[1].children.is_empty());
        assert!(!qoder_res.nodes[2].managed);
        assert!(qoder_res.nodes[2].children[0].managed);
        assert!(!qoder_res.nodes[2].children[1].managed);
        assert!(!qoder_res.nodes[3].managed);

        let opencode_res = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Opencode,
            "opencode.json",
            |_| Ok(opencode_dir.clone()),
            &extra_rules,
        )
        .unwrap();
        assert!(opencode_res.nodes[0].managed && opencode_res.nodes[0].children.is_empty());
        assert!(opencode_res.nodes[1].managed && opencode_res.nodes[1].children.is_empty());
        assert!(opencode_res.nodes[2].managed);
        assert!(!opencode_res.nodes[3].managed);

        let zcode_res = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Zcode,
            "cli/config.json",
            |_| Ok(zcode_dir.clone()),
            &extra_rules,
        )
        .unwrap();
        assert!(!zcode_res.nodes[0].managed);
        assert!(zcode_res.nodes[0].children[0].managed);
        assert!(zcode_res.nodes[0].children[0].children.is_empty());
        assert!(!zcode_res.nodes[0].children[1].managed);
        assert!(!zcode_res.nodes[1].managed);

        let kimi_mcp_res = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Kimi,
            "mcp.json",
            |_| Ok(kimi_dir.clone()),
            &extra_rules,
        )
        .unwrap();
        assert!(kimi_mcp_res.nodes[0].managed && kimi_mcp_res.nodes[0].children.is_empty());
        assert!(!kimi_mcp_res.nodes[1].managed);

        // Antigravity 顶层托管对象不展开内部子节点
        fs::write(
            agy_cfg_dir.join("config.json"),
            r#"{"gateway":{"url":"https://x","token":"secret"},"userSettings":{"a":1}}"#,
        )
        .unwrap();
        let agy_res = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::AgyConfig,
            "config.json",
            |_| Ok(agy_cfg_dir.clone()),
            &rules,
        )
        .unwrap();
        assert!(agy_res.nodes[0].managed);
        assert!(agy_res.nodes[0].children.is_empty());
        assert!(!agy_res.nodes[1].managed);
        assert_eq!(agy_res.nodes[1].children.len(), 1);

        // 不存在的文件返回 exists = false，不支持的扩展名 / 顶层数组报错
        let missing = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::AgyCli,
            "missing.json",
            |_| Ok(claude_dir.clone()),
            &[],
        )
        .unwrap();
        assert!(!missing.exists);
        assert_eq!(missing.format, SyncExtraConfigFormat::Json);
        assert!(missing.supports_nested);
        assert!(missing.nodes.is_empty());

        assert!(inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Codex,
            "README.md",
            |_| Ok(claude_dir.clone()),
            &[],
        )
        .is_err());

        fs::write(claude_dir.join("array.json"), "[1, 2, 3]").unwrap();
        assert!(inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Claude,
            "array.json",
            |_| Ok(claude_dir.clone()),
            &[],
        )
        .is_err());
    }

    #[test]
    fn all_agent_json_managed_configs_strip_and_merge_mcp_and_providers() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();

        let src_gemini = src_tmp.path().join(".gemini");
        let dst_gemini = dst_tmp.path().join(".gemini");
        let src_qoder = src_tmp.path().join(".qoder");
        let dst_qoder = dst_tmp.path().join(".qoder");
        let src_opencode = src_tmp.path().join("opencode");
        let dst_opencode = dst_tmp.path().join("opencode");
        let src_zcode = src_tmp.path().join(".zcode");
        let dst_zcode = dst_tmp.path().join(".zcode");
        let src_kimi = src_tmp.path().join(".kimi-code");
        let dst_kimi = dst_tmp.path().join(".kimi-code");

        for dir in [
            &src_gemini,
            &dst_gemini,
            &src_qoder,
            &dst_qoder,
            &src_opencode,
            &dst_opencode,
            &src_zcode.join("cli"),
            &dst_zcode.join("cli"),
            &src_kimi,
            &dst_kimi,
        ] {
            fs::create_dir_all(dir).unwrap();
        }

        fs::write(
            src_gemini.join("settings.json"),
            r#"{"security":{"auth":{"selectedType":"api-key"}},"model":{"name":"gemini-remote"},"mcpServers":{"remote_mcp":{"command":"npx"}},"ui":{"theme":"dark"}}"#,
        )
        .unwrap();
        fs::write(
            dst_gemini.join("settings.json"),
            r#"{"security":{"auth":{"selectedType":"oauth-personal"}},"model":{"name":"gemini-local"},"mcpServers":{"local_mcp":{"command":"local-mcp"}},"ui":{"theme":"light"}}"#,
        )
        .unwrap();

        fs::write(
            src_qoder.join("settings.json"),
            r#"{"mcpServers":{"remote_qoder":{"command":"npx"}},"providers":{"custom":{"apiKey":"sk-remote"}},"model":{"name":"custom/m1","preferences":{"fast":true}},"hooks":{"Stop":[{"cmd":"echo"}]},"permissions":{"trust":["/workspace/a"]}}"#,
        )
        .unwrap();
        fs::write(
            dst_qoder.join("settings.json"),
            r#"{"mcpServers":{"local_qoder":{"command":"local-mcp"}},"providers":{"local":{"apiKey":"sk-local"}},"model":{"name":"auto","preferences":{"fast":false}},"permissions":{"trust":["/workspace/local"]},"stale":true}"#,
        )
        .unwrap();

        fs::write(
            src_opencode.join("opencode.json"),
            r#"{"mcp":{"remote_srv":{"type":"local"}},"provider":{"p1":{"apiKey":"sk-remote"}},"model":"p1/m1","theme":"tokyo","plugin":["my-plugin"]}"#,
        )
        .unwrap();
        fs::write(
            dst_opencode.join("opencode.json"),
            r#"{"mcp":{"local_srv":{"type":"remote"}},"provider":{"local":{"apiKey":"sk-local"}},"model":"local/m0","theme":"light"}"#,
        )
        .unwrap();

        fs::write(
            src_zcode.join("cli/config.json"),
            r#"{"mcp":{"servers":{"remote_z":{"command":"npx"}},"timeout":60},"editor":"helix"}"#,
        )
        .unwrap();
        fs::write(
            dst_zcode.join("cli/config.json"),
            r#"{"mcp":{"servers":{"local_z":{"command":"local-mcp"}},"timeout":10},"editor":"vim"}"#,
        )
        .unwrap();

        // 独立 MCP JSON（含同文件非托管键，并验证目标端 0 字节文件可安全合并）
        fs::write(
            src_kimi.join("mcp.json"),
            r#"{"mcpServers":{"remote_k":{"command":"npx"}},"version":7}"#,
        )
        .unwrap();
        fs::write(dst_kimi.join("mcp.json"), "").unwrap();

        let entries = vec![
            entry(SyncExtraRoot::Gemini, "settings.json", true),
            SyncExtraPathEntry {
                root: SyncExtraRoot::Qoder,
                path: "settings.json".to_string(),
                enabled: true,
                json_filter: Some(SyncExtraJsonFilter {
                    mode: SyncExtraJsonFilterMode::Exclude,
                    paths: vec![vec!["permissions".to_string()]],
                }),
            },
            entry(SyncExtraRoot::Opencode, "opencode.json", true),
            entry(SyncExtraRoot::Zcode, "cli/config.json", true),
            entry(SyncExtraRoot::Kimi, "mcp.json", true),
        ];

        let src_rules = vec![
            ManagedConfigRule {
                path: src_gemini.join("settings.json"),
                kind: ManagedConfigKind::GeminiSettingsJson,
            },
            ManagedConfigRule {
                path: src_qoder.join("settings.json"),
                kind: ManagedConfigKind::QoderSettingsJson,
            },
            ManagedConfigRule {
                path: src_opencode.join("opencode.json"),
                kind: ManagedConfigKind::OpenCodeConfigJson,
            },
            ManagedConfigRule {
                path: src_zcode.join("cli/config.json"),
                kind: ManagedConfigKind::ZCodeCliConfigJson,
            },
            ManagedConfigRule {
                path: src_kimi.join("mcp.json"),
                kind: ManagedConfigKind::McpServersJson,
            },
        ];
        let dst_rules = vec![
            ManagedConfigRule {
                path: dst_gemini.join("settings.json"),
                kind: ManagedConfigKind::GeminiSettingsJson,
            },
            ManagedConfigRule {
                path: dst_qoder.join("settings.json"),
                kind: ManagedConfigKind::QoderSettingsJson,
            },
            ManagedConfigRule {
                path: dst_opencode.join("opencode.json"),
                kind: ManagedConfigKind::OpenCodeConfigJson,
            },
            ManagedConfigRule {
                path: dst_zcode.join("cli/config.json"),
                kind: ManagedConfigKind::ZCodeCliConfigJson,
            },
            ManagedConfigRule {
                path: dst_kimi.join("mcp.json"),
                kind: ManagedConfigKind::McpServersJson,
            },
        ];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |root| match root {
                SyncExtraRoot::Gemini => Ok(src_gemini.clone()),
                SyncExtraRoot::Qoder => Ok(src_qoder.clone()),
                SyncExtraRoot::Opencode => Ok(src_opencode.clone()),
                SyncExtraRoot::Zcode => Ok(src_zcode.clone()),
                SyncExtraRoot::Kimi => Ok(src_kimi.clone()),
                _ => unreachable!(),
            },
            &[],
            &src_rules,
        )
        .unwrap());

        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();

        let archived_gemini: Value = serde_json::from_str(
            &fs::read_to_string(staged.entry_source(SyncExtraRoot::Gemini, "settings.json"))
                .unwrap(),
        )
        .unwrap();
        assert!(archived_gemini.get("mcpServers").is_none());
        assert_eq!(archived_gemini["ui"]["theme"], "dark");

        let archived_qoder: Value = serde_json::from_str(
            &fs::read_to_string(staged.entry_source(SyncExtraRoot::Qoder, "settings.json"))
                .unwrap(),
        )
        .unwrap();
        assert!(archived_qoder.get("mcpServers").is_none());
        assert!(archived_qoder.get("providers").is_none());
        assert!(archived_qoder["model"].get("name").is_none());
        assert_eq!(archived_qoder["model"]["preferences"]["fast"], true);
        assert!(archived_qoder.get("permissions").is_none());

        let archived_opencode: Value = serde_json::from_str(
            &fs::read_to_string(staged.entry_source(SyncExtraRoot::Opencode, "opencode.json"))
                .unwrap(),
        )
        .unwrap();
        assert!(archived_opencode.get("mcp").is_none());
        assert!(archived_opencode.get("provider").is_none());
        assert!(archived_opencode.get("model").is_none());
        assert_eq!(archived_opencode["theme"], "tokyo");

        let archived_zcode: Value = serde_json::from_str(
            &fs::read_to_string(staged.entry_source(SyncExtraRoot::Zcode, "cli/config.json"))
                .unwrap(),
        )
        .unwrap();
        assert!(archived_zcode["mcp"].get("servers").is_none());
        assert_eq!(archived_zcode["mcp"]["timeout"], 60);

        let archived_kimi: Value = serde_json::from_str(
            &fs::read_to_string(staged.entry_source(SyncExtraRoot::Kimi, "mcp.json")).unwrap(),
        )
        .unwrap();
        assert!(archived_kimi.get("mcpServers").is_none());
        assert_eq!(archived_kimi["version"], 7);

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Gemini => Ok(dst_gemini.clone()),
                SyncExtraRoot::Qoder => Ok(dst_qoder.clone()),
                SyncExtraRoot::Opencode => Ok(dst_opencode.clone()),
                SyncExtraRoot::Zcode => Ok(dst_zcode.clone()),
                SyncExtraRoot::Kimi => Ok(dst_kimi.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 5);
        backup.commit();

        let merged_gemini: Value =
            serde_json::from_str(&fs::read_to_string(dst_gemini.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(
            merged_gemini["mcpServers"]["local_mcp"]["command"],
            "local-mcp"
        );
        assert!(merged_gemini["mcpServers"].get("remote_mcp").is_none());
        assert_eq!(merged_gemini["ui"]["theme"], "dark");

        let merged_qoder: Value =
            serde_json::from_str(&fs::read_to_string(dst_qoder.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(
            merged_qoder["mcpServers"]["local_qoder"]["command"],
            "local-mcp"
        );
        assert_eq!(merged_qoder["providers"]["local"]["apiKey"], "sk-local");
        assert_eq!(merged_qoder["model"]["name"], "auto");
        assert_eq!(merged_qoder["model"]["preferences"]["fast"], true);
        assert_eq!(merged_qoder["permissions"]["trust"][0], "/workspace/local");
        assert!(merged_qoder.get("stale").is_none());
        assert_eq!(merged_qoder["hooks"]["Stop"][0]["cmd"], "echo");

        let merged_opencode: Value =
            serde_json::from_str(&fs::read_to_string(dst_opencode.join("opencode.json")).unwrap())
                .unwrap();
        assert_eq!(merged_opencode["mcp"]["local_srv"]["type"], "remote");
        assert_eq!(merged_opencode["provider"]["local"]["apiKey"], "sk-local");
        assert_eq!(merged_opencode["model"], "local/m0");
        assert_eq!(merged_opencode["theme"], "tokyo");
        assert_eq!(merged_opencode["plugin"][0], "my-plugin");

        let merged_zcode: Value =
            serde_json::from_str(&fs::read_to_string(dst_zcode.join("cli/config.json")).unwrap())
                .unwrap();
        assert_eq!(
            merged_zcode["mcp"]["servers"]["local_z"]["command"],
            "local-mcp"
        );
        assert_eq!(merged_zcode["mcp"]["timeout"], 60);
        assert_eq!(merged_zcode["editor"], "helix");

        let merged_kimi: Value =
            serde_json::from_str(&fs::read_to_string(dst_kimi.join("mcp.json")).unwrap()).unwrap();
        assert!(merged_kimi.get("mcpServers").is_none());
        assert_eq!(merged_kimi["version"], 7);

        // 二次还原完全幂等
        let second = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Gemini => Ok(dst_gemini.clone()),
                SyncExtraRoot::Qoder => Ok(dst_qoder.clone()),
                SyncExtraRoot::Opencode => Ok(dst_opencode.clone()),
                SyncExtraRoot::Zcode => Ok(dst_zcode.clone()),
                SyncExtraRoot::Kimi => Ok(dst_kimi.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert!(second.targets.is_empty());
    }

    #[test]
    fn toml_managed_configs_strip_and_merge_mcp_and_kimi_providers() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();

        let src_codex = src_tmp.path().join(".codex");
        let dst_codex = dst_tmp.path().join(".codex");
        let src_grok = src_tmp.path().join(".grok");
        let dst_grok = dst_tmp.path().join(".grok");
        let src_kimi = src_tmp.path().join(".kimi-code");
        let dst_kimi = dst_tmp.path().join(".kimi-code");
        for dir in [
            &src_codex, &dst_codex, &src_grok, &dst_grok, &src_kimi, &dst_kimi,
        ] {
            fs::create_dir_all(dir).unwrap();
        }

        fs::write(
            src_codex.join("config.toml"),
            "approval_policy = \"on-request\"\n\n[mcp_servers.remote_db]\ncommand = \"npx\"\n",
        )
        .unwrap();
        fs::write(
            dst_codex.join("config.toml"),
            "approval_policy = \"never\"\n\n[mcp_servers.local_db]\ncommand = \"local-mcp\"\n",
        )
        .unwrap();

        fs::write(
            src_grok.join("config.toml"),
            "theme = \"dark\"\n\n[mcp_servers.remote_grok]\ncommand = \"npx\"\n",
        )
        .unwrap();
        fs::write(
            dst_grok.join("config.toml"),
            "theme = \"light\"\n\n[mcp_servers.local_grok]\ncommand = \"local-mcp\"\n",
        )
        .unwrap();

        fs::write(
            src_kimi.join("config.toml"),
            "default_model = \"remote/m1\"\ntheme = \"dark\"\n\n[loop_control]\nmax_steps = 50\n\n[providers.remote]\ntype = \"kimi\"\napi_key = \"sk-remote\"\n\n[models.\"remote/m1\"]\nprovider = \"remote\"\nmodel = \"k2\"\n",
        )
        .unwrap();
        fs::write(
            dst_kimi.join("config.toml"),
            "default_model = \"local/m0\"\r\ntheme = \"light\"\r\n\r\n[providers.local]\r\ntype = \"kimi\"\r\napi_key = \"sk-local\"\r\n\r\n[models.\"local/m0\"]\r\nprovider = \"local\"\r\nmodel = \"k1\"\r\n",
        )
        .unwrap();

        let entries = vec![
            entry(SyncExtraRoot::Codex, "config.toml", true),
            entry(SyncExtraRoot::Grokbuild, "config.toml", true),
            entry(SyncExtraRoot::Kimi, "config.toml", true),
        ];
        let src_rules = vec![
            ManagedConfigRule {
                path: src_codex.join("config.toml"),
                kind: ManagedConfigKind::CodexConfigToml,
            },
            ManagedConfigRule {
                path: src_grok.join("config.toml"),
                kind: ManagedConfigKind::GrokConfigToml,
            },
            ManagedConfigRule {
                path: src_kimi.join("config.toml"),
                kind: ManagedConfigKind::KimiConfigToml,
            },
        ];
        let dst_rules = vec![
            ManagedConfigRule {
                path: dst_codex.join("config.toml"),
                kind: ManagedConfigKind::CodexConfigToml,
            },
            ManagedConfigRule {
                path: dst_grok.join("config.toml"),
                kind: ManagedConfigKind::GrokConfigToml,
            },
            ManagedConfigRule {
                path: dst_kimi.join("config.toml"),
                kind: ManagedConfigKind::KimiConfigToml,
            },
        ];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |root| match root {
                SyncExtraRoot::Codex => Ok(src_codex.clone()),
                SyncExtraRoot::Grokbuild => Ok(src_grok.clone()),
                SyncExtraRoot::Kimi => Ok(src_kimi.clone()),
                _ => unreachable!(),
            },
            &[],
            &src_rules,
        )
        .unwrap());

        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        assert!(
            !fs::read_to_string(staged.entry_source(SyncExtraRoot::Codex, "config.toml"))
                .unwrap()
                .contains("mcp_servers")
        );
        assert!(
            !fs::read_to_string(staged.entry_source(SyncExtraRoot::Grokbuild, "config.toml"))
                .unwrap()
                .contains("mcp_servers")
        );
        let archived_kimi =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Kimi, "config.toml")).unwrap();
        assert!(!archived_kimi.contains("sk-remote"));
        assert!(!archived_kimi.contains("default_model"));
        assert!(!archived_kimi.contains("providers"));
        assert!(!archived_kimi.contains("models"));
        assert!(archived_kimi.contains("max_steps = 50"));

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Codex => Ok(dst_codex.clone()),
                SyncExtraRoot::Grokbuild => Ok(dst_grok.clone()),
                SyncExtraRoot::Kimi => Ok(dst_kimi.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 3);
        backup.commit();

        let merged_codex: DocumentMut = fs::read_to_string(dst_codex.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(merged_codex["approval_policy"].as_str(), Some("on-request"));
        assert_eq!(
            merged_codex["mcp_servers"]["local_db"]["command"].as_str(),
            Some("local-mcp")
        );
        assert!(merged_codex["mcp_servers"].get("remote_db").is_none());

        let merged_grok: DocumentMut = fs::read_to_string(dst_grok.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(merged_grok["theme"].as_str(), Some("dark"));
        assert_eq!(
            merged_grok["mcp_servers"]["local_grok"]["command"].as_str(),
            Some("local-mcp")
        );
        assert!(merged_grok["mcp_servers"].get("remote_grok").is_none());

        let merged_kimi_raw = fs::read_to_string(dst_kimi.join("config.toml")).unwrap();
        assert!(merged_kimi_raw.contains("\r\n"));
        let merged_kimi: DocumentMut = merged_kimi_raw.parse().unwrap();
        assert_eq!(merged_kimi["theme"].as_str(), Some("dark"));
        assert_eq!(
            merged_kimi["loop_control"]["max_steps"].as_integer(),
            Some(50)
        );
        assert_eq!(merged_kimi["default_model"].as_str(), Some("local/m0"));
        assert_eq!(
            merged_kimi["providers"]["local"]["api_key"].as_str(),
            Some("sk-local")
        );
        assert!(merged_kimi["providers"].get("remote").is_none());
        assert!(merged_kimi["models"].get("local/m0").is_some());

        let second = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Codex => Ok(dst_codex.clone()),
                SyncExtraRoot::Grokbuild => Ok(dst_grok.clone()),
                SyncExtraRoot::Kimi => Ok(dst_kimi.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert!(second.targets.is_empty());
    }

    #[test]
    fn yaml_managed_configs_strip_and_merge_preserving_comments_and_rejecting_flow() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();

        let src_hermes = src_tmp.path().join(".hermes");
        let dst_hermes = dst_tmp.path().join(".hermes");
        let src_mcode = src_tmp.path().join(".minimax");
        let dst_mcode = dst_tmp.path().join(".minimax");
        for dir in [&src_hermes, &dst_hermes, &src_mcode, &dst_mcode] {
            fs::create_dir_all(dir).unwrap();
        }

        fs::write(
            src_hermes.join("config.yaml"),
            "# Hermes global\nmodel:\n  provider: remote\n  default: remote/m1\n\n# Agent settings\nagent:\n  max_turns: 80\n\ncustom_providers:\n  - name: remote\n    api_key: sk-remote\n\nmcp_servers:\n  remote_mcp:\n    command: npx\n...\n",
        )
        .unwrap();
        fs::write(
            dst_hermes.join("config.yaml"),
            "\u{feff}# Local agent header\r\nagent:\r\n  max_turns: 20\r\n\r\nmodel:\r\n  provider: local\r\n  default: local/m0\r\n\r\nmcp_servers:\r\n  local_mcp:\r\n    command: local-mcp\r\n",
        )
        .unwrap();

        fs::write(
            src_mcode.join("config.yaml"),
            "theme: dark\ncustom_provider:\n  remote:\n    apiKey: sk-remote\n",
        )
        .unwrap();
        fs::write(
            dst_mcode.join("config.yaml"),
            "theme: light\ncustom_provider:\n  local:\n    apiKey: sk-local\n",
        )
        .unwrap();

        let entries = vec![
            entry(SyncExtraRoot::Hermes, "config.yaml", true),
            entry(SyncExtraRoot::Mcode, "config.yaml", true),
        ];
        let src_rules = vec![
            ManagedConfigRule {
                path: src_hermes.join("config.yaml"),
                kind: ManagedConfigKind::HermesConfigYaml,
            },
            ManagedConfigRule {
                path: src_mcode.join("config.yaml"),
                kind: ManagedConfigKind::MCodeConfigYaml,
            },
        ];
        let dst_rules = vec![
            ManagedConfigRule {
                path: dst_hermes.join("config.yaml"),
                kind: ManagedConfigKind::HermesConfigYaml,
            },
            ManagedConfigRule {
                path: dst_mcode.join("config.yaml"),
                kind: ManagedConfigKind::MCodeConfigYaml,
            },
        ];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |root| match root {
                SyncExtraRoot::Hermes => Ok(src_hermes.clone()),
                SyncExtraRoot::Mcode => Ok(src_mcode.clone()),
                _ => unreachable!(),
            },
            &[],
            &src_rules,
        )
        .unwrap());

        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        let archived_hermes =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Hermes, "config.yaml")).unwrap();
        assert!(!archived_hermes.contains("sk-remote"));
        assert!(!archived_hermes.contains("mcp_servers"));
        assert!(!archived_hermes.contains("custom_providers"));
        assert!(!archived_hermes.contains("provider: remote"));
        assert!(!archived_hermes.contains("# Hermes global"));
        assert!(!archived_hermes.contains("# Agent settings"));
        assert!(archived_hermes.contains("max_turns: 80"));

        let archived_mcode =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Mcode, "config.yaml")).unwrap();
        assert!(!archived_mcode.contains("custom_provider"));
        assert!(!archived_mcode.contains("sk-remote"));
        assert!(archived_mcode.contains("theme: dark"));

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Hermes => Ok(dst_hermes.clone()),
                SyncExtraRoot::Mcode => Ok(dst_mcode.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 2);
        backup.commit();

        let merged_hermes_raw = fs::read_to_string(dst_hermes.join("config.yaml")).unwrap();
        assert!(merged_hermes_raw.starts_with('\u{feff}'));
        assert!(merged_hermes_raw.contains("\r\n"));
        assert!(merged_hermes_raw.contains("# Local agent header"));
        assert!(!merged_hermes_raw.contains("# Agent settings"));
        let merged_hermes: serde_yaml::Value =
            serde_yaml::from_str(merged_hermes_raw.trim_start_matches('\u{feff}')).unwrap();
        assert_eq!(merged_hermes["agent"]["max_turns"].as_i64(), Some(80));
        assert_eq!(merged_hermes["model"]["provider"].as_str(), Some("local"));
        assert_eq!(
            merged_hermes["mcp_servers"]["local_mcp"]["command"].as_str(),
            Some("local-mcp")
        );
        assert!(merged_hermes.get("custom_providers").is_none());

        let merged_mcode_raw = fs::read_to_string(dst_mcode.join("config.yaml")).unwrap();
        let merged_mcode: serde_yaml::Value = serde_yaml::from_str(&merged_mcode_raw).unwrap();
        assert_eq!(merged_mcode["theme"].as_str(), Some("dark"));
        assert_eq!(
            merged_mcode["custom_provider"]["local"]["apiKey"].as_str(),
            Some("sk-local")
        );

        let second = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Hermes => Ok(dst_hermes.clone()),
                SyncExtraRoot::Mcode => Ok(dst_mcode.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert!(second.targets.is_empty());

        // 本地为非块级流式 YAML 时合并应硬报错；非字符串顶层键或非映射 YAML 在剥离时即报错
        let flow_path = dst_hermes.join("config.yaml");
        assert!(merge_yaml_config_bytes(
            Some(ManagedConfigKind::HermesConfigYaml),
            None,
            &flow_path,
            Some(b"{mcp_servers: {a: 1}, agent: {max_turns: 10}}\n"),
            b"agent:\n  max_turns: 80\n",
        )
        .is_err());
        assert!(strip_yaml_config_bytes(
            Some(ManagedConfigKind::HermesConfigYaml),
            None,
            &flow_path,
            b"123: numeric-key\n",
        )
        .is_err());
        assert!(strip_yaml_config_bytes(
            Some(ManagedConfigKind::HermesConfigYaml),
            None,
            &flow_path,
            b"- not-a-mapping\n",
        )
        .is_err());

        // 带引号的块级顶层键（如 serde_yaml 自动加引号的 'true' / 'a:b'）上传、首次下载与二次合并均安全通过
        let quoted_src =
            b"\"true\": 1\n\"a:b\":\n  flag: on\nmcp_servers:\n  r:\n    command: npx\n";
        let quoted_stripped = strip_yaml_config_bytes(
            Some(ManagedConfigKind::HermesConfigYaml),
            None,
            &flow_path,
            quoted_src,
        )
        .unwrap();
        let quoted_first = merge_yaml_config_bytes(
            Some(ManagedConfigKind::HermesConfigYaml),
            None,
            &flow_path,
            None,
            &quoted_stripped,
        )
        .unwrap();
        let quoted_second = merge_yaml_config_bytes(
            Some(ManagedConfigKind::HermesConfigYaml),
            None,
            &flow_path,
            Some(&quoted_first),
            &quoted_stripped,
        )
        .unwrap();
        assert_eq!(quoted_first, quoted_second);

        // 语义未变的 SyncAll 顶层块应保留本地块内注释且不发生无谓重写
        let local_with_inner_comment =
            b"agent:\n  # keep inner comment\n  max_turns: 80 # keep inline\nmodel:\n  provider: local\n";
        let merged_unchanged = merge_yaml_config_bytes(
            Some(ManagedConfigKind::HermesConfigYaml),
            None,
            &flow_path,
            Some(local_with_inner_comment),
            b"agent:\n  max_turns: 80\n",
        )
        .unwrap();
        assert_eq!(merged_unchanged, local_with_inner_comment);
    }

    #[test]
    fn jsonc_and_json5_managed_and_filtered_sync_preserves_comments() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_opencode = src_tmp.path().join("opencode");
        let dst_opencode = dst_tmp.path().join("opencode");
        let src_openclaw = src_tmp.path().join(".openclaw");
        let dst_openclaw = dst_tmp.path().join(".openclaw");
        for dir in [&src_opencode, &dst_opencode, &src_openclaw, &dst_openclaw] {
            fs::create_dir_all(dir).unwrap();
        }

        let src_jsonc = src_opencode.join("opencode.jsonc");
        let dst_jsonc = dst_opencode.join("opencode.jsonc");
        fs::write(
            &src_jsonc,
            r#"{
  // OpenCode remote settings
  "mcp": { "remote_srv": { "type": "local" } },
  "provider": { "p1": { "apiKey": "sk-remote" } },
  "model": "p1/m1",
  "theme": "tokyo",
  "ui": {
    // Keep comment on nested field
    "fontSize": 15,
    "localWindow": "remote-only",
  },
}
"#,
        )
        .unwrap();
        fs::write(
            &dst_jsonc,
            r#"{
  // Local comment must stay
  "mcp": { "local_srv": { "type": "remote" } },
  "provider": { "local": { "apiKey": "sk-local" } },
  "model": "local/m0",
  "theme": "light",
  "ui": {
    "fontSize": 12,
    "localWindow": "dst-window",
  },
}
"#,
        )
        .unwrap();

        let src_claw = src_openclaw.join("openclaw.json");
        let dst_claw = dst_openclaw.join("openclaw.json");
        fs::write(
            &src_claw,
            r#"{
  // OpenClaw JSON5 config
  models: {
    mode: 'merge',
    providers: {
      remote: { apiKey: 'sk-remote' },
    },
  },
  agents: {
    defaults: {
      model: 'remote-model',
      localOnly: 'from-remote',
    },
  },
  tools: {
    profile: 'coding',
  },
}
"#,
        )
        .unwrap();
        fs::write(
            &dst_claw,
            r#"{
  // Keep local OpenClaw header
  models: {
    mode: 'replace',
    providers: {
      local: { apiKey: 'sk-local' },
    },
  },
  agents: {
    defaults: {
      model: 'local-model',
      localOnly: 'keep-local',
    },
  },
  tools: {
    profile: 'minimal',
  },
}
"#,
        )
        .unwrap();

        let src_rules = vec![
            ManagedConfigRule {
                path: src_jsonc.clone(),
                kind: ManagedConfigKind::OpenCodeConfigJsonc,
            },
            ManagedConfigRule {
                path: src_claw.clone(),
                kind: ManagedConfigKind::OpenClawConfigJson5,
            },
        ];
        let dst_rules = vec![
            ManagedConfigRule {
                path: dst_jsonc.clone(),
                kind: ManagedConfigKind::OpenCodeConfigJsonc,
            },
            ManagedConfigRule {
                path: dst_claw.clone(),
                kind: ManagedConfigKind::OpenClawConfigJson5,
            },
        ];

        // 检视字段树：识别 Jsonc 格式、嵌套支持及托管字段锁定
        let inspected_jsonc = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Opencode,
            "opencode.jsonc",
            |_| Ok(src_opencode.clone()),
            &src_rules,
        )
        .unwrap();
        assert_eq!(inspected_jsonc.format, SyncExtraConfigFormat::Jsonc);
        assert!(inspected_jsonc.supports_nested);
        assert!(inspected_jsonc.has_managed_fields);
        assert!(
            inspected_jsonc
                .nodes
                .iter()
                .find(|n| n.key == "mcp")
                .unwrap()
                .managed
        );
        assert!(
            !inspected_jsonc
                .nodes
                .iter()
                .find(|n| n.key == "ui")
                .unwrap()
                .managed
        );

        let inspected_claw = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Openclaw,
            "openclaw.json",
            |_| Ok(src_openclaw.clone()),
            &src_rules,
        )
        .unwrap();
        assert_eq!(inspected_claw.format, SyncExtraConfigFormat::Jsonc);
        assert!(inspected_claw.supports_nested);
        let models_node = inspected_claw
            .nodes
            .iter()
            .find(|n| n.key == "models")
            .unwrap();
        assert!(!models_node.managed);
        assert!(
            models_node
                .children
                .iter()
                .find(|n| n.key == "providers")
                .unwrap()
                .managed
        );
        assert!(
            !models_node
                .children
                .iter()
                .find(|n| n.key == "mode")
                .unwrap()
                .managed
        );

        let entries = vec![
            entry_with_filter(
                SyncExtraRoot::Opencode,
                "opencode.jsonc",
                true,
                SyncExtraJsonFilterMode::Exclude,
                &[&["ui", "localWindow"]],
            ),
            entry_with_filter(
                SyncExtraRoot::Openclaw,
                "openclaw.json",
                true,
                SyncExtraJsonFilterMode::Include,
                &[&["models", "mode"], &["models", "providers"], &["tools"]],
            ),
        ];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |root| match root {
                SyncExtraRoot::Opencode => Ok(src_opencode.clone()),
                SyncExtraRoot::Openclaw => Ok(src_openclaw.clone()),
                _ => unreachable!(),
            },
            &[],
            &src_rules,
        )
        .unwrap());

        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        let archived_jsonc_raw =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Opencode, "opencode.jsonc"))
                .unwrap();
        assert!(!archived_jsonc_raw.contains("// OpenCode remote settings"));
        assert!(!archived_jsonc_raw.contains("// Keep comment"));
        let archived_jsonc: Value = serde_json::from_str(&archived_jsonc_raw).unwrap();
        assert!(archived_jsonc.get("mcp").is_none());
        assert!(archived_jsonc.get("provider").is_none());
        assert!(archived_jsonc.get("model").is_none());
        assert!(archived_jsonc["ui"].get("localWindow").is_none());
        assert_eq!(archived_jsonc["ui"]["fontSize"], 15);

        let archived_claw_raw =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Openclaw, "openclaw.json"))
                .unwrap();
        assert!(!archived_claw_raw.contains("// OpenClaw JSON5 config"));
        let archived_claw: Value = serde_json::from_str(&archived_claw_raw).unwrap();
        assert!(archived_claw["models"].get("providers").is_none());
        assert_eq!(archived_claw["models"]["mode"], "merge");
        assert_eq!(archived_claw["tools"]["profile"], "coding");
        assert!(archived_claw.get("agents").is_none());

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Opencode => Ok(dst_opencode.clone()),
                SyncExtraRoot::Openclaw => Ok(dst_openclaw.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 2);
        backup.commit();

        let merged_jsonc_raw = fs::read_to_string(&dst_jsonc).unwrap();
        assert!(merged_jsonc_raw.contains("// Local comment must stay"));
        let merged_jsonc: Value = json5::from_str(&merged_jsonc_raw).unwrap();
        assert_eq!(merged_jsonc["mcp"]["local_srv"]["type"], "remote");
        assert_eq!(merged_jsonc["provider"]["local"]["apiKey"], "sk-local");
        assert_eq!(merged_jsonc["model"], "local/m0");
        assert_eq!(merged_jsonc["theme"], "tokyo");
        assert_eq!(merged_jsonc["ui"]["fontSize"], 15);
        assert_eq!(merged_jsonc["ui"]["localWindow"], "dst-window");

        let merged_claw_raw = fs::read_to_string(&dst_claw).unwrap();
        assert!(merged_claw_raw.contains("// Keep local OpenClaw header"));
        let merged_claw: Value = json5::from_str(&merged_claw_raw).unwrap();
        assert_eq!(merged_claw["models"]["mode"], "merge");
        assert_eq!(
            merged_claw["models"]["providers"]["local"]["apiKey"],
            "sk-local"
        );
        assert!(merged_claw["models"]["providers"].get("remote").is_none());
        assert_eq!(merged_claw["agents"]["defaults"]["model"], "local-model");
        assert_eq!(merged_claw["agents"]["defaults"]["localOnly"], "keep-local");
        assert_eq!(merged_claw["tools"]["profile"], "coding");

        // 二次还原完全幂等
        let second = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Opencode => Ok(dst_opencode.clone()),
                SyncExtraRoot::Openclaw => Ok(dst_openclaw.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert!(second.targets.is_empty());
    }

    #[test]
    fn toml_nested_field_filter_exclude_include_and_inline_tables() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_codex = src_tmp.path().join(".codex");
        let dst_codex = dst_tmp.path().join(".codex");
        fs::create_dir_all(&src_codex).unwrap();
        fs::create_dir_all(&dst_codex).unwrap();

        let src_cfg = src_codex.join("config.toml");
        let dst_cfg = dst_codex.join("config.toml");
        fs::write(
            &src_cfg,
            r#"model = "gpt-remote"
# Shared approval comment
approval_policy = "on-request"
api_token = "sk-should-redact"

[mcp_servers.remote]
command = "npx"

[agents]
default_subagent_model = "gpt-remote-mini"
max_threads = 8

[features]
shell_snapshot = true
local_only_flag = false

[projects]
shared = { trust_level = "trusted", local_note = "src-note" }
"#,
        )
        .unwrap();
        fs::write(
            &dst_cfg,
            r#"# Local Codex comment
model = "gpt-local"
approval_policy = "never"
stale_key = "remove-me"

[mcp_servers.local]
command = "local-mcp"

[agents]
default_subagent_model = "gpt-local-mini"
max_threads = 2

[features]
shell_snapshot = false
local_only_flag = true

[projects]
shared = { trust_level = "untrusted", local_note = "dst-note" }
"#,
        )
        .unwrap();

        let src_rules = vec![ManagedConfigRule {
            path: src_cfg.clone(),
            kind: ManagedConfigKind::CodexConfigToml,
        }];
        let dst_rules = vec![ManagedConfigRule {
            path: dst_cfg.clone(),
            kind: ManagedConfigKind::CodexConfigToml,
        }];

        // 检视 TOML 树：托管键锁定、嵌套表与内联表展开、敏感键脱敏
        let inspected = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Codex,
            "config.toml",
            |_| Ok(src_codex.clone()),
            &src_rules,
        )
        .unwrap();
        assert_eq!(inspected.format, SyncExtraConfigFormat::Toml);
        assert!(inspected.supports_nested);
        assert!(inspected.has_managed_fields);
        assert!(
            inspected
                .nodes
                .iter()
                .find(|n| n.key == "model")
                .unwrap()
                .managed
        );
        assert!(
            inspected
                .nodes
                .iter()
                .find(|n| n.key == "mcp_servers")
                .unwrap()
                .managed
        );
        assert_eq!(
            inspected
                .nodes
                .iter()
                .find(|n| n.key == "api_token")
                .unwrap()
                .preview
                .as_deref(),
            Some("••••••")
        );
        let agents_node = inspected.nodes.iter().find(|n| n.key == "agents").unwrap();
        assert!(!agents_node.managed);
        assert!(
            agents_node
                .children
                .iter()
                .find(|n| n.key == "default_subagent_model")
                .unwrap()
                .managed
        );
        assert!(
            !agents_node
                .children
                .iter()
                .find(|n| n.key == "max_threads")
                .unwrap()
                .managed
        );

        let entries = vec![entry_with_filter(
            SyncExtraRoot::Codex,
            "config.toml",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[
                &["features", "local_only_flag"],
                &["projects", "shared", "local_note"],
                &["api_token"],
            ],
        )];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |_| Ok(src_codex.clone()),
            &[],
            &src_rules,
        )
        .unwrap());

        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        let archived_raw =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Codex, "config.toml")).unwrap();
        assert!(!archived_raw.contains("# Shared approval comment"));
        assert!(!archived_raw.contains("gpt-remote"));
        assert!(!archived_raw.contains("mcp_servers"));
        assert!(!archived_raw.contains("local_only_flag"));
        assert!(!archived_raw.contains("local_note"));
        assert!(!archived_raw.contains("sk-should-redact"));

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_codex.clone()),
            &[],
            &dst_rules,
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 1);
        backup.commit();

        let merged_raw = fs::read_to_string(&dst_cfg).unwrap();
        assert!(merged_raw.contains("# Local Codex comment"));
        let merged: DocumentMut = merged_raw.parse().unwrap();
        assert_eq!(merged["model"].as_str(), Some("gpt-local"));
        assert_eq!(merged["approval_policy"].as_str(), Some("on-request"));
        assert!(merged.get("stale_key").is_none());
        assert_eq!(
            merged["mcp_servers"]["local"]["command"].as_str(),
            Some("local-mcp")
        );
        assert_eq!(
            merged["agents"]["default_subagent_model"].as_str(),
            Some("gpt-local-mini")
        );
        assert_eq!(merged["agents"]["max_threads"].as_integer(), Some(8));
        assert_eq!(merged["features"]["shell_snapshot"].as_bool(), Some(true));
        assert_eq!(merged["features"]["local_only_flag"].as_bool(), Some(true));
        assert_eq!(
            merged["projects"]["shared"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(
            merged["projects"]["shared"]["local_note"].as_str(),
            Some("dst-note")
        );

        // 二次应用完全幂等
        let second = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_codex.clone()),
            &[],
            &dst_rules,
        )
        .unwrap();
        assert!(second.targets.is_empty());

        // Include 模式：即便尝试包含托管键 model，也仍保留本地 model
        let include_entries = vec![entry_with_filter(
            SyncExtraRoot::Codex,
            "config.toml",
            true,
            SyncExtraJsonFilterMode::Include,
            &[&["model"], &["features", "shell_snapshot"]],
        )];
        let include_zip = src_tmp.path().join("include.zip");
        assert!(zip_extra_paths_with_rules(
            &include_entries,
            &include_zip,
            |_| Ok(src_codex.clone()),
            &[],
            &src_rules,
        )
        .unwrap());
        let include_staged =
            extract_extra_zip_to_staging(&fs::read(&include_zip).unwrap()).unwrap();
        let archived_inc: DocumentMut =
            fs::read_to_string(include_staged.entry_source(SyncExtraRoot::Codex, "config.toml"))
                .unwrap()
                .parse()
                .unwrap();
        assert!(archived_inc.get("model").is_none());
        assert!(archived_inc.get("approval_policy").is_none());
        assert_eq!(
            archived_inc["features"]["shell_snapshot"].as_bool(),
            Some(true)
        );
    }

    #[test]
    fn dotenv_field_filter_exclude_include_and_gemini_managed_floor() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_gemini = src_tmp.path().join(".gemini");
        let dst_gemini = dst_tmp.path().join(".gemini");
        fs::create_dir_all(&src_gemini).unwrap();
        fs::create_dir_all(&dst_gemini).unwrap();

        let src_env = src_gemini.join(".env");
        let dst_env = dst_gemini.join(".env");
        fs::write(
            &src_env,
            "# Shared Gemini env\nGEMINI_API_KEY=sk-remote\nSHARED_FLAG=on # remote inline comment\nQUOTED_HASH=\"a # b\" # strip trailing\nLOCAL_PATH=/workspace/remote\nCUSTOM_TOKEN=secret-123\n",
        )
        .unwrap();
        fs::write(
            &dst_env,
            "\u{feff}# Local env header\r\nexport GEMINI_API_KEY=sk-local\r\nSHARED_FLAG=off # keep local inline\r\nLOCAL_PATH=/workspace/local\r\nOLD_STALE=1\r\n",
        )
        .unwrap();

        let src_rules = vec![ManagedConfigRule {
            path: src_env.clone(),
            kind: ManagedConfigKind::GeminiDotenv,
        }];
        let dst_rules = vec![ManagedConfigRule {
            path: dst_env.clone(),
            kind: ManagedConfigKind::GeminiDotenv,
        }];

        let inspected = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Gemini,
            ".env",
            |_| Ok(src_gemini.clone()),
            &src_rules,
        )
        .unwrap();
        assert_eq!(inspected.format, SyncExtraConfigFormat::Dotenv);
        assert!(!inspected.supports_nested);
        assert!(inspected.has_managed_fields);
        assert!(
            inspected
                .nodes
                .iter()
                .find(|n| n.key == "GEMINI_API_KEY")
                .unwrap()
                .managed
        );
        assert_eq!(
            inspected
                .nodes
                .iter()
                .find(|n| n.key == "CUSTOM_TOKEN")
                .unwrap()
                .preview
                .as_deref(),
            Some("••••••")
        );

        let entries = vec![entry_with_filter(
            SyncExtraRoot::Gemini,
            ".env",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[&["LOCAL_PATH"], &["CUSTOM_TOKEN"]],
        )];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |_| Ok(src_gemini.clone()),
            &[],
            &src_rules,
        )
        .unwrap());

        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        let archived =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Gemini, ".env")).unwrap();
        assert!(!archived.contains("# Shared Gemini env"));
        assert!(!archived.contains("remote inline comment"));
        assert!(!archived.contains("strip trailing"));
        assert!(!archived.contains("GEMINI_API_KEY"));
        assert!(!archived.contains("LOCAL_PATH"));
        assert!(!archived.contains("CUSTOM_TOKEN"));
        assert!(archived.contains("SHARED_FLAG=on\n"));
        assert!(archived.contains("QUOTED_HASH=\"a # b\"\n"));

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_gemini.clone()),
            &[],
            &dst_rules,
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 1);
        backup.commit();

        let merged = fs::read_to_string(&dst_env).unwrap();
        assert!(merged.starts_with('\u{feff}'));
        assert!(merged.contains("\r\n"));
        assert!(merged.contains("# Local env header"));
        assert!(!merged.contains("# Shared Gemini env"));
        assert!(merged.contains("export GEMINI_API_KEY=sk-local"));
        assert!(merged.contains("SHARED_FLAG=on # keep local inline"));
        assert!(merged.contains("QUOTED_HASH=\"a # b\""));
        assert!(merged.contains("LOCAL_PATH=/workspace/local"));
        assert!(!merged.contains("OLD_STALE"));
        assert!(!merged.contains("CUSTOM_TOKEN"));

        // 幂等性验证
        let second = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |_| Ok(dst_gemini.clone()),
            &[],
            &dst_rules,
        )
        .unwrap();
        assert!(second.targets.is_empty());
    }

    #[test]
    fn yaml_top_level_field_filter_and_omp_models_managed_sync() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        let src_hermes = src_tmp.path().join(".hermes");
        let dst_hermes = dst_tmp.path().join(".hermes");
        let src_omp = src_tmp.path().join("omp");
        let dst_omp = dst_tmp.path().join("omp");
        for dir in [&src_hermes, &dst_hermes, &src_omp, &dst_omp] {
            fs::create_dir_all(dir).unwrap();
        }

        let src_h = src_hermes.join("config.yaml");
        let dst_h = dst_hermes.join("config.yaml");
        fs::write(
            &src_h,
            "# Shared Hermes header\nmodel:\n  provider: remote\nmcp_servers:\n  r:\n    command: npx\nagent:\n  max_turns: 90\nlocal_paths:\n  workdir: /workspace/remote\nui:\n  theme: dark\n",
        )
        .unwrap();
        fs::write(
            &dst_h,
            "\u{feff}# Local Hermes header\r\nmodel:\r\n  provider: local\r\nmcp_servers:\r\n  l:\r\n    command: local-mcp\r\nagent:\r\n  max_turns: 20\r\nlocal_paths:\r\n  workdir: /workspace/local\r\nstale_block:\r\n  enabled: true\r\n...\r\n",
        )
        .unwrap();

        let src_omp_models = src_omp.join("models.yml");
        let dst_omp_models = dst_omp.join("models.yml");
        fs::write(
            &src_omp_models,
            "# OMP models\nproviders:\n  remote_p:\n    apiKey: sk-remote\nshared_defaults:\n  timeout: 30\n",
        )
        .unwrap();
        fs::write(
            &dst_omp_models,
            "providers:\n  local_p:\n    apiKey: sk-local\nshared_defaults:\n  timeout: 10\n",
        )
        .unwrap();

        let src_rules = vec![
            ManagedConfigRule {
                path: src_h.clone(),
                kind: ManagedConfigKind::HermesConfigYaml,
            },
            ManagedConfigRule {
                path: src_omp_models.clone(),
                kind: ManagedConfigKind::OmpModelsYaml,
            },
        ];
        let dst_rules = vec![
            ManagedConfigRule {
                path: dst_h.clone(),
                kind: ManagedConfigKind::HermesConfigYaml,
            },
            ManagedConfigRule {
                path: dst_omp_models.clone(),
                kind: ManagedConfigKind::OmpModelsYaml,
            },
        ];

        // 检视 YAML：顶层节点无 children，托管键标记正确
        let inspected_h = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Hermes,
            "config.yaml",
            |_| Ok(src_hermes.clone()),
            &src_rules,
        )
        .unwrap();
        assert_eq!(inspected_h.format, SyncExtraConfigFormat::Yaml);
        assert!(!inspected_h.supports_nested);
        assert!(inspected_h.has_managed_fields);
        assert!(
            inspected_h
                .nodes
                .iter()
                .find(|n| n.key == "mcp_servers")
                .unwrap()
                .managed
        );
        let agent_node = inspected_h.nodes.iter().find(|n| n.key == "agent").unwrap();
        assert!(!agent_node.managed);
        assert!(agent_node.children.is_empty());

        // 顶层序列 YAML（如 DSH patch）检视报错
        fs::write(src_hermes.join("seq.yml"), "- id: demo\n").unwrap();
        assert!(inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Hermes,
            "seq.yml",
            |_| Ok(src_hermes.clone()),
            &[],
        )
        .is_err());

        let entries = vec![
            entry_with_filter(
                SyncExtraRoot::Hermes,
                "config.yaml",
                true,
                SyncExtraJsonFilterMode::Exclude,
                &[&["local_paths"]],
            ),
            entry(SyncExtraRoot::Omp, "models.yml", true),
        ];

        let zip_path = src_tmp.path().join(REMOTE_EXTRA_ZIP);
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |root| match root {
                SyncExtraRoot::Hermes => Ok(src_hermes.clone()),
                SyncExtraRoot::Omp => Ok(src_omp.clone()),
                _ => unreachable!(),
            },
            &[],
            &src_rules,
        )
        .unwrap());

        let staged = extract_extra_zip_to_staging(&fs::read(&zip_path).unwrap()).unwrap();
        let archived_h =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Hermes, "config.yaml")).unwrap();
        assert!(!archived_h.contains("# Shared Hermes header"));
        assert!(!archived_h.contains("mcp_servers"));
        assert!(!archived_h.contains("local_paths"));
        assert!(archived_h.contains("max_turns: 90"));
        assert!(archived_h.contains("theme: dark"));

        let archived_omp =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Omp, "models.yml")).unwrap();
        assert!(!archived_omp.contains("# OMP models"));
        assert!(!archived_omp.contains("sk-remote"));
        assert!(archived_omp.contains("timeout: 30"));

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Hermes => Ok(dst_hermes.clone()),
                SyncExtraRoot::Omp => Ok(dst_omp.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert_eq!(backup.targets.len(), 2);
        backup.commit();

        let merged_h_raw = fs::read_to_string(&dst_h).unwrap();
        assert!(merged_h_raw.starts_with('\u{feff}'));
        assert!(merged_h_raw.contains("\r\n"));
        assert!(merged_h_raw.contains("# Local Hermes header"));
        assert!(merged_h_raw.trim_end().ends_with("..."));
        let merged_h: serde_yaml::Value =
            serde_yaml::from_str(merged_h_raw.trim_start_matches('\u{feff}')).unwrap();
        assert_eq!(merged_h["model"]["provider"].as_str(), Some("local"));
        assert_eq!(
            merged_h["mcp_servers"]["l"]["command"].as_str(),
            Some("local-mcp")
        );
        assert_eq!(merged_h["agent"]["max_turns"].as_i64(), Some(90));
        assert_eq!(
            merged_h["local_paths"]["workdir"].as_str(),
            Some("/workspace/local")
        );
        assert_eq!(merged_h["ui"]["theme"].as_str(), Some("dark"));
        assert!(merged_h.get("stale_block").is_none());

        let merged_omp: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&dst_omp_models).unwrap()).unwrap();
        assert_eq!(
            merged_omp["providers"]["local_p"]["apiKey"].as_str(),
            Some("sk-local")
        );
        assert!(merged_omp["providers"].get("remote_p").is_none());
        assert_eq!(merged_omp["shared_defaults"]["timeout"].as_i64(), Some(30));

        // 幂等性验证
        let second = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |root| match root {
                SyncExtraRoot::Hermes => Ok(dst_hermes.clone()),
                SyncExtraRoot::Omp => Ok(dst_omp.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert!(second.targets.is_empty());
    }

    #[test]
    fn regression_review_fixes_cover_opencode_v2_jsonc_bom_dotenv_and_toml() {
        let tmp = tempdir().unwrap();

        // 1. OpenCode v2 providers 托管保护 + opencode.json / Qoder settings.json 原生支持 JSONC 注释与尾逗号
        let oc_dir = tmp.path().join("opencode");
        let qoder_dir = tmp.path().join("qoder");
        fs::create_dir_all(&oc_dir).unwrap();
        fs::create_dir_all(&qoder_dir).unwrap();
        let oc_json = oc_dir.join("opencode.json");
        let qoder_json = qoder_dir.join("settings.json");
        fs::write(
            &oc_json,
            r#"{
  // OpenCode v2 comment
  "providers": { "v2p": { "apiKey": "sk-v2-secret" } },
  "provider": { "v1p": { "apiKey": "sk-v1-secret" } },
  "theme": "tokyo",
}
"#,
        )
        .unwrap();
        fs::write(
            &qoder_json,
            r#"{
  // Qoder comment with trailing comma
  "mcpServers": { "s1": { "command": "npx" } },
  "ui": { "fontSize": 14, },
}
"#,
        )
        .unwrap();
        let rules = vec![
            ManagedConfigRule {
                path: oc_json.clone(),
                kind: ManagedConfigKind::OpenCodeConfigJson,
            },
            ManagedConfigRule {
                path: qoder_json.clone(),
                kind: ManagedConfigKind::QoderSettingsJson,
            },
        ];

        let oc_inspected = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Opencode,
            "opencode.json",
            |_| Ok(oc_dir.clone()),
            &rules,
        )
        .unwrap();
        assert_eq!(oc_inspected.format, SyncExtraConfigFormat::Jsonc);
        assert!(
            oc_inspected
                .nodes
                .iter()
                .find(|n| n.key == "providers")
                .unwrap()
                .managed
        );

        let oc_stripped = strip_file_bytes(
            Some(ManagedConfigKind::OpenCodeConfigJson),
            None,
            &oc_json,
            &fs::read(&oc_json).unwrap(),
        )
        .unwrap();
        let oc_stripped_val: Value = serde_json::from_slice(&oc_stripped).unwrap();
        assert!(oc_stripped_val.get("providers").is_none());
        assert!(oc_stripped_val.get("provider").is_none());
        assert_eq!(oc_stripped_val["theme"], "tokyo");

        let qoder_inspected = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Qoder,
            "settings.json",
            |_| Ok(qoder_dir.clone()),
            &rules,
        )
        .unwrap();
        assert_eq!(qoder_inspected.format, SyncExtraConfigFormat::Jsonc);
        assert_eq!(qoder_inspected.nodes.len(), 2);

        // 2. 仅含 UTF-8 BOM 与空白的 JSONC / Dotenv 文件不报错、不产生多余空行
        let bom_jsonc = oc_dir.join("bom.jsonc");
        fs::write(&bom_jsonc, "\u{feff} \r\n ").unwrap();
        let bom_inspected = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Opencode,
            "bom.jsonc",
            |_| Ok(oc_dir.clone()),
            &[],
        )
        .unwrap();
        assert!(bom_inspected.nodes.is_empty());
        let bom_merged_jsonc = merge_jsonc_config_bytes(
            None,
            None,
            &bom_jsonc,
            Some("\u{feff}\r\n".as_bytes()),
            b"{\"theme\":\"dark\"}\n",
        )
        .unwrap();
        assert!(bom_merged_jsonc.starts_with(b"\xEF\xBB\xBF"));
        let bom_merged_env = merge_dotenv_config_bytes(
            None,
            None,
            &oc_dir.join(".env"),
            Some("\u{feff}\r\n".as_bytes()),
            b"A=1\n",
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(bom_merged_env).unwrap(),
            "\u{feff}A=1\r\n"
        );

        // 3. Dotenv 边界：紧贴等号的 # 不清空、合并无粘连、非引号内单引号不吞尾注释
        let env_path = oc_dir.join(".env");
        let env_stripped = strip_dotenv_config_bytes(
            None,
            None,
            &env_path,
            b"COLOR=#ff0000\nMSG=don't panic # drop me\nEMPTY= # drop comment\n",
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(env_stripped).unwrap(),
            "COLOR=#ff0000\nMSG=don't panic\nEMPTY=\n"
        );
        let env_merged = merge_dotenv_config_bytes(
            None,
            None,
            &env_path,
            Some(b"FOO=#oldhash\nBAR=old # keep note\n"),
            b"FOO=bar\nBAR=new\n",
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(env_merged).unwrap(),
            "FOO=bar\nBAR=new # keep note\n"
        );

        // 4. TOML SyncAll 保留本地标量行尾注释与子表注释/顺序，且 Include 模式遇远端标量不误报冲突
        let toml_path = oc_dir.join("config.toml");
        let local_toml = b"approval_policy = \"never\" # keep inline\n\n[features]\n# keep table comment\nshell_snapshot = true\n\n[model_providers.custom]\nbase_url = \"http://local\"\n";
        let merged_toml = merge_toml_config_bytes(
            Some(ManagedConfigKind::CodexConfigToml),
            None,
            &toml_path,
            Some(local_toml),
            b"approval_policy = \"on-request\"\n\n[features]\nshell_snapshot = true\n",
        )
        .unwrap();
        let merged_toml_str = String::from_utf8(merged_toml).unwrap();
        assert!(merged_toml_str.contains("approval_policy = \"on-request\" # keep inline"));
        assert!(merged_toml_str.contains("# keep table comment"));
        assert!(
            merged_toml_str.find("[features]").unwrap()
                < merged_toml_str.find("[model_providers.custom]").unwrap()
        );

        let include_filter = SyncExtraJsonFilter {
            mode: SyncExtraJsonFilterMode::Include,
            paths: vec![vec!["foo".to_string(), "bar".to_string()]],
        };
        let include_merged = merge_toml_config_bytes(
            None,
            Some(&include_filter),
            &toml_path,
            Some(b"[foo]\nbar = \"old\"\nlocal_only = \"keep\"\n"),
            b"foo = \"scalar\"\n",
        )
        .unwrap();
        let include_doc: DocumentMut = String::from_utf8(include_merged).unwrap().parse().unwrap();
        assert!(include_doc["foo"].get("bar").is_none());
        assert_eq!(include_doc["foo"]["local_only"].as_str(), Some("keep"));
    }

    #[test]
    #[serial_test::serial]
    fn stepcode_and_grokbuild_desktop_managed_configs_and_hints() {
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();

        let src_step = src_tmp.path().join(".stepcode");
        let dst_step = dst_tmp.path().join(".stepcode");
        let src_cursor = src_tmp.path().join(".cursor");
        let dst_cursor = dst_tmp.path().join(".cursor");
        for dir in [&src_step, &dst_step, &src_cursor, &dst_cursor] {
            fs::create_dir_all(dir).unwrap();
        }

        fs::write(
            src_step.join("config.toml"),
            "# remote comment\ndefaultProvider = \"remote-prov\"\ndefaultModel = \"remote-model\"\nskills = [\"!**/.claude/skills/**\"]\n\n[tools.approval]\nmode = \"auto\"\n\n[mcp_servers.remote_srv]\ncommand = \"npx\"\n",
        )
        .unwrap();
        fs::write(
            dst_step.join("config.toml"),
            "# local stepcode comment\ndefaultProvider = \"local-prov\"\ndefaultModel = \"local-model\"\n\n[tools.approval]\nmode = \"manual\" # keep inline\n\n[mcp_servers.local_srv]\ncommand = \"local-mcp\"\n",
        )
        .unwrap();

        fs::write(
            src_step.join("models.json"),
            "{\n  // remote comment\n  \"providers\": { \"remote\": { \"apiKey\": \"sk-remote\" } },\n  \"customFlag\": true\n}\n",
        )
        .unwrap();
        fs::write(
            dst_step.join("models.json"),
            "{\n  // keep local models comment\n  \"providers\": { \"local\": { \"apiKey\": \"sk-local\" } },\n  \"customFlag\": false\n}\n",
        )
        .unwrap();

        fs::write(
            src_cursor.join("mcp.json"),
            "{\n  // remote cursor comment\n  \"mcpServers\": { \"remote\": { \"command\": \"npx\" } },\n  \"customMeta\": \"from-remote\"\n}\n",
        )
        .unwrap();
        fs::write(
            dst_cursor.join("mcp.json"),
            "{\n  // keep local cursor comment\n  \"mcpServers\": { \"local\": { \"command\": \"local\" } },\n  \"customMeta\": \"from-local\"\n}\n",
        )
        .unwrap();

        let src_rules = vec![
            ManagedConfigRule {
                path: src_step.join("config.toml"),
                kind: ManagedConfigKind::StepCodeConfigToml,
            },
            ManagedConfigRule {
                path: src_step.join("models.json"),
                kind: ManagedConfigKind::StepCodeModelsJson,
            },
            ManagedConfigRule {
                path: src_cursor.join("mcp.json"),
                kind: ManagedConfigKind::McpServersJsonc,
            },
        ];
        let dst_rules = vec![
            ManagedConfigRule {
                path: dst_step.join("config.toml"),
                kind: ManagedConfigKind::StepCodeConfigToml,
            },
            ManagedConfigRule {
                path: dst_step.join("models.json"),
                kind: ManagedConfigKind::StepCodeModelsJson,
            },
            ManagedConfigRule {
                path: dst_cursor.join("mcp.json"),
                kind: ManagedConfigKind::McpServersJsonc,
            },
        ];

        // 检视字段树：托管键标 managed=true 且隐藏预览
        let step_inspect = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::Stepcode,
            "config.toml",
            |r| match r {
                SyncExtraRoot::Stepcode => Ok(src_step.clone()),
                _ => unreachable!(),
            },
            &src_rules,
        )
        .unwrap();
        assert_eq!(step_inspect.format, SyncExtraConfigFormat::Toml);
        assert!(step_inspect.has_managed_fields);
        assert!(step_inspect
            .nodes
            .iter()
            .any(|n| n.key == "defaultProvider" && n.managed && n.preview.is_none()));
        assert!(step_inspect
            .nodes
            .iter()
            .any(|n| n.key == "defaultModel" && n.managed && n.preview.is_none()));
        assert!(step_inspect
            .nodes
            .iter()
            .any(|n| n.key == "mcp_servers" && n.managed));
        assert!(step_inspect
            .nodes
            .iter()
            .any(|n| n.key == "tools" && !n.managed));

        let cursor_inspect = inspect_sync_extra_json_fields_with_rules(
            SyncExtraRoot::GrokbuildDesktop,
            "mcp.json",
            |r| match r {
                SyncExtraRoot::GrokbuildDesktop => Ok(src_cursor.clone()),
                _ => unreachable!(),
            },
            &src_rules,
        )
        .unwrap();
        assert_eq!(cursor_inspect.format, SyncExtraConfigFormat::Jsonc);
        assert!(cursor_inspect.has_managed_fields);
        assert!(cursor_inspect
            .nodes
            .iter()
            .any(|n| n.key == "mcpServers" && n.managed));
        assert!(cursor_inspect
            .nodes
            .iter()
            .any(|n| n.key == "customMeta" && !n.managed));

        let entries = vec![
            entry(SyncExtraRoot::Stepcode, "config.toml", true),
            entry(SyncExtraRoot::Stepcode, "models.json", true),
            entry(SyncExtraRoot::GrokbuildDesktop, "mcp.json", true),
        ];
        let zip_path = src_tmp.path().join("extra.zip");
        assert!(zip_extra_paths_with_rules(
            &entries,
            &zip_path,
            |r| match r {
                SyncExtraRoot::Stepcode => Ok(src_step.clone()),
                SyncExtraRoot::GrokbuildDesktop => Ok(src_cursor.clone()),
                _ => unreachable!(),
            },
            &[],
            &src_rules,
        )
        .unwrap());

        let zip_bytes = fs::read(&zip_path).unwrap();
        let staged = extract_extra_zip_to_staging(&zip_bytes).unwrap();

        let staged_step_toml =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Stepcode, "config.toml"))
                .unwrap();
        assert!(!staged_step_toml.contains("remote comment"));
        assert!(!staged_step_toml.contains("defaultProvider"));
        assert!(!staged_step_toml.contains("defaultModel"));
        assert!(!staged_step_toml.contains("mcp_servers"));
        assert!(staged_step_toml.contains("mode = \"auto\""));

        let staged_step_models =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::Stepcode, "models.json"))
                .unwrap();
        assert!(!staged_step_models.contains("remote comment"));
        assert!(!staged_step_models.contains("providers"));
        assert!(staged_step_models.contains("\"customFlag\": true"));

        let staged_cursor_mcp =
            fs::read_to_string(staged.entry_source(SyncExtraRoot::GrokbuildDesktop, "mcp.json"))
                .unwrap();
        assert!(!staged_cursor_mcp.contains("remote cursor comment"));
        assert!(!staged_cursor_mcp.contains("mcpServers"));
        assert!(staged_cursor_mcp.contains("\"customMeta\": \"from-remote\""));

        let backup = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |r| match r {
                SyncExtraRoot::Stepcode => Ok(dst_step.clone()),
                SyncExtraRoot::GrokbuildDesktop => Ok(dst_cursor.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        backup.commit();

        let merged_step_toml = fs::read_to_string(dst_step.join("config.toml")).unwrap();
        assert!(merged_step_toml.contains("# local stepcode comment"));
        assert!(merged_step_toml.contains("defaultProvider = \"local-prov\""));
        assert!(merged_step_toml.contains("defaultModel = \"local-model\""));
        assert!(merged_step_toml.contains("[mcp_servers.local_srv]"));
        assert!(!merged_step_toml.contains("remote_srv"));
        assert!(merged_step_toml.contains("mode = \"auto\" # keep inline"));
        let merged_step_doc: DocumentMut = merged_step_toml.parse().unwrap();
        assert_eq!(
            merged_step_doc["skills"]
                .as_array()
                .and_then(|arr| arr.get(0))
                .and_then(|val| val.as_str()),
            Some("!**/.claude/skills/**")
        );

        let merged_step_models = fs::read_to_string(dst_step.join("models.json")).unwrap();
        assert!(merged_step_models.contains("// keep local models comment"));
        assert!(merged_step_models.contains("\"sk-local\""));
        assert!(!merged_step_models.contains("sk-remote"));
        assert!(merged_step_models.contains("\"customFlag\": true"));

        let merged_cursor_mcp = fs::read_to_string(dst_cursor.join("mcp.json")).unwrap();
        assert!(merged_cursor_mcp.contains("// keep local cursor comment"));
        assert!(merged_cursor_mcp.contains("\"local\""));
        assert!(!merged_cursor_mcp.contains("\"remote\""));
        assert!(merged_cursor_mcp.contains("\"customMeta\": \"from-remote\""));

        // 二次还原应为幂等空操作
        let second = apply_staged_extra_paths_with_rules(
            &staged,
            &entries,
            |r| match r {
                SyncExtraRoot::Stepcode => Ok(dst_step.clone()),
                SyncExtraRoot::GrokbuildDesktop => Ok(dst_cursor.clone()),
                _ => unreachable!(),
            },
            &[],
            &dst_rules,
        )
        .unwrap();
        assert!(second.targets.is_empty());

        // 核验默认收集的托管规则、Skills 排除与浏览提示覆盖 Step Code 与 Grok Build Desktop
        let default_rules = normalize_managed_config_rules(&collect_managed_config_rules());
        assert_eq!(
            find_managed_config_kind(
                &canonical_or_normalized_path(&crate::grok_desktop::cursor_mcp_path()),
                &default_rules,
            ),
            Some(ManagedConfigKind::McpServersJsonc)
        );
        assert_eq!(
            find_managed_config_kind(
                &canonical_or_normalized_path(
                    &crate::stepcode_config::get_stepcode_config_path().unwrap()
                ),
                &default_rules,
            ),
            Some(ManagedConfigKind::StepCodeConfigToml)
        );
        assert_eq!(
            find_managed_config_kind(
                &canonical_or_normalized_path(
                    &crate::stepcode_config::get_stepcode_models_path().unwrap()
                ),
                &default_rules,
            ),
            Some(ManagedConfigKind::StepCodeModelsJson)
        );

        let default_skills = collect_managed_skills_dirs();
        let step_skills = canonical_or_normalized_path(
            &crate::stepcode_config::get_stepcode_skills_dir().unwrap(),
        );
        assert!(default_skills.iter().any(|d| paths_equal(d, &step_skills)));

        let default_hints = collect_managed_file_hints().normalized();
        assert_eq!(
            default_hints.classify(&canonical_or_normalized_path(
                &crate::grok_desktop::cursor_mcp_path()
            )),
            Some(SyncExtraBrowseManagedHint::Mcp)
        );
        assert_eq!(
            default_hints.classify(&canonical_or_normalized_path(
                &crate::grok_desktop::grok_build_desktop_byok_path()
            )),
            Some(SyncExtraBrowseManagedHint::BuiltinConfig)
        );
        assert_eq!(
            default_hints.classify(&canonical_or_normalized_path(
                &crate::stepcode_config::get_stepcode_prompts_file().unwrap()
            )),
            Some(SyncExtraBrowseManagedHint::Prompts)
        );
        assert_eq!(
            default_hints.classify(&canonical_or_normalized_path(
                &crate::stepcode_config::get_stepcode_config_path().unwrap()
            )),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        assert_eq!(
            default_hints.classify(&canonical_or_normalized_path(
                &crate::stepcode_config::get_stepcode_models_path().unwrap()
            )),
            Some(SyncExtraBrowseManagedHint::UserFieldsOnly)
        );
        assert_eq!(
            default_hints.classify(&canonical_or_normalized_path(
                &crate::stepcode_config::get_stepcode_auth_path().unwrap()
            )),
            Some(SyncExtraBrowseManagedHint::BuiltinConfig)
        );
        assert_eq!(
            default_hints.classify(&canonical_or_normalized_path(
                &crate::stepcode_config::get_stepcode_login_state_path().unwrap()
            )),
            Some(SyncExtraBrowseManagedHint::BuiltinConfig)
        );
    }

    #[test]
    fn local_active_toggles_whole_files_and_dirs_and_preserves_nested_managed_configs() {
        let tmp = tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");
        let step_dir = tmp.path().join(".stepcode");
        let stash_dir = tmp.path().join("extra-stash");
        fs::create_dir_all(claude_dir.join("hooks")).unwrap();
        fs::create_dir_all(step_dir.join("agent")).unwrap();

        fs::write(claude_dir.join("statusline.exe"), b"binary-statusline").unwrap();
        fs::write(
            claude_dir.join("hooks").join("guard.sh"),
            "#!/bin/sh\necho ok\n",
        )
        .unwrap();
        fs::write(step_dir.join("agent").join("AGENTS.md"), "# Team Rules\n").unwrap();
        fs::write(
            step_dir.join("agent").join("models.json"),
            "{\n  // local models comment\n  \"providers\": { \"local\": { \"apiKey\": \"sk-1\" } },\n  \"customNote\": \"stashed-note\"\n}\n",
        )
        .unwrap();

        let rules = vec![ManagedConfigRule {
            path: step_dir.join("agent").join("models.json"),
            kind: ManagedConfigKind::StepCodeModelsJson,
        }];
        let resolve = |root: SyncExtraRoot| match root {
            SyncExtraRoot::Claude => Ok(claude_dir.clone()),
            SyncExtraRoot::Stepcode => Ok(step_dir.clone()),
            _ => unreachable!(),
        };

        let exe_entry = entry(SyncExtraRoot::Claude, "statusline.exe", true);
        let hooks_entry = entry(SyncExtraRoot::Claude, "hooks", true);
        let agent_entry = entry(SyncExtraRoot::Stepcode, "agent", true);

        // 停用整文件与整目录：业务目录消失，暂存区落盘
        set_extra_path_local_active_with_rules(
            &exe_entry,
            false,
            false,
            &stash_dir,
            resolve,
            &[],
            &rules,
        )
        .unwrap();
        assert!(!claude_dir.join("statusline.exe").exists());
        assert_eq!(
            fs::read(stash_dir.join("claude").join("statusline.exe")).unwrap(),
            b"binary-statusline"
        );

        set_extra_path_local_active_with_rules(
            &hooks_entry,
            false,
            false,
            &stash_dir,
            resolve,
            &[],
            &rules,
        )
        .unwrap();
        assert!(!claude_dir.join("hooks").exists());
        assert_eq!(
            fs::read_to_string(stash_dir.join("claude").join("hooks").join("guard.sh")).unwrap(),
            "#!/bin/sh\necho ok\n"
        );

        // 停用含嵌套托管配置文件的目录：非托管文件移出，托管文件保留本机托管字段并剥离用户字段进暂存区
        set_extra_path_local_active_with_rules(
            &agent_entry,
            false,
            false,
            &stash_dir,
            resolve,
            &[],
            &rules,
        )
        .unwrap();
        assert!(!step_dir.join("agent").join("AGENTS.md").exists());
        let live_models_while_off =
            fs::read_to_string(step_dir.join("agent").join("models.json")).unwrap();
        assert!(live_models_while_off.contains("// local models comment"));
        assert!(live_models_while_off.contains("\"sk-1\""));
        assert!(!live_models_while_off.contains("customNote"));

        let stashed_models =
            fs::read_to_string(stash_dir.join("stepcode").join("agent").join("models.json"))
                .unwrap();
        assert!(!stashed_models.contains("providers"));
        assert!(stashed_models.contains("\"customNote\": \"stashed-note\""));

        // 停用期间本机切换了供应商
        fs::write(
            step_dir.join("agent").join("models.json"),
            "{\n  // local models comment\n  \"providers\": { \"switched\": { \"apiKey\": \"sk-2\" } }\n}\n",
        )
        .unwrap();

        // 重新启用：整文件与目录还原，嵌套托管文件保留停用期间的新供应商并合并回暂存用户字段，空暂存目录被清理
        for item in [&exe_entry, &hooks_entry, &agent_entry] {
            set_extra_path_local_active_with_rules(
                item,
                true,
                true,
                &stash_dir,
                resolve,
                &[],
                &rules,
            )
            .unwrap();
        }
        assert_eq!(
            fs::read(claude_dir.join("statusline.exe")).unwrap(),
            b"binary-statusline"
        );
        assert_eq!(
            fs::read_to_string(claude_dir.join("hooks").join("guard.sh")).unwrap(),
            "#!/bin/sh\necho ok\n"
        );
        assert_eq!(
            fs::read_to_string(step_dir.join("agent").join("AGENTS.md")).unwrap(),
            "# Team Rules\n"
        );
        let reactivated_models =
            fs::read_to_string(step_dir.join("agent").join("models.json")).unwrap();
        assert!(reactivated_models.contains("// local models comment"));
        assert!(reactivated_models.contains("\"sk-2\""));
        assert!(!reactivated_models.contains("\"sk-1\""));
        assert!(reactivated_models.contains("\"customNote\": \"stashed-note\""));
        assert!(!stash_dir.exists());
    }

    #[test]
    fn local_active_toggles_partial_configs_and_reconciles_filter_changes_while_disabled() {
        let tmp = tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");
        let codex_dir = tmp.path().join(".codex");
        let stash_dir = tmp.path().join("extra-stash");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::create_dir_all(&codex_dir).unwrap();

        let claude_settings_path = claude_dir.join("settings.json");
        let codex_config_path = codex_dir.join("config.toml");

        fs::write(
            &claude_settings_path,
            "{\n  \"env\": {\n    \"ANTHROPIC_AUTH_TOKEN\": \"sk-local\",\n    \"MY_SYNC_VAR\": \"v1\"\n  },\n  \"hooks\": { \"PreToolUse\": [] },\n  \"statusLine\": { \"type\": \"command\" },\n  \"trustedWorkspaces\": [\"D:/work\"]\n}\n",
        )
        .unwrap();
        fs::write(
            &codex_config_path,
            "# keep header comment\nmodel = \"gpt-5\"\napproval_policy = \"on-request\" # inline\n",
        )
        .unwrap();

        let rules = vec![
            ManagedConfigRule {
                path: claude_settings_path.clone(),
                kind: ManagedConfigKind::ClaudeSettingsJson,
            },
            ManagedConfigRule {
                path: codex_config_path.clone(),
                kind: ManagedConfigKind::CodexConfigToml,
            },
        ];
        let resolve = |root: SyncExtraRoot| match root {
            SyncExtraRoot::Claude => Ok(claude_dir.clone()),
            SyncExtraRoot::Codex => Ok(codex_dir.clone()),
            _ => unreachable!(),
        };

        let claude_entry = entry_with_filter(
            SyncExtraRoot::Claude,
            "settings.json",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[&["trustedWorkspaces"]],
        );
        let initial_filter = claude_entry.json_filter.clone().unwrap();
        let codex_entry = entry(SyncExtraRoot::Codex, "config.toml", true);

        set_extra_path_local_active_with_rules(
            &claude_entry,
            false,
            false,
            &stash_dir,
            resolve,
            &[],
            &rules,
        )
        .unwrap();
        set_extra_path_local_active_with_rules(
            &codex_entry,
            false,
            false,
            &stash_dir,
            resolve,
            &[],
            &rules,
        )
        .unwrap();

        // 停用后：本机仅保留托管字段与排除字段（含注释），同步字段进入暂存区
        let live_claude: Value =
            serde_json::from_str(&fs::read_to_string(&claude_settings_path).unwrap()).unwrap();
        assert_eq!(live_claude["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-local");
        assert!(live_claude["env"].get("MY_SYNC_VAR").is_none());
        assert!(live_claude.get("hooks").is_none());
        assert!(live_claude.get("statusLine").is_none());
        assert_eq!(live_claude["trustedWorkspaces"][0], "D:/work");

        let stashed_claude: Value = serde_json::from_str(
            &fs::read_to_string(stash_dir.join("claude").join("settings.json")).unwrap(),
        )
        .unwrap();
        assert!(stashed_claude["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert_eq!(stashed_claude["env"]["MY_SYNC_VAR"], "v1");
        assert!(stashed_claude.get("hooks").is_some());
        assert!(stashed_claude.get("statusLine").is_some());
        assert!(stashed_claude.get("trustedWorkspaces").is_none());

        let live_codex = fs::read_to_string(&codex_config_path).unwrap();
        assert!(live_codex.contains("# keep header comment"));
        assert!(live_codex.contains("model = \"gpt-5\""));
        assert!(!live_codex.contains("approval_policy"));

        // 停用期间检视字段树：仍可看到本机托管字段 + 本机排除字段 + 暂存区同步字段的完整视图
        let mut disabled_map = BTreeMap::new();
        disabled_map.insert("claude".to_string(), vec!["settings.json".to_string()]);
        disabled_map.insert("codex".to_string(), vec!["config.toml".to_string()]);

        let inspected = inspect_sync_extra_json_fields_with_local_state(
            SyncExtraRoot::Claude,
            "settings.json",
            resolve,
            &rules,
            &disabled_map,
            Some(&stash_dir),
            Some(&initial_filter),
        )
        .unwrap();
        assert!(inspected.exists);
        let top_keys: Vec<&str> = inspected.nodes.iter().map(|n| n.key.as_str()).collect();
        assert!(top_keys.contains(&"env"));
        assert!(top_keys.contains(&"hooks"));
        assert!(top_keys.contains(&"statusLine"));
        assert!(top_keys.contains(&"trustedWorkspaces"));

        // 停用期间修改字段筛选：改为排除 statusLine、不再排除 trustedWorkspaces
        let next_claude_entry = entry_with_filter(
            SyncExtraRoot::Claude,
            "settings.json",
            true,
            SyncExtraJsonFilterMode::Exclude,
            &[&["statusLine"]],
        );
        let reconcile_backup = reconcile_disabled_entries_on_save_with_rules(
            std::slice::from_ref(&claude_entry),
            std::slice::from_ref(&next_claude_entry),
            &disabled_map,
            &stash_dir,
            resolve,
            &rules,
        )
        .unwrap();
        reconcile_backup.commit();

        let reconciled_live: Value =
            serde_json::from_str(&fs::read_to_string(&claude_settings_path).unwrap()).unwrap();
        assert_eq!(reconciled_live["statusLine"]["type"], "command");
        assert!(reconciled_live.get("trustedWorkspaces").is_none());
        assert!(reconciled_live.get("hooks").is_none());

        let reconciled_stash: Value = serde_json::from_str(
            &fs::read_to_string(stash_dir.join("claude").join("settings.json")).unwrap(),
        )
        .unwrap();
        assert!(reconciled_stash.get("statusLine").is_none());
        assert_eq!(reconciled_stash["trustedWorkspaces"][0], "D:/work");
        assert!(reconciled_stash.get("hooks").is_some());

        // 重新启用：暂存字段全部无损合并回本机配置
        set_extra_path_local_active_with_rules(
            &next_claude_entry,
            true,
            true,
            &stash_dir,
            resolve,
            &[],
            &rules,
        )
        .unwrap();
        set_extra_path_local_active_with_rules(
            &codex_entry,
            true,
            true,
            &stash_dir,
            resolve,
            &[],
            &rules,
        )
        .unwrap();

        let final_claude: Value =
            serde_json::from_str(&fs::read_to_string(&claude_settings_path).unwrap()).unwrap();
        assert_eq!(final_claude["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-local");
        assert_eq!(final_claude["env"]["MY_SYNC_VAR"], "v1");
        assert!(final_claude.get("hooks").is_some());
        assert_eq!(final_claude["statusLine"]["type"], "command");
        assert_eq!(final_claude["trustedWorkspaces"][0], "D:/work");

        let final_codex = fs::read_to_string(&codex_config_path).unwrap();
        assert!(final_codex.contains("# keep header comment"));
        assert!(final_codex.contains("model = \"gpt-5\""));
        assert!(final_codex.contains("approval_policy = \"on-request\""));
        assert!(!stash_dir.exists());
    }

    #[test]
    fn cloud_sync_packs_from_and_restores_into_stash_when_locally_disabled() {
        let sender_tmp = tempdir().unwrap();
        let receiver_tmp = tempdir().unwrap();

        let sender_claude = sender_tmp.path().join(".claude");
        let sender_qoder = sender_tmp.path().join(".qoder");
        fs::create_dir_all(sender_claude.join("hooks")).unwrap();
        fs::create_dir_all(&sender_qoder).unwrap();
        fs::write(
            sender_claude.join("hooks").join("run.sh"),
            "echo from-sender-v2\n",
        )
        .unwrap();
        fs::write(
            sender_claude.join("settings.json"),
            "{\n  \"env\": { \"ANTHROPIC_AUTH_TOKEN\": \"sk-sender\", \"SYNC_FLAG\": \"remote\" },\n  \"hooks\": { \"Stop\": [] },\n  \"trustedWorkspaces\": [\"/sender\"]\n}\n",
        )
        .unwrap();
        fs::write(
            sender_qoder.join("settings.json"),
            "{\n  \"providers\": { \"p\": {} },\n  \"general\": { \"vimMode\": true }\n}\n",
        )
        .unwrap();

        let sender_rules = vec![
            ManagedConfigRule {
                path: sender_claude.join("settings.json"),
                kind: ManagedConfigKind::ClaudeSettingsJson,
            },
            ManagedConfigRule {
                path: sender_qoder.join("settings.json"),
                kind: ManagedConfigKind::QoderSettingsJson,
            },
        ];

        let entries = vec![
            entry(SyncExtraRoot::Claude, "hooks", true),
            entry_with_filter(
                SyncExtraRoot::Claude,
                "settings.json",
                true,
                SyncExtraJsonFilterMode::Exclude,
                &[&["trustedWorkspaces"]],
            ),
            entry(SyncExtraRoot::Qoder, "settings.json", true),
        ];

        let sender_zip = sender_tmp.path().join("sender-extra.zip");
        assert!(zip_extra_paths_with_rules(
            &entries,
            &sender_zip,
            |r| match r {
                SyncExtraRoot::Claude => Ok(sender_claude.clone()),
                SyncExtraRoot::Qoder => Ok(sender_qoder.clone()),
                _ => unreachable!(),
            },
            &[],
            &sender_rules,
        )
        .unwrap());

        // 接收端设备：claude/hooks、claude/settings.json 与尚未安装根目录的 qoder/settings.json 均设为“本机停用”
        let receiver_claude = receiver_tmp.path().join(".claude");
        let receiver_qoder = receiver_tmp.path().join(".qoder"); // 故意不创建目录
        let receiver_stash = receiver_tmp.path().join("extra-stash");
        fs::create_dir_all(&receiver_claude).unwrap();
        fs::write(
            receiver_claude.join("settings.json"),
            "{\n  \"env\": { \"ANTHROPIC_AUTH_TOKEN\": \"sk-receiver\" },\n  \"trustedWorkspaces\": [\"D:/receiver\"]\n}\n",
        )
        .unwrap();

        let receiver_rules = vec![
            ManagedConfigRule {
                path: receiver_claude.join("settings.json"),
                kind: ManagedConfigKind::ClaudeSettingsJson,
            },
            ManagedConfigRule {
                path: receiver_qoder.join("settings.json"),
                kind: ManagedConfigKind::QoderSettingsJson,
            },
        ];
        let mut disabled_map = BTreeMap::new();
        disabled_map.insert(
            "claude".to_string(),
            vec!["hooks".to_string(), "settings.json".to_string()],
        );
        disabled_map.insert("qoder".to_string(), vec!["settings.json".to_string()]);

        let staged = extract_extra_zip_to_staging(&fs::read(&sender_zip).unwrap()).unwrap();
        let restore_backup = apply_staged_extra_paths_with_local_state(
            &staged,
            &entries,
            |r| match r {
                SyncExtraRoot::Claude => Ok(receiver_claude.clone()),
                SyncExtraRoot::Qoder => Ok(receiver_qoder.clone()),
                _ => unreachable!(),
            },
            &[],
            &receiver_rules,
            &disabled_map,
            Some(&receiver_stash),
        )
        .unwrap();
        restore_backup.commit();

        // 验证接收端业务磁盘未被写入停用项，甚至未创建 ~/.qoder 目录，而暂存区已更新为远端最新内容
        assert!(!receiver_claude.join("hooks").exists());
        assert!(!receiver_qoder.exists());
        let receiver_live_claude: Value = serde_json::from_str(
            &fs::read_to_string(receiver_claude.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            receiver_live_claude["env"]["ANTHROPIC_AUTH_TOKEN"],
            "sk-receiver"
        );
        assert!(receiver_live_claude["env"].get("SYNC_FLAG").is_none());
        assert!(receiver_live_claude.get("hooks").is_none());
        assert_eq!(receiver_live_claude["trustedWorkspaces"][0], "D:/receiver");

        assert_eq!(
            fs::read_to_string(receiver_stash.join("claude").join("hooks").join("run.sh")).unwrap(),
            "echo from-sender-v2\n"
        );

        // 即使接收端未创建 ~/.qoder，检视 qoder/settings.json 字段树仍能从暂存区读取
        let qoder_inspect = inspect_sync_extra_json_fields_with_local_state(
            SyncExtraRoot::Qoder,
            "settings.json",
            |r| match r {
                SyncExtraRoot::Qoder => Ok(receiver_qoder.clone()),
                _ => unreachable!(),
            },
            &receiver_rules,
            &disabled_map,
            Some(&receiver_stash),
            None,
        )
        .unwrap();
        assert!(qoder_inspect.exists);
        assert!(qoder_inspect.nodes.iter().any(|n| n.key == "general"));

        // 从接收端执行上传打包：自动从 extra-stash 读取停用项打包进 extra.zip，不丢失远端文件
        let reupload_zip = receiver_tmp.path().join("reupload-extra.zip");
        assert!(zip_extra_paths_with_local_state(
            &entries,
            &reupload_zip,
            |r| match r {
                SyncExtraRoot::Claude => Ok(receiver_claude.clone()),
                SyncExtraRoot::Qoder => Ok(receiver_qoder.clone()),
                _ => unreachable!(),
            },
            &[],
            &receiver_rules,
            &disabled_map,
            Some(&receiver_stash),
        )
        .unwrap());
        let reuploaded_staged =
            extract_extra_zip_to_staging(&fs::read(&reupload_zip).unwrap()).unwrap();
        assert_eq!(
            fs::read_to_string(
                reuploaded_staged.entry_source(SyncExtraRoot::Claude, "hooks/run.sh")
            )
            .unwrap(),
            "echo from-sender-v2\n"
        );
        let reuploaded_qoder: Value = serde_json::from_str(
            &fs::read_to_string(
                reuploaded_staged.entry_source(SyncExtraRoot::Qoder, "settings.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(reuploaded_qoder["general"]["vimMode"], true);

        // 随后在接收端开启“本机生效”：暂存区最新远端内容立即落盘合并
        for item in &entries {
            set_extra_path_local_active_with_rules(
                item,
                true,
                true,
                &receiver_stash,
                |r| match r {
                    SyncExtraRoot::Claude => Ok(receiver_claude.clone()),
                    SyncExtraRoot::Qoder => Ok(receiver_qoder.clone()),
                    _ => unreachable!(),
                },
                &[],
                &receiver_rules,
            )
            .unwrap();
        }
        assert_eq!(
            fs::read_to_string(receiver_claude.join("hooks").join("run.sh")).unwrap(),
            "echo from-sender-v2\n"
        );
        let activated_claude: Value = serde_json::from_str(
            &fs::read_to_string(receiver_claude.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            activated_claude["env"]["ANTHROPIC_AUTH_TOKEN"],
            "sk-receiver"
        );
        assert_eq!(activated_claude["env"]["SYNC_FLAG"], "remote");
        assert!(activated_claude.get("hooks").is_some());
        assert_eq!(activated_claude["trustedWorkspaces"][0], "D:/receiver");
        let activated_qoder: Value = serde_json::from_str(
            &fs::read_to_string(receiver_qoder.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(activated_qoder["general"]["vimMode"], true);
        assert!(!receiver_stash.exists());
    }
}
