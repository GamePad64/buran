//! Configuration loading: global `config.toml`, project `buran.config.toml`,
//! and project `.mcp.json`.
//!
//! Precedence (ADR 0003): global file first, project file overrides provider
//! fields and appends skills dirs, `.mcp.json` appends servers (project wins
//! name collisions). `BURAN_API_KEY` overrides any configured API key.
//!
//! Env access goes through injectable readers so tests never touch process env.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Reads one environment variable. Production reads `std::env`; tests inject.
pub trait Env {
    fn get(&self, name: &str) -> Option<String>;
}

/// Reads the real process environment.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessEnv;

impl Env for ProcessEnv {
    fn get(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

impl<F> Env for F
where
    F: for<'a> Fn(&'a str) -> Option<String>,
{
    fn get(&self, name: &str) -> Option<String> {
        self(name)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed reading {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed parsing {path}: {source}")]
    Parse {
        path: PathBuf,
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKey {
    Explicit(String),
    FromEnv(String),
}

impl ApiKey {
    /// Resolves against the real process environment.
    pub fn resolve(&self) -> Result<String, ConfigError> {
        self.resolve_with(ProcessEnv)
    }

    /// Resolves against an injected environment (tests).
    pub fn resolve_with(&self, env: impl Env) -> Result<String, ConfigError> {
        match self {
            ApiKey::Explicit(s) => Ok(s.clone()),
            ApiKey::FromEnv(var) => env.get(var).ok_or_else(|| ConfigError::Parse {
                path: PathBuf::from("<env>"),
                source: format!("api key env var {var} is not set").into(),
            }),
        }
    }
}

/// `[providers.<name>]` — a connection point only (ADR 0015): base_url,
/// credentials, and a reserved future `module` field for transport
/// modules. Nothing model-shaped lives here.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
#[serde(default)]
pub struct ProviderToml {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    /// Reserved for future transport/connector module identifiers; parsed
    /// but unused (ADR 0015 out-of-scope note).
    pub module: Option<String>,
}

/// `[models."<provider>/<model>"]` — a model card: per-model parameters
/// layered onto the provider connection. Fixed key set (unknown keys are a
/// parse error, not silently ignored).
#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ModelCardToml {
    /// Context window, `"128k"`/`"1m"`-style.
    pub context: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    pub top_p: Option<f64>,
}

/// `[roles]` — string references into the registry
/// (`"<provider>/<model>"`). `session` selects the LLM-loop model; the
/// utility roles are optional (unset = feature off).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
#[serde(default)]
pub struct RolesToml {
    pub session: Option<String>,
    pub title: Option<String>,
    pub summarizer: Option<String>,
    pub command_guard: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub api_key: ApiKey,
    /// The model's context window in tokens; `None` = unknown, callers
    /// apply the 128k hard default (ADR 0006).
    pub context_window: Option<usize>,
}

/// `[compaction]` settings (ADR 0006 trigger policy). Defaults keep
/// auto-compaction ON: real work should not think about context growth.
/// The summarizer provider moved to `[roles] summarizer` (ADR 0015).
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionConfig {
    /// Compact automatically after a turn when the window estimate
    /// crosses the threshold.
    pub auto: bool,
    /// Tokens reserved under the context window for the model's reply
    /// and tool traffic; auto-compact triggers above
    /// `context_window − reserve`.
    pub reserve: usize,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            auto: true,
            reserve: 8192,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct McpServerToml {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Not parsed from TOML/JSON: stamped by the loader with the file path.
    #[serde(skip)]
    pub source: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// The config file this server came from (`~/.config/buran/config.toml`,
    /// a project `buran.config.toml`, or the project `.mcp.json`). surfaced
    /// by `/mcp` and `mcp list` so the user can find the file to edit.
    pub source: PathBuf,
}

impl From<McpServerToml> for McpServerConfig {
    fn from(t: McpServerToml) -> Self {
        Self {
            name: t.name,
            command: t.command,
            args: t.args,
            env: t.env,
            source: t.source,
        }
    }
}

/// `.mcp.json` entry: `command` optional at parse (entries without one are
/// skipped with a report, not a fatal error), `args`/`env` optional
/// (Claude-Code-style de-facto standard format).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpJsonServer {
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionPolicy {
    AllowAll,
    DenyAll,
    #[default]
    Ask,
}

impl PermissionPolicy {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "allow_all" => Some(Self::AllowAll),
            "deny_all" => Some(Self::DenyAll),
            "ask" => Some(Self::Ask),
            _ => None,
        }
    }
}

/// A fully resolved registry entry (ADR 0015): provider connection +
/// model card parameters merged. Roles hold these, already resolved at
/// config load; consumers never re-resolve.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedModel {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: ApiKey,
    pub context_window: Option<usize>,
    /// Model-card sampling parameters (ADR 0015); `None` fields leave the
    /// endpoint defaults.
    pub params: crate::llm::RequestParams,
}

/// Resolved `[roles]`: each set role points at a full model. `session`
/// drives the LLM loop; utility roles are feature-off when `None`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RolesConfig {
    pub session: Option<ResolvedModel>,
    pub title: Option<ResolvedModel>,
    pub summarizer: Option<ResolvedModel>,
    pub command_guard: Option<ResolvedModel>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// The session role flattened into the legacy single-provider shape —
    /// the LLM loop's client is built from it. `None` = no session role
    /// configured (serve has no LLM).
    pub provider: Option<ProviderConfig>,
    /// The registry (ADR 0015): all configured providers by name.
    pub providers: BTreeMap<String, ProviderConfig>,
    /// All roles, resolved at load time.
    pub roles: RolesConfig,
    pub mcp_servers: Vec<McpServerConfig>,
    pub skills_dirs: Vec<PathBuf>,
    pub permission: PermissionPolicy,
    /// How long `session/request_permission` waits for the client before
    /// denying (Ask policy). Not user-configurable in v1.
    pub permission_timeout: std::time::Duration,
    /// Sessions-store root override; `None` uses `Store::default_root()`
    /// (`~/.local/state/buran/sessions`). Not a config-file key (YAGNI,
    /// sessions store spec): the field exists for tests and embedding.
    pub sessions_dir: Option<PathBuf>,
    /// `[compaction]` trigger policy (ADR 0006).
    pub compaction: CompactionConfig,
    /// `[subagents]` delegation policy (ADR 0011): opt-in server.
    pub subagents: SubagentsConfig,
    /// `[hooks]` user event hooks (ADR 0012): commands run at harness
    /// events; fail-open.
    pub hooks: HooksConfig,
    /// `[agentsmd]` searched instruction-file names (default
    /// `["AGENTS.md"]`; adding "CLAUDE.md" absorbs Claude Code projects).
    pub agentsmd: AgentsMdConfig,
    /// `[diff]` file-change diff watch (tool calls that modify files get
    /// a reconstructed before/after diff, shown to the ACP client).
    pub diff: DiffConfig,
    /// `[tui]` terminal-client settings. The harness itself never reads
    /// it; `buran-tui` resolves the theme from it at startup.
    pub tui: TuiConfig,
    /// Parent session id when this server runs AS a subagent
    /// (`--subagent-of`); newSession writes it into the transcript head.
    /// Not a config-file key — a CLI-injected runtime field.
    pub subagent_parent: Option<String>,
}

/// `[diff]`: the diff-watch knobs. Enabled by default — the diff travels
/// only to the client UI (never into model history), so the cost is one
/// file read per candidate path on a changing call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffConfig {
    pub enabled: bool,
}

