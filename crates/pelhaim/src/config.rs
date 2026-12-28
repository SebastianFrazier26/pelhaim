use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use chrono::FixedOffset;
use pelhaim_core::engine::{EngineConfig, LaunchEngineCfg, ProjectCfg, ProjectLaunch};
use pelhaim_core::{DISPATCH_SLUG, is_valid_slug, sanitize_line};
use serde::{Deserialize, Deserializer};

use crate::env::{Env, expand_tilde};

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Observe,
    Launch,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DurationStr(pub Duration);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct OptDuration(pub Option<Duration>);

impl<'de> Deserialize<'de> for DurationStr {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        match parse_duration(&s).map_err(serde::de::Error::custom)? {
            Some(v) => Ok(Self(v)),
            None => Err(serde::de::Error::custom("\"off\" is not allowed here")),
        }
    }
}

impl<'de> Deserialize<'de> for OptDuration {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        parse_duration(&s)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, PartialEq, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub mode: Vec<Mode>,
    pub observe: ObserveCfg,
    pub project: Vec<ProjectEntry>,
    pub dispatch: DispatchCfg,
    pub keep_awake: KeepAwakeCfg,
    pub remote: RemoteCfg,
    pub decision_log: DecisionLogCfg,
    pub board: BoardCfg,
    pub launch: LaunchCfg,
    pub approval: ApprovalCfg,
    pub project_overrides: BTreeMap<String, ProjectOverride>,
    pub git: GitCfg,
    pub notify: NotifyCfg,
    pub review: ReviewCfg,
    pub conversations: ConversationsCfg,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: vec![Mode::Observe, Mode::Launch],
            observe: ObserveCfg::default(),
            project: Vec::new(),
            dispatch: DispatchCfg::default(),
            keep_awake: KeepAwakeCfg::default(),
            remote: RemoteCfg::default(),
            decision_log: DecisionLogCfg::default(),
            board: BoardCfg::default(),
            launch: LaunchCfg::default(),
            approval: ApprovalCfg::default(),
            project_overrides: BTreeMap::new(),
            git: GitCfg::default(),
            notify: NotifyCfg::default(),
            review: ReviewCfg::default(),
            conversations: ConversationsCfg::default(),
        }
    }
}

#[derive(Clone, PartialEq, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ProjectEntry {
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub order: i32,
    #[serde(default)]
    pub log_section: Option<String>,
    /// The line's base colour: a palette name (`teal`) or `#RRGGBB`. Unset, the slug's
    /// hash picks one.
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default = "default_base_branch")]
    pub base_branch: String,
    #[serde(default)]
    pub check: Option<Vec<String>>,
    #[serde(default)]
    pub check_env: Vec<String>,
    #[serde(default)]
    pub park_when_blocked: bool,
}

fn default_base_branch() -> String {
    "main".to_string()
}

#[derive(Clone, PartialEq, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct LaunchCfg {
    pub claude_bin: String,
    pub codex_bin: String,
    pub max_concurrent: u32,
    pub max_check_attempts: u32,
    pub check_timeout: DurationStr,
    /// A planner still running after this is killed and its request fails.
    pub planner_timeout: DurationStr,
    pub max_budget_usd: Option<f64>,
    pub takeover_terminal: Vec<String>,
}

impl Default for LaunchCfg {
    fn default() -> Self {
        Self {
            claude_bin: "claude".to_string(),
            codex_bin: "codex".to_string(),
            max_concurrent: 4,
            max_check_attempts: 3,
            check_timeout: DurationStr(Duration::from_secs(20 * 60)),
            planner_timeout: DurationStr(Duration::from_secs(10 * 60)),
            max_budget_usd: None,
            takeover_terminal: ["open", "-a", "Terminal"].map(String::from).to_vec(),
        }
    }
}

#[derive(Clone, PartialEq, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct GitCfg {
    pub branch_prefix: String,
    pub worktree_root: Option<String>,
    pub remove_worktrees: bool,
}

impl Default for GitCfg {
    fn default() -> Self {
        Self {
            branch_prefix: "pelhaim/".to_string(),
            worktree_root: None,
            remove_worktrees: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    Allow,
    Ask,
    Deny,
}

impl Rule {
    pub const ALL: [Rule; 3] = [Rule::Allow, Rule::Ask, Rule::Deny];

    pub fn looser_than(self, other: Rule) -> bool {
        self.strictness() < other.strictness()
    }

    fn strictness(self) -> u8 {
        match self {
            Rule::Allow => 0,
            Rule::Ask => 1,
            Rule::Deny => 2,
        }
    }
}

/// §10.1 risk classes. Auto mode is the default: in-worktree work is allowed,
/// everything that reaches past the worktree asks.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct ApprovalCfg {
    pub read_only: Rule,
    pub worktree_write: Rule,
    pub worktree_exec: Rule,
    pub git_train_branch: Rule,
    pub outside_worktree: Rule,
    pub network: Rule,
    pub secrets: Rule,
    pub destructive: Rule,
}

impl Default for ApprovalCfg {
    fn default() -> Self {
        Self {
            read_only: Rule::Allow,
            worktree_write: Rule::Allow,
            worktree_exec: Rule::Allow,
            git_train_branch: Rule::Allow,
            outside_worktree: Rule::Ask,
            network: Rule::Ask,
            secrets: Rule::Ask,
            destructive: Rule::Ask,
        }
    }
}

impl ApprovalCfg {
    pub fn classes(&self) -> [(&'static str, Rule); 8] {
        [
            ("read_only", self.read_only),
            ("worktree_write", self.worktree_write),
            ("worktree_exec", self.worktree_exec),
            ("git_train_branch", self.git_train_branch),
            ("outside_worktree", self.outside_worktree),
            ("network", self.network),
            ("secrets", self.secrets),
            ("destructive", self.destructive),
        ]
    }

    pub fn with_override(mut self, o: &ApprovalOverride) -> Self {
        let pairs = [
            (&mut self.read_only, o.read_only),
            (&mut self.worktree_write, o.worktree_write),
            (&mut self.worktree_exec, o.worktree_exec),
            (&mut self.git_train_branch, o.git_train_branch),
            (&mut self.outside_worktree, o.outside_worktree),
            (&mut self.network, o.network),
            (&mut self.secrets, o.secrets),
            (&mut self.destructive, o.destructive),
        ];
        for (slot, value) in pairs {
            if let Some(v) = value {
                *slot = v;
            }
        }
        self
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct ApprovalOverride {
    pub read_only: Option<Rule>,
    pub worktree_write: Option<Rule>,
    pub worktree_exec: Option<Rule>,
    pub git_train_branch: Option<Rule>,
    pub outside_worktree: Option<Rule>,
    pub network: Option<Rule>,
    pub secrets: Option<Rule>,
    pub destructive: Option<Rule>,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct ProjectOverride {
    pub approval: ApprovalOverride,
}

#[derive(Clone, PartialEq, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct ObserveCfg {
    pub claude_home: Option<String>,
    pub codex_home: Option<String>,
    pub active_window: DurationStr,
    pub stall_after: OptDuration,
    pub permission_after: OptDuration,
    pub result_alerts: bool,
}

impl Default for ObserveCfg {
    fn default() -> Self {
        Self {
            claude_home: None,
            codex_home: None,
            active_window: DurationStr(Duration::from_secs(48 * 3600)),
            stall_after: OptDuration(Some(Duration::from_secs(10 * 60))),
            permission_after: OptDuration(Some(Duration::from_secs(20))),
            result_alerts: false,
        }
    }
}

#[derive(Clone, PartialEq, Default, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct DispatchCfg {
    pub sessions: Vec<String>,
}

#[derive(Clone, PartialEq, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct KeepAwakeCfg {
    pub enabled: bool,
    pub include_observed: bool,
    pub keep_display_awake: bool,
}

impl Default for KeepAwakeCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            include_observed: true,
            keep_display_awake: false,
        }
    }
}