impl Default for DiffConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// `[agentsmd]`: which instruction-file names the loader searches
/// (default: AGENTS.md only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentsMdConfig {
    pub files: Vec<String>,
}

impl Default for AgentsMdConfig {
    fn default() -> Self {
        Self {
            files: buran_default_names()
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }
}

/// The default searched names, shared with the loader.
pub fn buran_default_names() -> &'static [&'static str] {
    &["AGENTS.md"]
}

/// `[hooks]`: user event-hook commands (ADR 0012). One command per
/// event; the logic lives entirely outside the binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HooksConfig {
    /// Run after each tool result; may rewrite it.
    pub post_tool_use: Option<String>,
    /// Run when a turn resolves; observe-only.
    pub on_turn_end: Option<String>,
    /// Per-hook wall-clock cap, seconds.
    pub timeout_secs: u64,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            post_tool_use: None,
            on_turn_end: None,
            timeout_secs: 10,
        }
    }
}

/// `[subagents]`: the delegation server's knobs. Disabled by default —
/// the user opts in by adding the section and registering the server in
/// `.mcp.json`.
#[derive(Debug, Clone, PartialEq)]
pub struct SubagentsConfig {
    pub enabled: bool,
    /// Child model reference into the registry (ADR 0015); `None` =
    /// children inherit the session role.
    pub model: Option<ResolvedModel>,
    /// Hard cap of live child agents.
    pub max_children: usize,
    /// Default child wall-clock, seconds.
    pub timeout_secs: u64,
}

impl Default for SubagentsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model: None,
            max_children: 4,
            timeout_secs: 600,
        }
    }
}

/// Drops the `subagents` MCP entry from a config: the depth-≤-2 rule,
/// mechanically. A child spawned with the filtered config has no spawn
/// tool, so grandchildren are impossible — one filter, no harness branch.
pub fn filter_for_subagent(mut config: Config) -> Config {
    config
        .mcp_servers
        .retain(|server| server.name != "subagents");
    config
}

/// `[tui]`: settings for the `buran-tui` client. The only knob so far is
/// the ratcn theme preset name; an unset theme means the runtime default
/// (`default_dark`). Unknown preset names are a startup error in the TUI,
/// not a silent fallback — a typo should be loud.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TuiConfig {
    pub theme: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct TuiToml {
    theme: Option<String>,
}