/// M3a: macOS notifications while pelhaim is in the background (`false` turns them off).
#[derive(Clone, PartialEq, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct NotifyCfg {
    pub enabled: bool,
}

impl Default for NotifyCfg {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// M3b: how much of a station's diff a review keeps (`[review] max_diff = "2MiB"`).
#[derive(Clone, PartialEq, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct ReviewCfg {
    pub max_diff: ByteSize,
}

impl Default for ReviewCfg {
    fn default() -> Self {
        Self {
            max_diff: ByteSize(2 * 1024 * 1024),
        }
    }
}

pub const KEEP_DAYS_MAX: u32 = 36_500;

/// M3c saved conversations (spec §5; answers Q3 and Q4): kept 90 days and 2 GiB at most,
/// masked by default. `save = false` stops all writing; saved files stay until retention or
/// `forget`.
#[derive(Clone, PartialEq, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct ConversationsCfg {
    pub save: bool,
    pub keep_days: u32,
    pub max_total: ByteSize,
    pub redact: bool,
}

impl Default for ConversationsCfg {
    fn default() -> Self {
        Self {
            save: true,
            keep_days: 90,
            max_total: ByteSize(2 << 30),
            redact: true,
        }
    }
}

/// `<int>B`, `<int>KiB`, `<int>MiB` or `<int>GiB`, above zero.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ByteSize(pub usize);

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        parse_size(&s).map(Self).map_err(serde::de::Error::custom)
    }
}

pub fn parse_size(s: &str) -> Result<usize, String> {
    let bad = || format!("invalid size {s:?}: expected <int>B, <int>KiB, <int>MiB or <int>GiB");
    let split = s.find(|c: char| !c.is_ascii_digit()).ok_or_else(bad)?;
    let (num, unit) = s.split_at(split);
    if num.is_empty() {
        return Err(bad());
    }
    let n: usize = num.parse().map_err(|_| bad())?;
    let scale: usize = match unit {
        "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        _ => return Err(bad()),
    };
    let bytes = n.checked_mul(scale).ok_or_else(bad)?;
    if bytes == 0 {
        return Err(format!("size {s:?} must be above zero"));
    }
    Ok(bytes)
}

#[derive(Clone, PartialEq, Default, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct RemoteCfg {
    pub enabled: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum LogWrite {
    OnClick,
    Off,
}

#[derive(Clone, PartialEq, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct DecisionLogCfg {
    pub path: String,
    pub write: LogWrite,
}

impl Default for DecisionLogCfg {
    fn default() -> Self {
        Self {
            path: "~/Developer/DECISION-LOG.md".to_string(),
            write: LogWrite::OnClick,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Palette {
    Matte,
    Film,
    HighContrast,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Motion {
    Full,
    Reduced,
}

#[derive(Clone, PartialEq, Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct BoardCfg {
    pub palette: Palette,
    pub motion: Motion,
    pub float_alert_lines: bool,
    /// Stations shown per track; older ones fold into "+N earlier" (§7.10).
    pub max_stations: usize,
    /// §7.7 (2026-11-24): place untagged sessions by their cwd's repository,
    /// and draw lines for repositories and tags not in `[[project]]`.
    pub auto_projects: bool,
}

impl Default for BoardCfg {
    fn default() -> Self {
        Self {
            palette: Palette::Matte,
            motion: Motion::Full,
            float_alert_lines: true,
            max_stations: 5,
            auto_projects: true,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Loaded {
    pub config: Config,
    pub source: Option<PathBuf>,
}

#[derive(Debug)]
pub enum ConfigError {
    NotFound {
        path: PathBuf,
    },
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    Parse {
        path: PathBuf,
        message: String,
    },
    Invalid {
        key: String,
        message: String,
    },
    Duration {
        value: String,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { path } => write!(f, "config file {} does not exist", path.display()),
            Self::Read { path, source } => write!(f, "cannot read {}: {source}", path.display()),
            Self::Parse { path, message } => write!(f, "{}: {message}", path.display()),
            Self::Invalid { key, message } => write!(f, "{key}: {message}"),
            Self::Duration { value } => write!(
                f,
                "invalid duration {value:?}: expected <int>s, <int>m, <int>h or \"off\""
            ),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            _ => None,
        }
    }
}

pub fn parse_duration(s: &str) -> Result<Option<Duration>, ConfigError> {
    if s == "off" {
        return Ok(None);
    }
    let bad = || ConfigError::Duration {
        value: s.to_string(),
    };
    let Some((i, _)) = s.char_indices().next_back() else {
        return Err(bad());
    };
    let (num, unit) = s.split_at(i);
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let n: u64 = num.parse().map_err(|_| bad())?;
    let scale = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return Err(bad()),
    };
    n.checked_mul(scale)
        .map(|secs| Some(Duration::from_secs(secs)))
        .ok_or_else(bad)
}

const MAX_STATIONS_LIMIT: usize = 20;

const LATER_SECTIONS: [&str; 1] = ["direct"];

pub fn load(explicit: Option<&Path>, env: &dyn Env) -> Result<Loaded, ConfigError> {
    let (path, must_exist) = match (explicit, env.var("PELHAIM_CONFIG")) {
        (Some(p), _) => (p.to_path_buf(), true),
        (None, Some(p)) => (expand_tilde(&p, env), true),
        (None, None) => (env.home().join(".config/pelhaim/config.toml"), false),
    };
    let (config, source) = match std::fs::read_to_string(&path) {
        Ok(text) => (parse(&text, &path)?, Some(path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if must_exist {
                return Err(ConfigError::NotFound { path });
            }
            (Config::default(), None)
        }
        Err(source) => return Err(ConfigError::Read { path, source }),
    };
    config.validate(env)?;
    Ok(Loaded { config, source })
}

/// Milestone checks run on the raw table first: once serde sees `[launch]` or
/// `write = "auto"`, `deny_unknown_fields` only produces a generic error.
fn parse(text: &str, path: &Path) -> Result<Config, ConfigError> {
    let parse_err = |e: toml::de::Error| ConfigError::Parse {
        path: path.to_path_buf(),
        message: e.to_string(),
    };
    let raw: toml::Table = toml::from_str(text).map_err(parse_err)?;
    for section in LATER_SECTIONS {
        if raw.contains_key(section) {
            return Err(invalid(
                section,
                format!("section [{section}] is not supported until M4"),
            ));
        }
    }
    if let Some(modes) = raw.get("mode").and_then(toml::Value::as_array) {
        for m in modes {
            if m.as_str() == Some("direct") {
                return Err(invalid("mode", format!("{m} is not available until M4")));
            }
        }
    }
    let write = raw
        .get("decision_log")
        .and_then(|d| d.get("write"))
        .and_then(toml::Value::as_str);
    if write == Some("auto") {
        return Err(invalid(
            "decision_log.write",
            "auto export is not available while two writers exist (spec §7.6)",
        ));
    }
    toml::from_str(text).map_err(parse_err)
}

fn invalid(key: &str, message: impl Into<String>) -> ConfigError {
    ConfigError::Invalid {
        key: key.to_string(),
        message: message.into(),
    }
}

impl Config {
    fn validate(&self, env: &dyn Env) -> Result<(), ConfigError> {
        let mut seen = std::collections::HashSet::new();
        for (i, p) in self.project.iter().enumerate() {
            let key = format!("project[{i}].slug");
            if !is_valid_slug(&p.slug) {
                return Err(invalid(
                    &key,
                    format!("{:?} must match ^[a-z0-9-]+$", p.slug),
                ));
            }
            if p.slug == DISPATCH_SLUG {
                return Err(invalid(
                    &key,
                    format!("{DISPATCH_SLUG:?} is reserved for the DISPATCH line"),
                ));
            }
            if !seen.insert(p.slug.as_str()) {
                return Err(invalid(&key, format!("duplicate slug {:?}", p.slug)));
            }
            if let Some(c) = &p.color
                && pelhaim_board::parse_line_color(c).is_none()
            {
                return Err(invalid(
                    &format!("project[{i}].color"),
                    format!(
                        "{c:?} must be #RRGGBB or one of {}",
                        pelhaim_board::palette::LINE_COLOR_NAMES.join(", ")
                    ),
                ));
            }
            // The decision-log writer matches headings on the raw key but writes a new
            // heading sanitised, so a key sanitising changes would never match its own
            // section and every export would append another one.
            let keys = [
                ("name", Some(&p.name)),
                ("log_section", p.log_section.as_ref()),
            ];
            for (field, value) in keys {
                if let Some(v) = value
                    && (v.is_empty() || sanitize_line(v) != *v)
                {
                    return Err(invalid(
                        &format!("project[{i}].{field}"),
                        format!(
                            "{v:?} must be non-empty, with no control characters, \
                             no leading or trailing spaces and no double spaces"
                        ),
                    ));
                }
            }
        }
        for (i, p) in self.project.iter().enumerate() {
            self.validate_launch_fields(i, p)?;
        }
        for slug in self.project_overrides.keys() {
            if !self.project.iter().any(|p| &p.slug == slug) {
                return Err(invalid(
                    &format!("project_overrides.{slug}"),
                    "names no configured [[project]]",
                ));
            }
        }
        let l = &self.launch;
        for (key, v) in [
            ("launch.max_concurrent", l.max_concurrent),
            ("launch.max_check_attempts", l.max_check_attempts),
        ] {
            if v < 1 {
                return Err(invalid(key, "must be at least 1"));
            }
        }
        if l.takeover_terminal.is_empty() || l.takeover_terminal[0].is_empty() {
            return Err(invalid(
                "launch.takeover_terminal",
                "must be a non-empty argv",
            ));
        }
        if let Some(b) = l.max_budget_usd
            && !(b.is_finite() && b > 0.0)
        {
            return Err(invalid(
                "launch.max_budget_usd",
                "must be a positive number",
            ));
        }
        if self.conversations.keep_days < 1 {
            return Err(invalid(
                "conversations.keep_days",
                "must be at least 1 (to stop saving, set save = false)",
            ));
        }
        // Past this the retention cutoff overflows `chrono::Duration` and panics.
        if self.conversations.keep_days > KEEP_DAYS_MAX {
            return Err(invalid(
                "conversations.keep_days",
                "must be at most 36500 (100 years)",
            ));
        }
        if !is_branch_prefix(&self.git.branch_prefix) {
            return Err(invalid(
                "git.branch_prefix",
                format!("{:?} must match ^[a-z0-9-]+/$", self.git.branch_prefix),
            ));
        }
        if !(1..=MAX_STATIONS_LIMIT).contains(&self.board.max_stations) {
            return Err(invalid(
                "board.max_stations",
                format!("must be between 1 and {MAX_STATIONS_LIMIT}"),
            ));
        }
        let homes = [self.claude_home(env), self.codex_home(env)];
        let checks = [
            ("decision_log.path", self.decision_log_path(env)),
            ("PELHAIM_DATA_DIR", Self::data_dir(env)),
            ("git.worktree_root", self.worktree_root(env)),
        ];
        for (key, path) in checks {
            for home in &homes {
                if is_inside(&path, home) {
                    return Err(invalid(
                        key,
                        format!(
                            "{} is inside agent home {}, which pelhaim never writes to",
                            path.display(),
                            home.display()
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_launch_fields(&self, i: usize, p: &ProjectEntry) -> Result<(), ConfigError> {
        let b = &p.base_branch;
        if b.is_empty() || b.chars().any(char::is_whitespace) || b.contains("..") {
            return Err(invalid(
                &format!("project[{i}].base_branch"),
                format!("{b:?} must be non-empty, with no whitespace and no \"..\""),
            ));
        }
        if let Some(argv) = &p.check
            && argv.first().is_none_or(String::is_empty)
        {
            return Err(invalid(
                &format!("project[{i}].check"),
                "must be a non-empty argv",
            ));
        }
        for name in &p.check_env {
            if !is_env_name(name) {
                return Err(invalid(
                    &format!("project[{i}].check_env"),
                    format!("{name:?} must match ^[A-Za-z_][A-Za-z0-9_]*$"),
                ));
            }
        }
        Ok(())
    }

    pub fn launch_enabled(&self) -> bool {
        self.mode.contains(&Mode::Launch)
    }

    pub fn launch_project(&self, slug: &str) -> Result<&ProjectEntry, ConfigError> {
        let key = "launch";
        let Some(p) = self.project.iter().find(|p| p.slug == slug) else {
            return Err(invalid(
                key,
                format!(
                    "project {slug} has no [[project]] entry: auto-created lines can't launch; \
                     add one with path"
                ),
            ));
        };
        if p.path.is_none() {
            return Err(invalid(
                key,
                format!("project {slug} has no path: launch needs the repository; add its path"),
            ));
        }
        Ok(p)
    }

    pub fn worktree_root(&self, env: &dyn Env) -> PathBuf {
        match &self.git.worktree_root {
            Some(r) => expand_tilde(r, env),
            None => Self::data_dir(env).join("worktrees"),
        }
    }

    pub fn engine_config(&self, local_offset: FixedOffset, env: &dyn Env) -> EngineConfig {
        EngineConfig {
            projects: self
                .project
                .iter()
                .map(|p| ProjectCfg {
                    slug: p.slug.clone(),
                    name: p.name.clone(),
                    order: p.order,
                    path: p.path.as_deref().map(|d| project_path(d, env)),
                    color: p.color.clone(),
                })
                .collect(),
            dispatch_sessions: self.dispatch.sessions.clone(),
            permission_after: self.observe.permission_after.0,
            stall_after: self.observe.stall_after.0,
            result_alerts: self.observe.result_alerts,
            float_alert_lines: self.board.float_alert_lines,
            keep_awake_enabled: self.keep_awake.enabled,
            include_observed: self.keep_awake.include_observed,
            remote_enabled: self.remote.enabled,
            decision_log_write: self.decision_log.write == LogWrite::OnClick,
            local_offset,
            max_stations: self.board.max_stations,
            auto_projects: self.board.auto_projects,
            launch: None,
        }
    }

    /// `EngineConfig.launch`: `None` unless launch mode is on. Only configured projects
    /// with a `path` can plan or launch (owner D).
    pub fn launch_engine_config(&self) -> Option<LaunchEngineCfg> {
        if !self.launch_enabled() {
            return None;
        }
        let projects = self
            .project
            .iter()
            .filter(|p| p.path.is_some())
            .map(|p| {
                let launch = ProjectLaunch {
                    base_branch: p.base_branch.clone(),
                    default_check: p.check.clone(),
                    park_when_blocked: p.park_when_blocked,
                    policy_loosened: crate::policy::resolve(self, &p.slug)
                        .loosened
                        .iter()
                        .map(|c| c.to_string())
                        .collect(),
                };
                (p.slug.clone(), launch)
            })
            .collect();
        Some(LaunchEngineCfg {
            max_concurrent: self.launch.max_concurrent,
            max_check_attempts: self.launch.max_check_attempts,
            branch_prefix: self.git.branch_prefix.clone(),
            remove_worktrees: self.git.remove_worktrees,
            projects,
        })
    }

    pub fn claude_home(&self, env: &dyn Env) -> PathBuf {
        home_dir(
            &self.observe.claude_home,
            "CLAUDE_CONFIG_DIR",
            ".claude",
            env,
        )
    }

    pub fn codex_home(&self, env: &dyn Env) -> PathBuf {
        home_dir(&self.observe.codex_home, "CODEX_HOME", ".codex", env)
    }

    pub fn data_dir(env: &dyn Env) -> PathBuf {
        match env.var("PELHAIM_DATA_DIR") {
            Some(d) => expand_tilde(&d, env),
            None => env.home().join(".local/share/pelhaim"),
        }
    }

    pub fn decision_log_path(&self, env: &dyn Env) -> PathBuf {
        expand_tilde(&self.decision_log.path, env)
    }
}

fn home_dir(configured: &Option<String>, var: &str, default: &str, env: &dyn Env) -> PathBuf {
    match configured.clone().or_else(|| env.var(var)) {
        Some(p) => expand_tilde(&p, env),
        None => env.home().join(default),
    }
}

fn is_branch_prefix(s: &str) -> bool {
    s.strip_suffix('/').is_some_and(|stem| {
        !stem.is_empty()
            && stem
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

fn is_env_name(s: &str) -> bool {
    let mut b = s.bytes();
    b.next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// Canonical where it exists, so it compares equal to the canonical repository
/// root the observer reports for a session's cwd.
fn project_path(p: &str, env: &dyn Env) -> PathBuf {
    let p = expand_tilde(p, env);
    canonical_prefix(&p).unwrap_or_else(|| normalize(&p))
}

/// Compares lexically normalised paths, and canonical ones too when both exist,
/// so `..` segments and symlinks cannot smuggle a write path into an agent home.
pub(crate) fn is_inside(path: &Path, home: &Path) -> bool {
    if normalize(path).starts_with(normalize(home)) {
        return true;
    }
    match (canonical_prefix(path), home.canonicalize()) {
        (Some(p), Ok(h)) => p.starts_with(h),
        _ => false,
    }
}

/// Canonicalises the deepest existing ancestor and re-appends the rest, since
/// the data dir or log file may not exist yet.
fn canonical_prefix(path: &Path) -> Option<PathBuf> {
    let path = normalize(path);
    let mut rest = Vec::new();
    let mut cur = path.as_path();
    loop {
        if let Ok(c) = cur.canonicalize() {
            return Some(rest.iter().rev().fold(c, |acc, part| acc.join(part)));
        }
        rest.push(cur.file_name()?.to_os_string());
        cur = cur.parent()?;
    }
}

fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MapEnv;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/config")
            .join(name)
    }

    fn load_str(toml: &str, env: MapEnv) -> Result<Loaded, ConfigError> {
        let dir = std::env::temp_dir().join(format!(
            "pelhaim-config-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, toml).unwrap();
        let r = load(Some(&path), &env);
        std::fs::remove_dir_all(&dir).unwrap();
        r
    }

    static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn err_text(toml: &str) -> String {
        load_str(toml, MapEnv::new("/tmp/h"))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn review_max_diff_is_a_size_string() {
        assert_eq!(Config::default().review.max_diff, ByteSize(2 << 20));
        let l = load_str("[review]\nmax_diff = \"512KiB\"\n", MapEnv::new("/tmp/h")).unwrap();
        assert_eq!(l.config.review.max_diff, ByteSize(512 << 10));
        assert_eq!(parse_size("3B"), Ok(3));
        assert_eq!(parse_size("1GiB"), Ok(1 << 30));
        for bad in [
            "",
            "2",
            "MiB",
            "2MB",
            "2 MiB",
            "-1MiB",
            "0B",
            "1.5MiB",
            "99999999999999999999GiB",
        ] {
            assert!(parse_size(bad).is_err(), "{bad:?}");
        }
        assert!(load_str("[review]\nmax_diff = 2048\n", MapEnv::new("/tmp/h")).is_err());
        assert!(load_str("[review]\nmax_lines = \"1KiB\"\n", MapEnv::new("/tmp/h")).is_err());
    }

    #[test]
    fn conversations_default_to_saved_masked_90_days_2gib() {
        let c = Config::default().conversations;
        assert!(c.save && c.redact);
        assert_eq!(c.keep_days, 90);
        assert_eq!(c.max_total, ByteSize(2 << 30));
        let l = load_str("[conversations]\nsave = false\n", MapEnv::new("/tmp/h")).unwrap();
        assert!(!l.config.conversations.save);
        let msg = err_text("[conversations]\nkeep_days = 0\n");
        assert!(msg.contains("conversations.keep_days"), "{msg}");
        let msg = err_text("[conversations]\nkeep_days = 4000000000\n");
        assert!(msg.contains("at most 36500"), "{msg}");
        assert!(
            load_str(
                "[conversations]\nkeep_days = 36500\n",
                MapEnv::new("/tmp/h")
            )
            .is_ok()
        );
    }

    #[test]
    fn notifications_are_on_by_default_and_can_be_turned_off() {
        assert!(Config::default().notify.enabled);
        let l = load_str("[notify]\nenabled = false\n", MapEnv::new("/tmp/h")).unwrap();
        assert!(!l.config.notify.enabled);
        assert!(load_str("[notify]\nshow_text = true\n", MapEnv::new("/tmp/h")).is_err());
    }

    #[test]
    fn missing_config_file_yields_defaults() {
        let env = MapEnv::new("/tmp/h");
        let l = load(None, &env).unwrap();
        assert!(l.source.is_none());
        assert!(l.config.project.is_empty());
        assert_eq!(l.config.mode, vec![Mode::Observe, Mode::Launch]);
        assert_eq!(
            l.config.observe.active_window.0,
            Duration::from_secs(48 * 3600)
        );
    }

    #[test]
    fn defaults_match_engine_config_default() {
        let utc = FixedOffset::east_opt(0).unwrap();
        assert_eq!(
            Config::default().engine_config(utc, &MapEnv::new("/tmp/h")),
            EngineConfig::default()
        );
    }

    #[test]
    fn launch_engine_config_lists_projects_with_a_path() {
        let mut c = Config::default();
        for (slug, path) in [("a", Some("/r/a")), ("b", None)] {
            c.project.push(ProjectEntry {
                slug: slug.into(),
                name: slug.into(),
                path: path.map(String::from),
                repo: None,
                order: 0,
                log_section: None,
                color: None,
                base_branch: "trunk".into(),
                check: Some(vec!["make".into(), "test".into()]),
                check_env: Vec::new(),
                park_when_blocked: true,
            });
        }
        c.approval.destructive = Rule::Allow;
        let l = c.launch_engine_config().unwrap();
        assert_eq!(l.max_concurrent, 4);
        assert_eq!(l.max_check_attempts, 3);
        assert_eq!(l.branch_prefix, "pelhaim/");
        assert_eq!(l.projects.keys().collect::<Vec<_>>(), ["a"]);
        let a = &l.projects["a"];
        assert_eq!(a.base_branch, "trunk");
        assert_eq!(a.default_check, Some(vec!["make".into(), "test".into()]));
        assert!(a.park_when_blocked);
        assert_eq!(a.policy_loosened, ["destructive"]);
        c.mode = vec![Mode::Observe];
        assert_eq!(c.launch_engine_config(), None);
    }

    #[test]
    fn empty_file_equals_defaults() {
        let l = load_str("", MapEnv::new("/tmp/h")).unwrap();
        assert_eq!(l.config, Config::default());
        assert!(l.source.is_some());
    }

    #[test]
    fn full_fixture_parses() {
        let path = fixture("full.toml");
        let l = load(Some(&path), &MapEnv::new("/tmp/h")).unwrap();
        assert_eq!(l.source.as_deref(), Some(path.as_path()));
        let c = &l.config;
        assert_eq!(c.project.len(), 7);
        let sa = &c.project[0];
        assert_eq!(sa.slug, "safeascent");
        assert_eq!(sa.name, "SafeAscent");
        assert_eq!(sa.path.as_deref(), Some("~/Developer/safeascent"));
        assert_eq!(sa.repo.as_deref(), Some("SebastianFrazier26/safeascent"));
        assert_eq!(sa.order, 1);
        assert_eq!(sa.log_section.as_deref(), Some("SafeAscent"));
        assert_eq!(c.project[6].log_section, None);
        assert_eq!(
            c.dispatch.sessions,
            vec!["11111111-2222-3333-4444-555555555555"]
        );
        assert!(!c.keep_awake.enabled);
        assert!(!c.keep_awake.include_observed);
        assert!(c.keep_awake.keep_display_awake);
        assert!(c.remote.enabled);
        assert_eq!(c.board.palette, Palette::HighContrast);
        assert_eq!(c.board.motion, Motion::Reduced);
        assert!(!c.board.float_alert_lines);
        assert_eq!(c.board.max_stations, 3);
        assert!(!c.board.auto_projects);
        assert_eq!(c.decision_log.write, LogWrite::Off);
        assert_eq!(c.observe.active_window.0, Duration::from_secs(24 * 3600));
        assert_eq!(c.observe.stall_after.0, Some(Duration::from_secs(15 * 60)));
        assert_eq!(c.observe.permission_after.0, None);
        assert!(c.observe.result_alerts);

        let env = MapEnv::new("/tmp/h");
        let e = c.engine_config(FixedOffset::east_opt(3600).unwrap(), &env);
        assert_eq!(e.projects.len(), 7);
        assert_eq!(
            e.projects[0],
            ProjectCfg {
                slug: "safeascent".into(),
                name: "SafeAscent".into(),
                order: 1,
                path: Some(project_path("~/Developer/safeascent", &env)),
                color: Some("teal".into()),
            }
        );
        assert_eq!(e.dispatch_sessions, c.dispatch.sessions);
        assert_eq!(e.permission_after, None);
        assert_eq!(e.stall_after, Some(Duration::from_secs(15 * 60)));
        assert!(e.result_alerts);
        assert!(!e.float_alert_lines);
        assert_eq!(e.max_stations, 3);
        assert!(!e.auto_projects);
        assert!(!e.keep_awake_enabled);
        assert!(!e.include_observed);
        assert!(e.remote_enabled);
        assert!(!e.decision_log_write);
        assert_eq!(e.local_offset, FixedOffset::east_opt(3600).unwrap());
    }

    #[test]
    fn max_stations_is_bounded() {
        for bad in ["0", "21"] {
            let msg = err_text(&format!("[board]\nmax_stations = {bad}\n"));
            assert!(msg.contains("board.max_stations"), "{msg}");
        }
        let l = load_str("[board]\nmax_stations = 1\n", MapEnv::new("/tmp/h")).unwrap();
        assert_eq!(l.config.board.max_stations, 1);
    }

    #[test]
    fn unknown_key_is_error() {
        let msg = err_text("[observe]\nstal_after = \"1m\"\n");
        assert!(msg.contains("stal_after"), "{msg}");
        let msg = err_text("[[project]]\nslug = \"a\"\nname = \"A\"\ncolour = \"red\"\n");
        assert!(msg.contains("colour"), "{msg}");
        let msg = err_text("palette = \"film\"\n");
        assert!(msg.contains("palette"), "{msg}");
    }

    #[test]
    fn project_color_is_a_palette_name_or_hex() {
        for bad in ["red", "#12345", "#GGGGGG"] {
            let msg = err_text(&format!(
                "[[project]]\nslug = \"a\"\nname = \"A\"\ncolor = \"{bad}\"\n"
            ));
            assert!(msg.contains("project[0].color"), "{bad}: {msg}");
        }
    }

    #[test]
    fn direct_still_rejected_until_m4() {
        let msg = err_text("[direct]\nx = 1\n");
        assert!(
            msg.contains("section [direct] is not supported until M4"),
            "{msg}"
        );
        let msg = err_text("mode = [\"observe\", \"direct\"]\n");
        assert!(msg.contains("mode"), "{msg}");
        assert!(
            msg.contains("\"direct\" is not available until M4"),
            "{msg}"
        );
        let msg = err_text("mode = [\"teleport\"]\n");
        assert!(msg.contains("teleport"), "{msg}");
        for ok in [
            "mode = [\"observe\", \"launch\"]\n",
            "mode = [\"launch\"]\n",
            "[launch]\n[approval]\n[git]\n",
        ] {
            assert!(load_str(ok, MapEnv::new("/tmp/h")).is_ok(), "{ok}");
        }
    }

    #[test]
    fn default_mode_is_observe_and_launch() {
        let c = Config::default();
        assert_eq!(c.mode, vec![Mode::Observe, Mode::Launch]);
        assert!(c.launch_enabled());
        let l = load_str("mode = [\"observe\"]\n", MapEnv::new("/tmp/h")).unwrap();
        assert!(!l.config.launch_enabled());
        assert_eq!(c.launch, LaunchCfg::default());
        assert_eq!(c.launch.max_concurrent, 4);
        assert_eq!(c.launch.max_check_attempts, 3);
        assert_eq!(c.launch.check_timeout.0, Duration::from_secs(20 * 60));
        assert_eq!(c.launch.planner_timeout.0, Duration::from_secs(10 * 60));
        assert_eq!(c.launch.takeover_terminal, ["open", "-a", "Terminal"]);
        assert_eq!(c.git.branch_prefix, "pelhaim/");
        let a = c.approval;
        for r in [
            a.read_only,
            a.worktree_write,
            a.worktree_exec,
            a.git_train_branch,
        ] {
            assert_eq!(r, Rule::Allow);
        }
        for r in [a.outside_worktree, a.network, a.secrets, a.destructive] {
            assert_eq!(r, Rule::Ask);
        }
        let l = load_str(
            "[[project]]\nslug = \"e\"\nname = \"E\"\n",
            MapEnv::new("/tmp/h"),
        )
        .unwrap();
        let p = &l.config.project[0];
        assert_eq!(p.base_branch, "main");
        assert_eq!(p.check, None);
        assert!(p.check_env.is_empty());
        assert!(!p.park_when_blocked);
    }

    #[test]
    fn m2_full_config_parses() {
        let l = load(Some(&fixture("m2_full.toml")), &MapEnv::new("/tmp/h")).unwrap();
        let c = &l.config;
        assert!(c.launch_enabled());
        let sa = &c.project[0];
        assert_eq!(sa.base_branch, "master");
        assert_eq!(
            sa.check.as_deref(),
            Some(&["cargo", "test", "--workspace"].map(String::from)[..])
        );
        assert_eq!(sa.check_env, ["DATABASE_URL", "RUST_LOG"]);
        assert!(sa.park_when_blocked);
        assert_eq!(c.project[1].base_branch, "main");
        assert_eq!(
            c.launch,
            LaunchCfg {
                claude_bin: "/opt/bin/claude".into(),
                codex_bin: "/opt/bin/codex".into(),
                max_concurrent: 2,
                max_check_attempts: 5,
                check_timeout: DurationStr(Duration::from_secs(45 * 60)),
                planner_timeout: DurationStr(Duration::from_secs(15 * 60)),
                max_budget_usd: Some(2.5),
                takeover_terminal: ["open", "-a", "iTerm", "--args"].map(String::from).to_vec(),
            }
        );
        assert_eq!(c.approval.worktree_exec, Rule::Ask);
        assert_eq!(c.approval.outside_worktree, Rule::Deny);
        assert_eq!(c.approval.network, Rule::Allow);
        let o = c.project_overrides["safeascent"].approval;
        assert_eq!(o.network, Some(Rule::Deny));
        assert_eq!(o.destructive, Some(Rule::Allow));
        assert_eq!(o.secrets, None);
        assert_eq!(
            c.git,
            GitCfg {
                branch_prefix: "trains/".into(),
                worktree_root: Some("~/wt".into()),
                remove_worktrees: true,
            }
        );
        assert_eq!(
            c.worktree_root(&MapEnv::new("/tmp/h")),
            PathBuf::from("/tmp/h/wt")
        );
    }

    #[test]
    fn override_for_unknown_project_rejected() {
        let msg = err_text("[project_overrides.ghost.approval]\nnetwork = \"deny\"\n");
        assert!(msg.contains("project_overrides.ghost"), "{msg}");
        let msg = err_text(
            "[[project]]\nslug = \"e\"\nname = \"E\"\n\
             [project_overrides.e.approval]\nnetwork = \"sometimes\"\n",
        );
        assert!(msg.contains("sometimes"), "{msg}");
        let msg = err_text(
            "[[project]]\nslug = \"e\"\nname = \"E\"\n\
             [project_overrides.e.approval]\nnetwrk = \"deny\"\n",
        );
        assert!(msg.contains("netwrk"), "{msg}");
    }

    #[test]
    fn bad_branch_prefix_rejected() {
        for bad in ["pelhaim", "Pelhaim/", "/", "a/b/", "pel haim/", ""] {
            let msg = err_text(&format!("[git]\nbranch_prefix = {bad:?}\n"));
            assert!(msg.contains("git.branch_prefix"), "{bad:?}: {msg}");
        }
        let l = load_str("[git]\nbranch_prefix = \"m2-x/\"\n", MapEnv::new("/tmp/h")).unwrap();
        assert_eq!(l.config.git.branch_prefix, "m2-x/");
    }

    #[test]
    fn launch_bounds_and_project_fields_rejected() {
        let cases = [
            ("[launch]\nmax_concurrent = 0\n", "launch.max_concurrent"),
            (
                "[launch]\nmax_check_attempts = 0\n",
                "launch.max_check_attempts",
            ),
            (
                "[launch]\ntakeover_terminal = []\n",
                "launch.takeover_terminal",
            ),
            ("[launch]\nmax_budget_usd = -1.0\n", "launch.max_budget_usd"),
            ("[launch]\ncheck_timeout = \"off\"\n", "off"),
            ("[launch]\nplanner_timeout = \"off\"\n", "off"),
            ("[launch]\nplanner_timeout = \"soon\"\n", "soon"),
        ];
        for (toml, key) in cases {
            let msg = err_text(toml);
            assert!(msg.contains(key), "{toml}: {msg}");
        }
        let project = "[[project]]\nslug = \"e\"\nname = \"E\"\n";
        let cases = [
            ("base_branch = \"\"", "project[0].base_branch"),
            ("base_branch = \"my branch\"", "project[0].base_branch"),
            ("base_branch = \"a..b\"", "project[0].base_branch"),
            ("check = []", "project[0].check"),
            ("check_env = [\"BAD-NAME\"]", "project[0].check_env"),
        ];
        for (field, key) in cases {
            let msg = err_text(&format!("{project}{field}\n"));
            assert!(msg.contains(key), "{field}: {msg}");
        }
    }

    #[test]
    fn launch_project_errors_name_the_fix() {
        let l = load_str(
            "[[project]]\nslug = \"e\"\nname = \"E\"\n\
             [[project]]\nslug = \"p\"\nname = \"P\"\npath = \"/r/p\"\n",
            MapEnv::new("/tmp/h"),
        )
        .unwrap();
        let c = &l.config;
        let msg = c.launch_project("ghost").unwrap_err().to_string();
        assert!(
            msg.contains(
                "project ghost has no [[project]] entry: auto-created lines can't launch; \
                 add one with path"
            ),
            "{msg}"
        );
        let msg = c.launch_project("e").unwrap_err().to_string();
        assert!(msg.contains("project e"), "{msg}");
        assert!(msg.contains("add its path"), "{msg}");
        assert!(!msg.contains("auto-created"), "{msg}");
        assert_eq!(c.launch_project("p").unwrap().slug, "p");
    }

    #[test]
    fn worktree_root_follows_data_dir() {
        let c = Config::default();
        assert_eq!(
            c.worktree_root(&MapEnv::new("/tmp/h").with("PELHAIM_DATA_DIR", "/x")),
            PathBuf::from("/x/worktrees")
        );
        assert_eq!(
            c.worktree_root(&MapEnv::new("/tmp/h")),
            PathBuf::from("/tmp/h/.local/share/pelhaim/worktrees")
        );
        let msg = err_text("[git]\nworktree_root = \"~/.claude/wt\"\n");
        assert!(msg.contains("git.worktree_root"), "{msg}");
    }

    #[test]
    fn auto_write_rejected() {
        let msg = err_text("[decision_log]\nwrite = \"auto\"\n");
        assert!(msg.contains("decision_log.write"), "{msg}");
        assert!(
            msg.contains("auto export is not available while two writers exist (spec §7.6)"),
            "{msg}"
        );
    }

    #[test]
    fn reserved_and_bad_slugs_rejected() {
        let msg = err_text("[[project]]\nslug = \"dispatch\"\nname = \"D\"\n");
        assert!(msg.contains("project[0].slug"), "{msg}");
        assert!(msg.contains("reserved"), "{msg}");

        let msg = err_text("[[project]]\nslug = \"Safe\"\nname = \"S\"\n");
        assert!(msg.contains("project[0].slug"), "{msg}");
        assert!(msg.contains("Safe"), "{msg}");

        let msg = err_text(
            "[[project]]\nslug = \"a\"\nname = \"A\"\n[[project]]\nslug = \"a\"\nname = \"B\"\n",
        );
        assert!(msg.contains("project[1].slug"), "{msg}");
        assert!(msg.contains("duplicate"), "{msg}");
    }

    #[test]
    fn empty_or_unclean_section_keys_rejected() {
        let cases = [
            ("name = \"\"", "project[0].name"),
            ("name = \"   \"", "project[0].name"),
            ("name = \"Eth\\u0007ica\"", "project[0].name"),
            ("name = \"Two  spaces\"", "project[0].name"),
            ("name = \"E\"\nlog_section = \"\"", "project[0].log_section"),
            (
                "name = \"E\"\nlog_section = \" Ethica\"",
                "project[0].log_section",
            ),
            (
                "name = \"E\"\nlog_section = \"a\\nb\"",
                "project[0].log_section",
            ),
        ];
        for (fields, key) in cases {
            let msg = err_text(&format!("[[project]]\nslug = \"e\"\n{fields}\n"));
            assert!(msg.contains(key), "{fields}: {msg}");
        }
        assert!(
            load_str(
                "[[project]]\nslug = \"e\"\nname = \"E\"\nlog_section = \"ethica (new)\"\n",
                MapEnv::new("/tmp/h")
            )
            .is_ok()
        );
    }

    #[test]
    fn homes_honour_env_then_default() {
        let c = Config::default();
        let bare = MapEnv::new("/tmp/h");
        assert_eq!(c.claude_home(&bare), PathBuf::from("/tmp/h/.claude"));
        assert_eq!(c.codex_home(&bare), PathBuf::from("/tmp/h/.codex"));

        let env = MapEnv::new("/tmp/h")
            .with("CLAUDE_CONFIG_DIR", "/x")
            .with("CODEX_HOME", "/y");
        assert_eq!(c.claude_home(&env), PathBuf::from("/x"));
        assert_eq!(c.codex_home(&env), PathBuf::from("/y"));

        let mut c = Config::default();
        c.observe.claude_home = Some("~/cfg-claude".into());
        c.observe.codex_home = Some("/cfg-codex".into());
        assert_eq!(c.claude_home(&env), PathBuf::from("/tmp/h/cfg-claude"));
        assert_eq!(c.codex_home(&env), PathBuf::from("/cfg-codex"));
    }

    #[test]
    fn data_dir_and_decision_log_paths() {
        let env = MapEnv::new("/tmp/h");
        assert_eq!(
            Config::data_dir(&env),
            PathBuf::from("/tmp/h/.local/share/pelhaim")
        );
        assert_eq!(
            Config::data_dir(&env.with("PELHAIM_DATA_DIR", "/d")),
            PathBuf::from("/d")
        );
        assert_eq!(
            Config::default().decision_log_path(&MapEnv::new("/tmp/h")),
            PathBuf::from("/tmp/h/Developer/DECISION-LOG.md")
        );
    }

    #[test]
    fn duration_parse() {
        assert_eq!(
            parse_duration("20s").unwrap(),
            Some(Duration::from_secs(20))
        );
        assert_eq!(
            parse_duration("10m").unwrap(),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            parse_duration("48h").unwrap(),
            Some(Duration::from_secs(48 * 3600))
        );
        assert_eq!(parse_duration("off").unwrap(), None);
        for bad in [
            "5d",
            "",
            "s",
            "-1s",
            "+1s",
            "1.5h",
            " 1s",
            "1 s",
            "OFF",
            "10分",
            "5µ",
            "µ",
            "99999999999999999999h",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn bad_duration_values_rejected() {
        let msg = err_text("[observe]\nstall_after = \"5d\"\n");
        assert!(msg.contains("5d"), "{msg}");
        let msg = err_text("[observe]\nactive_window = \"off\"\n");
        assert!(msg.contains("off"), "{msg}");
        let l = load_str(
            "[observe]\nstall_after = \"off\"\npermission_after = \"30s\"\n",
            MapEnv::new("/tmp/h"),
        )
        .unwrap();
        assert_eq!(l.config.observe.stall_after.0, None);
        assert_eq!(
            l.config.observe.permission_after.0,
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn data_dir_inside_claude_home_rejected() {
        let env = MapEnv::new("/tmp/h").with("PELHAIM_DATA_DIR", "/tmp/h/.claude/pelhaim");
        let msg = load(None, &env).unwrap_err().to_string();
        assert!(msg.contains("PELHAIM_DATA_DIR"), "{msg}");

        let env = MapEnv::new("/tmp/h")
            .with("CODEX_HOME", "/c")
            .with("PELHAIM_DATA_DIR", "/c/x/../y");
        let msg = load(None, &env).unwrap_err().to_string();
        assert!(msg.contains("PELHAIM_DATA_DIR"), "{msg}");

        let env = MapEnv::new("/tmp/h").with("PELHAIM_DATA_DIR", "/tmp/h/.claudex");
        assert!(load(None, &env).is_ok());
    }

    #[test]
    fn decision_log_inside_codex_home_rejected() {
        let msg = err_text("[decision_log]\npath = \"~/.codex/DECISION-LOG.md\"\n");
        assert!(msg.contains("decision_log.path"), "{msg}");
        let msg = err_text(
            "[observe]\nclaude_home = \"/agents/claude\"\n[decision_log]\npath = \"/agents/claude/log.md\"\n",
        );
        assert!(msg.contains("decision_log.path"), "{msg}");
    }

    #[test]
    fn lookup_order_explicit_then_env_then_default() {
        let missing = Path::new("/nonexistent/pelhaim.toml");
        let err = load(Some(missing), &MapEnv::new("/tmp/h")).unwrap_err();
        assert!(matches!(err, ConfigError::NotFound { .. }), "{err}");

        let full = fixture("full.toml");
        let env = MapEnv::new("/tmp/h").with("PELHAIM_CONFIG", full.to_str().unwrap());
        let l = load(None, &env).unwrap();
        assert_eq!(l.source.as_deref(), Some(full.as_path()));

        let env = MapEnv::new("/tmp/h").with("PELHAIM_CONFIG", "/nonexistent/env.toml");
        let l = load(Some(&full), &env).unwrap();
        assert_eq!(l.source.as_deref(), Some(full.as_path()));

        let err = load(None, &env).unwrap_err();
        assert!(matches!(err, ConfigError::NotFound { .. }), "{err}");

        let home = fixture("home");
        let l = load(None, &MapEnv::new(&home)).unwrap();
        assert_eq!(l.source, Some(home.join(".config/pelhaim/config.toml")));
        assert_eq!(l.config.project.len(), 1);
    }
}