/// Serialized top-level shape of a config file (ADR 0015 registry form).
/// Registry parse error for legacy keys: the ADR 0015 migration is manual,
/// so the old sections must fail loudly and point at the README section.
fn legacy_key_error(key: &str) -> ConfigError {
    ConfigError::Parse {
        path: PathBuf::from("<config>"),
        source: format!(
            "`{key}` was replaced by the provider/model registry in ADR 0015 — see README \"Migrating to the registry\""
        )
        .into(),
    }
}

/// Parses a `"128k"`/`"1m"`-style context string into a token count.
/// Plain digits are tokens as-is; anything else is None (callers decide
/// whether that is a config error).
pub fn parse_context(s: &str) -> Option<usize> {
    let trimmed = s.trim();
    if let Some(num) = trimmed.strip_suffix(['k', 'K']) {
        num.trim().parse::<usize>().ok().map(|n| n * 1024)
    } else if let Some(num) = trimmed.strip_suffix(['m', 'M']) {
        num.trim().parse::<usize>().ok().map(|n| n * 1024 * 1024)
    } else {
        trimmed.parse::<usize>().ok()
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct ConfigFile {
    /// Legacy `[provider]` — ADR 0015 removed it; presence is a targeted
    /// error (manual migration), not a silent ignore.
    provider: Option<toml::Value>,
    providers: Option<BTreeMap<String, ProviderToml>>,
    models: Option<BTreeMap<String, ModelCardToml>>,
    roles: Option<RolesToml>,
    mcp_servers: Vec<McpServerToml>,
    skills_dirs: Vec<String>,
    permissions: Option<PermissionsToml>,
    compaction: Option<CompactionToml>,
    subagents: Option<SubagentsToml>,
    hooks: Option<HooksToml>,
    agentsmd: Option<AgentsMdToml>,
    diff: Option<DiffToml>,
    tui: Option<TuiToml>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct DiffToml {
    enabled: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct AgentsMdToml {
    files: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct HooksToml {
    post_tool_use: Option<String>,
    on_turn_end: Option<String>,
    timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct SubagentsToml {
    enabled: Option<bool>,
    /// Legacy inline `[subagents.provider]` — ADR 0015 removed it
    /// (`[subagents] model` replaces it); presence is a targeted error.
    provider: Option<toml::Value>,
    /// Child model reference, `"<provider>/<model>"` into the registry
    /// (`None` = children inherit the session role).
    model: Option<String>,
    max_children: Option<usize>,
    timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct CompactionToml {
    auto: Option<bool>,
    reserve: Option<usize>,
    /// Legacy inline `[compaction.summarizer]` — ADR 0015 removed it
    /// (`[roles] summarizer` replaces it); presence is a targeted error.
    summarizer: Option<toml::Value>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct PermissionsToml {
    policy: Option<String>,
}

impl Config {
    /// Loads config from the real HOME and real process env.
    pub fn load(
        project_dir: Option<&Path>,
        home_reader: impl Fn(&str) -> Option<String> + Clone,
    ) -> Result<Self, ConfigError> {
        Self::load_with_env(project_dir, home_reader, ProcessEnv)
    }

    /// Full loader with an injected `BURAN_API_KEY` reader (tests).
    pub fn load_with_env(
        project_dir: Option<&Path>,
        home_reader: impl Fn(&str) -> Option<String>,
        api_key_env: impl Env,
    ) -> Result<Self, ConfigError> {
        let home = home_reader("HOME");

        // Registry merge (ADR 0015): providers/models merge per-key
        // (project wins the whole entry), roles merge per-field.
        let mut providers: BTreeMap<String, ProviderToml> = BTreeMap::new();
        let mut models: BTreeMap<String, ModelCardToml> = BTreeMap::new();
        let mut roles = RolesToml::default();
        let mut mcp_servers: Vec<McpServerConfig> = Vec::new();
        let mut skills_dirs: Vec<PathBuf> = Vec::new();
        let mut permission = PermissionPolicy::Ask;
        // Compaction fields merge field-wise like the provider: global
        // sets the baseline, project overrides individual keys.
        let mut compaction = CompactionConfig::default();
        let mut compaction_auto: Option<bool> = None;
        let mut compaction_reserve: Option<usize> = None;
        let mut subagents = SubagentsConfig::default();
        let mut subagents_model: Option<String> = None;
        let mut hooks = HooksConfig::default();
        let mut agentsmd_files: Option<Vec<String>> = None;
        let mut diff_enabled = DiffConfig::default().enabled;
        let mut tui_theme: Option<String> = None;
        let home_str = home.as_deref();

        // Keep the `$HOME`-relative XDG shape on every platform: the
        // injected `home_reader` is the test seam, and a `dirs` call
        // here would ignore it (tests fixturing a fake HOME would
        // silently read the real one).
        if let Some(home) = home_str {
            let global = Path::new(home).join(".config/buran/config.toml");
            if global.is_file() {
                let file = read_config_file(&global)?;
                merge_registry(
                    &mut providers,
                    &mut models,
                    &mut roles,
                    file.providers,
                    file.models,
                    file.roles,
                );
                mcp_servers.extend(file.mcp_servers.into_iter().map(|mut s| {
                    s.source = global.clone();
                    s.into()
                }));
                skills_dirs.extend(
                    file.skills_dirs
                        .iter()
                        .map(|s| expand_skills_dir(s, home_str)),
                );
                if let Some(p) = file.permissions.and_then(|p| p.policy)
                    && let Some(policy) = PermissionPolicy::parse(&p)
                {
                    permission = policy;
                }
                if let Some(c) = &file.compaction {
                    compaction_auto = c.auto;
                    compaction_reserve = c.reserve;
                }
                if let Some(a) = &file.agentsmd
                    && a.files.is_some()
                {
                    agentsmd_files = a.files.clone();
                }
                if let Some(h) = &file.hooks {
                    if h.post_tool_use.is_some() {
                        hooks.post_tool_use = h.post_tool_use.clone();
                    }
                    if h.on_turn_end.is_some() {
                        hooks.on_turn_end = h.on_turn_end.clone();
                    }
                    if let Some(secs) = h.timeout_secs {
                        hooks.timeout_secs = secs;
                    }
                }
                if let Some(d) = &file.diff
                    && let Some(enabled) = d.enabled
                {
                    diff_enabled = enabled;
                }
                if let Some(t) = &file.tui
                    && t.theme.is_some()
                {
                    tui_theme = t.theme.clone();
                }
                if let Some(a) = &file.agentsmd
                    && a.files.is_some()
                {
                    agentsmd_files = a.files.clone();
                }
                if let Some(s) = &file.subagents {
                    if let Some(enabled) = s.enabled {
                        subagents.enabled = enabled;
                    }
                    if s.model.is_some() {
                        subagents_model = s.model.clone();
                    }
                    if let Some(max_children) = s.max_children {
                        subagents.max_children = max_children;
                    }
                    if let Some(timeout_secs) = s.timeout_secs {
                        subagents.timeout_secs = timeout_secs;
                    }
                }
            }
        }

        if let Some(project_dir) = project_dir {
            let project_config = project_dir.join("buran.config.toml");
            if project_config.is_file() {
                let file = read_config_file(&project_config)?;
                // Project registry entries override; unspecified fall back to global.
                merge_registry(
                    &mut providers,
                    &mut models,
                    &mut roles,
                    file.providers,
                    file.models,
                    file.roles,
                );
                skills_dirs.extend(
                    file.skills_dirs
                        .iter()
                        .map(|s| expand_skills_dir(s, home_str)),
                );
                if let Some(p) = file.permissions.and_then(|p| p.policy)
                    && let Some(policy) = PermissionPolicy::parse(&p)
                {
                    permission = policy;
                }
                if let Some(c) = &file.compaction {
                    if c.auto.is_some() {
                        compaction_auto = c.auto;
                    }
                    if c.reserve.is_some() {
                        compaction_reserve = c.reserve;
                    }
                }
                if let Some(a) = &file.agentsmd
                    && a.files.is_some()
                {
                    agentsmd_files = a.files.clone();
                }
                if let Some(h) = &file.hooks {
                    if h.post_tool_use.is_some() {
                        hooks.post_tool_use = h.post_tool_use.clone();
                    }
                    if h.on_turn_end.is_some() {
                        hooks.on_turn_end = h.on_turn_end.clone();
                    }
                    if let Some(secs) = h.timeout_secs {
                        hooks.timeout_secs = secs;
                    }
                }
                if let Some(d) = &file.diff
                    && let Some(enabled) = d.enabled
                {
                    diff_enabled = enabled;
                }
                if let Some(t) = &file.tui
                    && t.theme.is_some()
                {
                    tui_theme = t.theme.clone();
                }
                if let Some(a) = &file.agentsmd
                    && a.files.is_some()
                {
                    agentsmd_files = a.files.clone();
                }
                if let Some(s) = &file.subagents {
                    if let Some(enabled) = s.enabled {
                        subagents.enabled = enabled;
                    }
                    if s.model.is_some() {
                        subagents_model = s.model.clone();
                    }
                    if let Some(max_children) = s.max_children {
                        subagents.max_children = max_children;
                    }
                    if let Some(timeout_secs) = s.timeout_secs {
                        subagents.timeout_secs = timeout_secs;
                    }
                }
                // Project [[mcp_servers]] merge like lists do (README:
                // "lists concatenate") — the silent drop here meant a
                // project toml could not add an MCP server at all.
                mcp_servers.extend(file.mcp_servers.into_iter().map(|mut s| {
                    s.source = project_config.clone();
                    s.into()
                }));
            }

            let mcp_json = find_mcp_json(project_dir);
            if let Some(mcp_json) = mcp_json {
                let (servers, skipped) = read_mcp_json_with_report(&mcp_json)?;
                for SkippedMcpServer { name, reason } in skipped {
                    tracing::warn!("skipped .mcp.json server `{name}`: {reason}");
                }
                for (name, server) in servers {
                    let command = server
                        .command
                        .expect("report-filtered entries have a command");
                    // Project wins name collisions: replace, keeping first-seen order.
                    if let Some(existing) = mcp_servers.iter_mut().find(|s| s.name == name) {
                        *existing = McpServerConfig {
                            name,
                            command,
                            args: server.args,
                            env: server.env,
                            source: mcp_json.clone(),
                        };
                    } else {
                        mcp_servers.push(McpServerConfig {
                            name,
                            command,
                            args: server.args,
                            env: server.env,
                            source: mcp_json.clone(),
                        });
                    }
                }
            }
        }

        // Registry resolution (ADR 0015): every configured role resolves to
        // a full model at load time; consumers never re-resolve. The
        // session role carries the LLM loop; unset roles mean feature-off.
        let provider_config_from = |name: &str, provider: &ProviderToml| -> ProviderConfig {
            ProviderConfig {
                name: name.to_string(),
                base_url: provider.base_url.clone().unwrap_or_default(),
                model: String::new(),
                api_key: if api_key_env.get("BURAN_API_KEY").is_some() {
                    ApiKey::FromEnv("BURAN_API_KEY".into())
                } else if let Some(key) = &provider.api_key {
                    ApiKey::Explicit(key.clone())
                } else if let Some(var) = &provider.api_key_env {
                    ApiKey::FromEnv(var.clone())
                } else {
                    ApiKey::FromEnv("BURAN_API_KEY".into())
                },
                context_window: None,
            }
        };
        let resolve_role =
            |role_key: &'static str, role_ref: &str| -> Result<ResolvedModel, ConfigError> {
                resolve_role_ref(
                    role_key,
                    role_ref,
                    &providers,
                    &models,
                    provider_config_from,
                )
            };
        let resolved_session = match &roles.session {
            Some(r) => Some(resolve_role("session", r)?),
            None => None,
        };
        let resolved_title = match &roles.title {
            Some(r) => Some(resolve_role("title", r)?),
            None => None,
        };
        let resolved_summarizer = match &roles.summarizer {
            Some(r) => Some(resolve_role("summarizer", r)?),
            None => None,
        };
        let resolved_guard = match &roles.command_guard {
            Some(r) => Some(resolve_role("command_guard", r)?),
            None => None,
        };
        let resolved_subagents_model = match &subagents_model {
            Some(r) => Some(resolve_role("subagents.model", r)?),
            None => None,
        };

        let all_providers: BTreeMap<String, ProviderConfig> = providers
            .iter()
            .map(|(name, p)| (name.clone(), provider_config_from(name, p)))
            .collect();

        if let Some(auto) = compaction_auto {
            compaction.auto = auto;
        }
        if let Some(reserve) = compaction_reserve {
            compaction.reserve = reserve;
        }

        // Default skill directory: `~/.agents/skills`, the cross-harness
        // convention (same location other agents read). Explicit
        // `skills_dirs` entries in global/project config take precedence;
        // this only fills the gap when nothing was configured.
        if skills_dirs.is_empty() {
            skills_dirs.push(expand_skills_dir("~/.agents/skills", home_str));
        }
        // Project default skills dir: `<project>/.agents/skills` (ADR 0020) —
        // mirrors the global `~/.agents/skills` default. Applies even when the
        // global default filled the gap, but never duplicates an explicit
        // project entry equal to the default (lists concatenate, so dedupe by
        // resolved path after the merge).
        if let Some(project_dir) = project_dir {
            let project_skills = project_dir.join(".agents/skills");
            if !skills_dirs.contains(&project_skills) {
                skills_dirs.push(project_skills);
            }
        }

        subagents.model = resolved_subagents_model;

        Ok(Self {
            provider: resolved_session.as_ref().map(|m| ProviderConfig {
                name: format!("{}/{}", m.provider, m.model),
                base_url: m.base_url.clone(),
                model: m.model.clone(),
                api_key: m.api_key.clone(),
                context_window: m.context_window,
            }),
            providers: all_providers,
            roles: RolesConfig {
                session: resolved_session,
                title: resolved_title,
                summarizer: resolved_summarizer,
                command_guard: resolved_guard,
            },
            mcp_servers,
            skills_dirs,
            permission,
            permission_timeout: std::time::Duration::from_secs(120),
            sessions_dir: None,
            compaction,
            subagents,
            subagent_parent: None,
            hooks,
            diff: DiffConfig {
                enabled: diff_enabled,
            },
            tui: TuiConfig { theme: tui_theme },
            agentsmd: AgentsMdConfig {
                files: agentsmd_files.unwrap_or_else(|| {
                    buran_default_names()
                        .iter()
                        .map(|s| s.to_string())
                        .collect()
                }),
            },
        })
    }
}

/// Merges one file's registry tables into the accumulator (ADR 0015 /
/// ADR 0003): providers and models merge per-key — the project entry
/// replaces the global one wholesale; roles merge per-field — a project
/// `Some` overrides, `None` keeps the global value.
fn merge_registry(
    providers: &mut BTreeMap<String, ProviderToml>,
    models: &mut BTreeMap<String, ModelCardToml>,
    roles: &mut RolesToml,
    file_providers: Option<BTreeMap<String, ProviderToml>>,
    file_models: Option<BTreeMap<String, ModelCardToml>>,
    file_roles: Option<RolesToml>,
) {
    for (name, p) in file_providers.into_iter().flatten() {
        providers.insert(name, p);
    }
    for (name, m) in file_models.into_iter().flatten() {
        models.insert(name, m);
    }
    if let Some(r) = file_roles {
        if r.session.is_some() {
            roles.session = r.session;
        }
        if r.title.is_some() {
            roles.title = r.title;
        }
        if r.summarizer.is_some() {
            roles.summarizer = r.summarizer;
        }
        if r.command_guard.is_some() {
            roles.command_guard = r.command_guard;
        }
    }
}

/// Resolves one `[roles]` reference `"<provider>/<model>"` into a full
/// model: the provider must exist (loud startup error naming the role —
/// a typo must not wait for the first LLM call), the model card is
/// optional (it only adds parameters).
fn resolve_role_ref(
    role_key: &str,
    role_ref: &str,
    providers: &BTreeMap<String, ProviderToml>,
    models: &BTreeMap<String, ModelCardToml>,
    provider_config_from: impl Fn(&str, &ProviderToml) -> ProviderConfig,
) -> Result<ResolvedModel, ConfigError> {
    let (provider_name, model_name) =
        role_ref.split_once('/').ok_or_else(|| ConfigError::Parse {
            path: PathBuf::from("<config>"),
            source: format!("roles.{role_key}: `{role_ref}` is not `<provider>/<model>`").into(),
        })?;
    let provider = providers.get(provider_name).ok_or_else(|| ConfigError::Parse {
        path: PathBuf::from("<config>"),
        source: format!(
            "roles.{role_key}: provider `{provider_name}` not found in [providers] — fix the reference or add the provider"
        )
        .into(),
    })?;
    let base = provider_config_from(provider_name, provider);
    let card = models.get(role_ref);
    Ok(ResolvedModel {
        provider: provider_name.to_string(),
        model: model_name.to_string(),
        base_url: base.base_url,
        api_key: base.api_key,
        context_window: card
            .and_then(|c| c.context.as_deref())
            .and_then(parse_context),
        params: crate::llm::RequestParams {
            temperature: card.and_then(|c| c.temperature),
            max_tokens: card.and_then(|c| c.max_tokens),
            top_p: card.and_then(|c| c.top_p),
        },
    })
}

/// Expands a configured skills directory: `$VAR`/`${VAR}` via shellexpand
/// (real process env), then a leading `~` against the *loaded* HOME (the
/// `home_reader`, not `dirs::home_dir` — the loader's HOME is injectable
/// for tests). Unresolvable variables are left as-is: a wrong path just
/// scans nothing, it never fails config loading.
fn expand_skills_dir(raw: &str, home: Option<&str>) -> PathBuf {
    let expanded = shellexpand::env(raw)
        .map(|cow| cow.into_owned())
        .unwrap_or_else(|_| raw.to_string());
    if expanded == "~" {
        return home
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = expanded.strip_prefix("~/")
        && let Some(home) = home
    {
        return Path::new(home).join(rest);
    }
    PathBuf::from(expanded)
}

fn read_config_file(path: &Path) -> Result<ConfigFile, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    parse_config_str(&text).map_err(|mut e| {
        if let ConfigError::Parse { path: p, .. } = &mut e {
            *p = path.to_path_buf();
        }
        e
    })
}

/// Parses a config file's text, rejecting ADR 0015's removed legacy
/// sections with the targeted migration error (manual migration — the
/// old shapes must not parse).
fn parse_config_str(text: &str) -> Result<ConfigFile, ConfigError> {
    let file: ConfigFile = toml::from_str(text).map_err(|source| ConfigError::Parse {
        path: PathBuf::from("<config>"),
        source: Box::new(source),
    })?;
    if file.provider.is_some() {
        return Err(legacy_key_error("[provider]"));
    }
    if file
        .compaction
        .as_ref()
        .is_some_and(|c| c.summarizer.is_some())
    {
        return Err(legacy_key_error("[compaction.summarizer]"));
    }
    if file
        .subagents
        .as_ref()
        .is_some_and(|s| s.provider.is_some())
    {
        return Err(legacy_key_error("[subagents.provider]"));
    }
    Ok(file)
}

// ---------------------------------------------------------------------------
// `.mcp.json` tolerant parsing (fix: mixed-transport files failed wholesale)
// ---------------------------------------------------------------------------
/// Locate the `.mcp.json` for a project: walk from `project_dir` up to the
/// filesystem root and return the NEAREST `.mcp.json` (Claude Code's rule).
/// Rationale: a workspace often keeps one shared `.mcp.json` above the repo
/// (dogfood: `/mnt/devenv/workspace/.mcp.json` serves several repos), while
/// a repo's own `.mcp.json` must win over any ancestor's — hence nearest.
fn find_mcp_json(project_dir: &Path) -> Option<PathBuf> {
    project_dir
        .ancestors()
        .map(|dir| dir.join(".mcp.json"))
        .find(|path| path.is_file())
}

// Real-world `.mcp.json` files (Claude Code, Gemini CLI, VS Code) routinely
// mix transport types: `"type": "http"|"sse"` entries carry `url` and no
// `command`. Deserializing `command` as required made ONE remote entry
// poison the whole file — every healthy stdio server in it was lost
// (dogfood finding: /mnt/devenv/workspace/.mcp.json with 6 http entries
// failed to load its 3 stdio servers). v1 buran speaks stdio only, so the
// fix is: `command` optional at parse, non-stdio entries skipped with a
// warning, not an error.

/// A parsed-but-unusable `.mcp.json` entry: reported to the user, never
/// silently dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedMcpServer {
    pub name: String,
    pub reason: String,
}

/// Which `.mcp.json` entries buran can actually use (v1: stdio only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpJsonTransport {
    Stdio,
    Remote,
}

fn classify_mcp_json_entry(value: &serde_json::Value) -> (McpJsonTransport, String) {
    let command_present = value.get("command").is_some();
    let url_present = value.get("url").is_some();
    match value.get("type").and_then(|t| t.as_str()) {
        // Explicit types are trusted, but a stdio entry without a command
        // is still unusable.
        Some("http" | "sse" | "streamable-http") => (
            McpJsonTransport::Remote,
            "remote transport (http/sse) — not supported in v1 (stdio only)".into(),
        ),
        Some("stdio") | None if command_present => (McpJsonTransport::Stdio, String::new()),
        _ if url_present => (
            McpJsonTransport::Remote,
            "remote transport (url, no command) — not supported in v1 (stdio only)".into(),
        ),
        _ => (
            McpJsonTransport::Remote,
            "no `command` field — cannot spawn".into(),
        ),
    }
}

/// Loads a `.mcp.json`, keeping only usable stdio entries. Remote entries
/// are reported via the returned skip list so callers (doctor, mcp list)
/// can surface them; the merge into `mcp_servers` stays name-collision
/// aware exactly as before.
fn read_mcp_json_with_report(
    path: &Path,
) -> Result<(BTreeMap<String, McpJsonServer>, Vec<SkippedMcpServer>), ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let doc: serde_json::Value =
        serde_json::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source: Box::new(source),
        })?;
    let raw: BTreeMap<String, serde_json::Value> = match doc.get("mcpServers") {
        None | Some(serde_json::Value::Null) => BTreeMap::new(),
        Some(serde_json::Value::Object(map)) => {
            map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        }
        Some(_) => {
            return Err(ConfigError::Parse {
                path: path.to_path_buf(),
                source: "`mcpServers` must be an object".into(),
            });
        }
    };

    let mut servers = BTreeMap::new();
    let mut skipped = Vec::new();
    for (name, value) in raw {
        // A usable v1 entry must name a command to spawn; anything else is
        // reported via the skip list (classified by the same rules as remote
        // entries) instead of failing the whole file.
        if value.get("command").and_then(|c| c.as_str()).is_none() {
            let (_, reason) = classify_mcp_json_entry(&value);
            skipped.push(SkippedMcpServer {
                name: name.clone(),
                reason,
            });
            continue;
        }
        let server: McpJsonServer =
            serde_json::from_value(value).map_err(|source| ConfigError::Parse {
                path: path.to_path_buf(),
                source: format!("server `{name}`: {source}").into(),
            })?;
        servers.insert(name, server);
    }
    Ok((servers, skipped))
}

#[cfg(test)]
mod mcp_json_tests {
    use super::*;

    #[test]
    fn http_entries_are_skipped_stdio_entries_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        std::fs::write(
            &path,
            r#"{
  "mcpServers": {
    "gitlab.com": { "type": "http", "url": "https://gitlab.com/api/v4/mcp" },
    "gitlab_glab": { "type": "stdio", "command": "glab", "args": ["mcp", "serve"] },
    "context7": { "type": "http", "url": "https://mcp.context7.com/mcp", "headers": {"X": "y"} },
    "playwright": { "command": "npx", "args": ["@playwright/mcp@latest"], "env": {} }
  }
}"#,
        )
        .unwrap();
        let (servers, skipped) = read_mcp_json_with_report(&path).unwrap();
        let names: Vec<&str> = servers.keys().map(String::as_str).collect();
        assert_eq!(names, ["gitlab_glab", "playwright"]);
        assert_eq!(
            {
                let mut names = skipped.iter().map(|s| s.name.as_str()).collect::<Vec<_>>();
                names.sort_unstable();
                names
            },
            ["context7", "gitlab.com"],
            "remote entries are skipped, not fatal"
        );
    }

    #[test]
    fn find_mcp_json_walks_up_nearest_wins() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let repo = workspace.join("repo").join("crate");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(workspace.join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        // No repo-level file: the ancestor's is found.
        assert_eq!(find_mcp_json(&repo), Some(workspace.join(".mcp.json")));
        // A repo-level file wins over the ancestor's (nearest).
        std::fs::write(repo.join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        assert_eq!(find_mcp_json(&repo), Some(repo.join(".mcp.json")));
        // Nothing anywhere: None, no error.
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert_eq!(find_mcp_json(&empty), None);
    }

    #[test]
    fn url_without_command_is_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers": {"mdn": {"url": "https://mcp.mdn.mozilla.net/"}, "fs": {"command": "act"}}}"#,
        )
        .unwrap();
        let (servers, skipped) = read_mcp_json_with_report(&path).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(skipped[0].name, "mdn");
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    #[test]
    fn registry_parses_full_shape() {
        let cfg: ConfigFile = toml::from_str(
            r#"
[providers.a]
base_url = "https://a.example/v1"
api_key_env = "A_KEY"

[providers.b]
base_url = "https://b.example/v1"
api_key = "sk-b"

[models."a/x"]
context = "128k"

[models."b/y"]
context = "1m"
temperature = 0.2
max_tokens = 8192
top_p = 0.9

[roles]
session = "a/x"
title = "a/x"
summarizer = "b/y"
command_guard = "a/x"
"#,
        )
        .unwrap();
        let providers = cfg.providers.unwrap();
        assert_eq!(providers.len(), 2);
        assert_eq!(
            providers["a"].base_url.as_deref(),
            Some("https://a.example/v1")
        );
        let models = cfg.models.unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models["a/x"].context.as_deref(), Some("128k"));
        assert_eq!(models["b/y"].temperature, Some(0.2));
        let roles = cfg.roles.unwrap();
        assert_eq!(roles.session.as_deref(), Some("a/x"));
        assert_eq!(roles.summarizer.as_deref(), Some("b/y"));
        assert_eq!(roles.command_guard.as_deref(), Some("a/x"));
    }

    #[test]
    fn parse_context_units() {
        assert_eq!(parse_context("128k"), Some(131_072));
        assert_eq!(parse_context("1m"), Some(1_048_576));
        assert_eq!(parse_context("200000"), Some(200_000));
        assert_eq!(parse_context("abc"), None);
        assert_eq!(parse_context(""), None);
    }

    #[test]
    fn model_card_unknown_key_is_parse_error() {
        let err = toml::from_str::<ConfigFile>(
            r#"
[providers.a]
base_url = "https://a"
[models."a/x"]
foo = 1
"#,
        );
        assert!(err.is_err(), "unknown card key must fail parsing");
    }

    #[test]
    fn legacy_provider_key_is_targeted_error() {
        let err = parse_config_str(
            r#"
[provider]
base_url = "https://x"
model = "m"
"#,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ADR 0015"), "{msg}");
        assert!(msg.contains("Migrating to the registry"), "{msg}");
    }

    #[test]
    fn legacy_inline_summarizer_is_targeted_error() {
        let err = parse_config_str(
            r#"
[providers.a]
base_url = "https://a"
[roles]
session = "a/x"
[compaction.summarizer]
base_url = "https://a"
model = "m"
api_key_env = "K"
"#,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ADR 0015"), "{msg}");
    }

    #[test]
    fn legacy_subagents_provider_is_targeted_error() {
        let err = parse_config_str(
            r#"
[subagents.provider]
base_url = "https://a"
model = "m"
api_key_env = "K"
"#,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ADR 0015"), "{msg}");
    }
}

#[cfg(test)]
mod tui_tests {
    use super::*;

    #[test]
    fn tui_theme_parses_from_config() {
        let cfg: ConfigFile = toml::from_str("[tui]\ntheme = \"catppuccin\"").unwrap();
        assert_eq!(cfg.tui.unwrap().theme.as_deref(), Some("catppuccin"));
    }

    #[test]
    fn tui_theme_defaults_to_none() {
        let cfg: ConfigFile = toml::from_str("").unwrap();
        assert!(cfg.tui.is_none() || cfg.tui.unwrap().theme.is_none());
    }
}
