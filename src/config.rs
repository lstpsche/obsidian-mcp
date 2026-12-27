//! Configuration: env/CLI config for vault path, watch toggle, log level,
//! transport selection, and optional search features (Tantivy BM25, embeddings).

pub mod source;

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

pub const DEFAULT_MODEL_NAME: &str = "BAAI/bge-small-en-v1.5";
pub const DEFAULT_HTTP_PORT: u16 = 37842;
pub const DEFAULT_HTTP_HOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

const DEFAULT_HYBRID_ALPHA: f32 = 0.25;
const DEFAULT_SEMANTIC_CONNECT_TIMEOUT_MS: u64 = 2_000;
const DEFAULT_SEMANTIC_CONNECT_RETRIES: u32 = 2;
const DEFAULT_SEMANTIC_RETRY_BACKOFF_MS: u64 = 250;
const DEFAULT_SEMANTIC_PREFETCH_COUNT: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Transport {
    #[default]
    Stdio,
    Http,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingProvider {
    Local,
    Api,
}

impl EmbeddingProvider {
    pub fn parse(raw: &str) -> Option<Self> {
        let normalized = raw.trim();
        if normalized.eq_ignore_ascii_case("local") {
            Some(Self::Local)
        } else if normalized.eq_ignore_ascii_case("api") {
            Some(Self::Api)
        } else {
            None
        }
    }

    /// Read the optional backend selection, rejecting invalid explicit values.
    pub fn from_env() -> Result<Option<Self>, String> {
        match optional_env("OBSIDIAN_EMBEDDING_PROVIDER")? {
            Some(value) if !value.trim().is_empty() => Self::parse(&value)
                .map(Some)
                .ok_or_else(|| "invalid OBSIDIAN_EMBEDDING_PROVIDER: expected local or api".into()),
            _ => Ok(None),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Api => "api",
        }
    }
}

fn hybrid_alpha_from_env() -> Result<f32, String> {
    for name in ["OBSIDIAN_SEMANTIC_ALPHA", "OBSIDIAN_HYBRID_ALPHA"] {
        if let Some(raw) = optional_env(name)? {
            return raw
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|value| value.is_finite())
                .map(|value| value.clamp(0.0, 1.0))
                .ok_or_else(|| format!("invalid {name}: expected a finite number"));
        }
    }
    Ok(DEFAULT_HYBRID_ALPHA)
}

/// Maximum number of notes submitted in one embedding reconciliation batch.
pub fn embedding_batch_size_from_env() -> Result<usize, String> {
    let raw = optional_env("OBSIDIAN_EMBEDDING_BATCH_SIZE")?;
    parse_embedding_batch_size(raw.as_deref())
}

fn parse_embedding_batch_size(raw: Option<&str>) -> Result<usize, String> {
    let Some(raw) = raw else {
        return Ok(32);
    };
    raw.trim()
        .parse::<usize>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            "invalid OBSIDIAN_EMBEDDING_BATCH_SIZE: expected a positive integer".to_string()
        })
}

/// Timeout shared by embedding API dimension probes and embedding requests.
pub fn embedding_api_timeout_from_env() -> Result<std::time::Duration, String> {
    let raw = optional_env("OBSIDIAN_EMBEDDING_API_TIMEOUT_SECS")?;
    parse_embedding_api_timeout(raw.as_deref())
}

fn parse_embedding_api_timeout(raw: Option<&str>) -> Result<std::time::Duration, String> {
    let Some(raw) = raw else {
        return Ok(std::time::Duration::from_secs(30));
    };
    raw.trim()
        .parse::<u64>()
        .ok()
        .filter(|seconds| (1..=86_400).contains(seconds))
        .map(std::time::Duration::from_secs)
        .ok_or_else(|| {
            "invalid OBSIDIAN_EMBEDDING_API_TIMEOUT_SECS: expected an integer between 1 and 86400"
                .to_string()
        })
}

/// Invalid text must neither select a default nor enter diagnostics via VarError.
pub(crate) fn optional_env(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} must contain valid UTF-8")),
    }
}

pub(crate) fn resolve_provider(explicit: Option<EmbeddingProvider>) -> EmbeddingProvider {
    explicit.unwrap_or(
        if cfg!(all(feature = "embeddings-api", not(feature = "embeddings"))) {
            EmbeddingProvider::Api
        } else {
            EmbeddingProvider::Local
        },
    )
}

pub(crate) fn first_nonblank(
    values: impl IntoIterator<Item = Result<Option<String>, String>>,
) -> Result<Option<String>, String> {
    for value in values {
        if let Some(value) = value?
            && !value.trim().is_empty()
        {
            return Ok(Some(value.trim().to_owned()));
        }
    }
    Ok(None)
}

pub(crate) fn api_model_from_env() -> Result<Option<String>, String> {
    first_nonblank(
        ["OBSIDIAN_EMBEDDING_API_MODEL", "OPENAI_MODEL"]
            .into_iter()
            .map(optional_env),
    )
}

fn owner_model_from_env(name: &str, enabled: bool) -> Result<String, String> {
    match optional_env(name) {
        Ok(Some(model)) => return Ok(model),
        // An API override supplies the outgoing model independently of
        // the owner's local model name and daemon handshake identity.
        Err(error)
            if enabled
                && (resolve_provider(EmbeddingProvider::from_env()?) != EmbeddingProvider::Api
                    || api_model_from_env()?.is_none()) =>
        {
            return Err(error);
        }
        _ => {}
    }
    Ok(DEFAULT_MODEL_NAME.into())
}

/// Read the daemon's model before starting or launching it from the environment.
pub fn daemon_model_from_env() -> Result<String, String> {
    owner_model_from_env("OBSIDIAN_SEMANTIC_MODEL", true)
}

#[derive(Debug, Clone)]
pub struct Config {
    pub vault_path: PathBuf,
    pub watch: bool,
    pub log_level: String,
    pub transport: Transport,
    pub http_host: IpAddr,
    pub http_port: u16,
    /// Enable Tantivy BM25 full-text index (`OBSIDIAN_TANTIVY`, default `true`).
    pub tantivy: bool,
    /// Enable semantic embedding search (`OBSIDIAN_EMBEDDINGS`, default `false`).
    pub embeddings: bool,
    /// HuggingFace model name for embeddings (`OBSIDIAN_EMBEDDINGS_MODEL`).
    pub embeddings_model: String,
    /// Hybrid search alpha: `alpha * BM25 + (1-alpha) * semantic` (`OBSIDIAN_SEMANTIC_ALPHA`, default `0.25`).
    /// Clamped to `[0.0, 1.0]`. Lower values give more weight to semantic similarity.
    pub hybrid_alpha: f32,
    /// Embedding backend selection (`OBSIDIAN_EMBEDDING_PROVIDER`).
    /// `None` = infer from compiled features (local if `embeddings`, api if `embeddings-api`).
    pub embedding_provider: Option<EmbeddingProvider>,
    /// Tool filter configuration (`OBSIDIAN_TOOLS`): profile name, allow-list, or deny-list.
    pub tool_filter: ToolFilter,
    /// External data directory (`OBSIDIAN_MCP_DATA`).
    /// When set, embeddings and machine-specific config are stored under `{value}/vaults/{vault_slug}/`.
    pub mcp_data_dir: Option<PathBuf>,
    /// Raw exclusion patterns from `OBSIDIAN_EXCLUDE_PATHS` env var (comma-separated).
    pub exclude_patterns: Vec<String>,
}

// ── Tool Filtering ─────────────────────────────────────────────────

pub const ALL_TOOL_NAMES: &[&str] = &[
    "vault_list",
    "note_read",
    "note_read_many",
    "note_create",
    "note_write",
    "note_insert",
    "note_patch",
    "note_delete",
    "note_move",
    "search_text",
    "search_regex",
    "search_metadata",
    "search_semantic",
    "note_inspect",
    "frontmatter",
    "wikilinks",
    "periodic",
    "vault_info",
    "open_in_obsidian",
];

const PROFILE_CORE: &[&str] = &[
    "vault_list",
    "note_read",
    "note_read_many",
    "note_create",
    "note_write",
    "note_insert",
    "note_patch",
    "note_delete",
    "note_move",
    "search_text",
    "search_regex",
    "search_metadata",
    "note_inspect",
    "frontmatter",
    "vault_info",
];

const PROFILE_READ: &[&str] = &[
    "note_read",
    "note_read_many",
    "vault_list",
    "search_text",
    "search_regex",
    "search_metadata",
    "search_semantic",
    "note_inspect",
    "wikilinks",
    "vault_info",
];

const PROFILE_MINIMAL: &[&str] = &[
    "note_read",
    "note_create",
    "note_write",
    "vault_list",
    "search_text",
    "vault_info",
];

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolFilter {
    #[default]
    Full,
    Profile(String),
    AllowList(HashSet<String>),
    DenyList(HashSet<String>),
}

impl ToolFilter {
    pub fn parse(raw: &str) -> Result<Self, String> {
        Self::parse_inner(raw, true)
    }

    /// Parse delegated input without logging caller-supplied tool names.
    pub fn parse_authenticated(raw: &str) -> Result<Self, String> {
        Self::parse_inner(raw, false)
    }

    /// Read one optional request filter. An absent header adds no restrictions.
    pub fn from_headers(
        headers: &axum::http::HeaderMap,
        authenticated: bool,
    ) -> Result<Self, String> {
        let mut values = headers.get_all("X-Obsidian-Tools").iter();
        let Some(value) = values.next() else {
            return Ok(Self::Full);
        };
        if values.next().is_some() {
            return Err("Send only one X-Obsidian-Tools header".into());
        }
        let raw = value
            .to_str()
            .map_err(|error| format!("Invalid X-Obsidian-Tools encoding: {error}"))?;
        if authenticated {
            Self::parse_authenticated(raw)
        } else {
            Self::parse(raw)
        }
    }

    fn parse_inner(raw: &str, report_unknown: bool) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Self::Full);
        }

        if !trimmed.contains([',', '!']) {
            if let Some(profile) = resolve_profile(trimmed) {
                return Ok(Self::Profile(profile));
            }
            if ALL_TOOL_NAMES.contains(&trimmed) {
                return Ok(Self::AllowList(
                    std::iter::once(trimmed.to_string()).collect(),
                ));
            }
            return Err(
                "Unknown profile or tool name. Valid profiles: full, core, read, minimal. \
                 For an allow-list of multiple tools, use comma-separated names."
                    .into(),
            );
        }

        // A deny-list starts with '!'. Accept both !a,b and !a,!b, never a,!b.
        let deny = trimmed.starts_with('!');
        let prefix_each = trimmed.matches('!').count() > 1;
        let mut tools = HashSet::new();
        for item in trimmed.split(',').map(str::trim) {
            let name = match item.strip_prefix('!') {
                Some(name) if deny => name,
                None if !prefix_each => item,
                _ => return Err("Invalid tool list. Use a,b or !a,!b or !a,b.".into()),
            };
            if !(1..=128).contains(&name.len())
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            {
                return Err(
                    "Invalid tool list. Use 1 to 128 ASCII letters, digits, underscores, \
                     hyphens or dots per name."
                        .into(),
                );
            }
            tools.insert(name.to_owned());
        }
        if report_unknown {
            let kind = if deny { "deny-list" } else { "allow-list" };
            for name in &tools {
                if !ALL_TOOL_NAMES.contains(&name.as_str()) {
                    tracing::warn!(tool = %name, "unknown tool name in {kind}, ignoring");
                }
            }
        }
        Ok(if deny {
            Self::DenyList(tools)
        } else {
            Self::AllowList(tools)
        })
    }

    pub fn disabled_tools(&self) -> HashSet<String> {
        let all = ALL_TOOL_NAMES.iter().copied();
        match self {
            Self::Full => HashSet::new(),
            Self::Profile(name) => {
                let enabled = profile_tools(name);
                all.filter(|t| !enabled.contains(t))
                    .map(str::to_owned)
                    .collect()
            }
            Self::AllowList(allowed) => all
                .filter(|t| !allowed.contains(*t))
                .map(str::to_owned)
                .collect(),
            Self::DenyList(denied) => denied.clone(),
        }
    }
}

fn resolve_profile(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "full" | "core" | "read" | "minimal" => Some(lower),
        _ => None,
    }
}

fn profile_tools(name: &str) -> &'static [&'static str] {
    match name {
        "core" => PROFILE_CORE,
        "read" => PROFILE_READ,
        "minimal" => PROFILE_MINIMAL,
        _ => ALL_TOOL_NAMES,
    }
}

/// Parsed CLI arguments split into flags/values and positional args.
#[derive(Debug, Default)]
pub struct CliArgs {
    pub http: bool,
    pub port: Option<u16>,
    pub host: Option<IpAddr>,
    pub vault_path: Option<PathBuf>,
}

/// Parse the arguments following the executable or lifecycle subcommand.
pub fn parse_cli_args(mut args: impl Iterator<Item = OsString>) -> Result<CliArgs, String> {
    let mut result = CliArgs::default();

    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--http") => result.http = true,
            Some("--port") => result.port = Some(parse_endpoint_arg("--port", args.next())?),
            Some("--host") => result.host = Some(parse_endpoint_arg("--host", args.next())?),
            _ if arg.as_encoded_bytes().starts_with(b"-") => {
                return Err(format!("unknown option: {}", arg.to_string_lossy()));
            }
            _ if result.vault_path.is_some() => return Err("expected only one vault path".into()),
            Some(path) => result.vault_path = Some(normalize_vault_path(path)),
            None => result.vault_path = Some(PathBuf::from(arg)),
        }
    }
    Ok(result)
}

fn parse_endpoint_arg<T: std::str::FromStr>(
    name: &str,
    value: Option<OsString>,
) -> Result<T, String>
where
    T::Err: std::fmt::Display,
{
    let value = value.ok_or_else(|| format!("missing value for {name}"))?;
    value
        .to_str()
        .ok_or_else(|| format!("invalid value for {name}: expected UTF-8"))?
        .parse()
        .map_err(|error| format!("invalid value for {name}: {error}"))
}

/// Resolve the HTTP endpoint consistently for serving and lifecycle commands.
pub fn resolve_http_endpoint(cli: &CliArgs) -> Result<std::net::SocketAddr, String> {
    let port = match cli.port {
        Some(port) => port,
        None => parse_endpoint_setting("OBSIDIAN_HTTP_PORT")?.unwrap_or(DEFAULT_HTTP_PORT),
    };
    let host = match cli.host {
        Some(host) => host,
        None => parse_endpoint_setting("OBSIDIAN_HTTP_HOST")?.unwrap_or(DEFAULT_HTTP_HOST),
    };
    Ok(std::net::SocketAddr::new(host, port))
}

fn parse_endpoint_setting<T: std::str::FromStr>(name: &str) -> Result<Option<T>, String>
where
    T::Err: std::fmt::Display,
{
    optional_env(name)?
        .map(|value| {
            value
                .trim()
                .parse()
                .map_err(|error| format!("invalid {name}: {error}"))
        })
        .transpose()
}

impl Config {
    /// Recognize a remote source without interpreting local native path bytes.
    pub fn sftp_location(&self) -> crate::error::VaultResult<Option<source::SftpLocation>> {
        source::SftpLocation::from_path(&self.vault_path)
    }

    /// Load configuration from CLI args and environment variables.
    ///
    /// Priority for vault path: CLI positional arg > `OBSIDIAN_VAULT_PATH` env var.
    /// Priority for transport: `--http` flag > `OBSIDIAN_TRANSPORT` env var > default (stdio).
    pub fn load(cli: &CliArgs) -> Result<Self, String> {
        Self::load_for_mode(cli, SemanticMode::Local)
    }

    /// Load server settings for a selected owner. Automatic mode can still
    /// start the local model if the daemon becomes unavailable.
    pub fn load_for_mode(cli: &CliArgs, mode: SemanticMode) -> Result<Self, String> {
        let vault_path = cli
            .vault_path
            .clone()
            .or_else(|| normalize_optional_path_env("OBSIDIAN_VAULT_PATH"))
            .ok_or_else(|| {
                "Vault path required: pass as first argument or set OBSIDIAN_VAULT_PATH".to_string()
            })?;

        let transport = if cli.http {
            Transport::Http
        } else {
            match std::env::var("OBSIDIAN_TRANSPORT").ok().as_deref() {
                Some(v) if v.eq_ignore_ascii_case("http") => Transport::Http,
                _ => Transport::Stdio,
            }
        };

        source::SftpLocation::from_path(&vault_path).map_err(|error| error.to_string())?;

        let endpoint = resolve_http_endpoint(cli)?;
        let http_host = endpoint.ip();
        let http_port = endpoint.port();

        let watch = std::env::var("OBSIDIAN_WATCH")
            .unwrap_or_else(|_| "true".into())
            .eq_ignore_ascii_case("true");

        let log_level = std::env::var("OBSIDIAN_LOG_LEVEL").unwrap_or_else(|_| "info".into());

        let tantivy = std::env::var("OBSIDIAN_TANTIVY")
            .unwrap_or_else(|_| "true".into())
            .eq_ignore_ascii_case("true");

        let embeddings = std::env::var("OBSIDIAN_EMBEDDINGS")
            .unwrap_or_else(|_| "false".into())
            .eq_ignore_ascii_case("true");

        let embeddings_model = owner_model_from_env(
            "OBSIDIAN_EMBEDDINGS_MODEL",
            embeddings && cfg!(has_embeddings) && mode != SemanticMode::Daemon,
        )?;

        let hybrid_alpha = hybrid_alpha_from_env()?;

        let embedding_provider = EmbeddingProvider::from_env()?;

        let tool_filter = match optional_env("OBSIDIAN_TOOLS")? {
            Some(raw) => {
                ToolFilter::parse(&raw).map_err(|error| format!("OBSIDIAN_TOOLS: {error}"))?
            }
            None => ToolFilter::Full,
        };

        let mcp_data_dir = normalize_optional_path_env("OBSIDIAN_MCP_DATA");

        let exclude_patterns = exclusion_env()?;

        Ok(Self {
            vault_path,
            watch,
            log_level,
            transport,
            http_host,
            http_port,
            tantivy,
            embeddings,
            embeddings_model,
            hybrid_alpha,
            embedding_provider,
            tool_filter,
            mcp_data_dir,
            exclude_patterns,
        })
    }
}

/// Storage identity of a canonical native vault path. The legacy daemon ID
/// remains part of the IPC contract and is derived independently.
pub fn vault_storage_key(canonical_root: &Path) -> String {
    let mut hash = Sha256::new();
    hash.update(b"obsidian-mcp/vault-path/v2\0");
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        hash.update(canonical_root.as_os_str().as_bytes());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        for unit in canonical_root.as_os_str().encode_wide() {
            hash.update(unit.to_le_bytes());
        }
    }
    digest_hex(hash)
}

pub(crate) fn digest_hex(hash: Sha256) -> String {
    let mut result = String::with_capacity(64);
    for byte in hash.finalize() {
        let _ = write!(result, "{byte:02x}");
    }
    result
}

const SLUG_MAX_LEN: usize = 200;
const SLUG_HASH_SUFFIX_LEN: usize = 8;

/// Convert a canonical vault path to a human-readable kebab-case slug.
///
/// Used to locate legacy data under `OBSIDIAN_MCP_DATA/vaults`. The caller must
/// provide a canonical (absolute, resolved) path.
pub fn vault_slug(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let raw = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
        .unwrap_or(&raw);

    // Strip platform prefix: leading `/` (Unix) or `C:\`/`C:/` (Windows).
    // Windows drive prefix keeps the letter: `C:\Users` → `C` + separator-replaced tail.
    let stripped: std::borrow::Cow<'_, str> = if let Some(rest) = raw.strip_prefix('/') {
        rest.into()
    } else {
        let bytes = raw.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            // `C:\Users\...` → `C-Users-...` (drive letter + separator-replaced tail)
            let drive = raw.as_bytes()[0] as char;
            format!("{drive}-{}", &raw[3..]).into()
        } else {
            raw.into()
        }
    };

    let slug: String = stripped
        .chars()
        .map(|c| {
            if c == '/'
                || c == '\\'
                || c == '<'
                || c == '>'
                || c == ':'
                || c == '"'
                || c == '|'
                || c == '?'
                || c == '*'
                || c.is_control()
            {
                '-'
            } else {
                c
            }
        })
        .collect();

    match slug.char_indices().nth(SLUG_MAX_LEN) {
        Some((byte_pos, _)) => {
            let suffix = slug_hash_suffix(&slug);
            format!("{}-{suffix}", &slug[..byte_pos])
        }
        None => slug,
    }
}

fn slug_hash_suffix(full_slug: &str) -> String {
    let digest = Sha256::digest(full_slug.as_bytes());
    let mut out = String::with_capacity(SLUG_HASH_SUFFIX_LEN);
    for byte in &digest[..SLUG_HASH_SUFFIX_LEN / 2] {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SemanticMode {
    #[default]
    Auto,
    Daemon,
    Local,
}

impl SemanticMode {
    fn parse(raw: &str) -> Option<Self> {
        let normalized = raw.trim();
        if normalized.eq_ignore_ascii_case("auto") {
            Some(Self::Auto)
        } else if normalized.eq_ignore_ascii_case("daemon") {
            Some(Self::Daemon)
        } else if normalized.eq_ignore_ascii_case("local") {
            Some(Self::Local)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Daemon => "daemon",
            Self::Local => "local",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SemanticRuntimeConfig {
    /// Semantic runtime mode (`OBSIDIAN_SEMANTIC_MODE`): `auto`, `daemon`, or `local`.
    pub mode: SemanticMode,
    /// Override shared semantic home path (`OBSIDIAN_SEMANTIC_HOME`).
    pub semantic_home_override: Option<PathBuf>,
    /// Override daemon binary path (`OBSIDIAN_SEMANTIC_DAEMON_PATH`).
    pub daemon_path_override: Option<PathBuf>,
    /// Override daemon endpoint (`OBSIDIAN_SEMANTIC_ENDPOINT`).
    pub daemon_endpoint_override: Option<String>,
    /// Override daemon binary download URL (`OBSIDIAN_SEMANTIC_DAEMON_DOWNLOAD_URL`).
    pub daemon_download_url: Option<String>,
    /// Shared semantic model name (`OBSIDIAN_SEMANTIC_MODEL`).
    pub model_name: String,
    /// Daemon request timeout in milliseconds (`OBSIDIAN_SEMANTIC_CONNECT_TIMEOUT_MS`).
    pub connect_timeout_ms: u64,
    /// Daemon retry count (`OBSIDIAN_SEMANTIC_CONNECT_RETRIES`).
    pub connect_retries: u32,
    /// Daemon retry backoff in milliseconds (`OBSIDIAN_SEMANTIC_RETRY_BACKOFF_MS`).
    pub retry_backoff_ms: u64,
    /// Default lexical prefetch count for hybrid daemon queries (`OBSIDIAN_SEMANTIC_PREFETCH`).
    pub prefetch_count: usize,
}

impl SemanticRuntimeConfig {
    pub fn load_from_env() -> Self {
        Self {
            mode: std::env::var("OBSIDIAN_SEMANTIC_MODE")
                .ok()
                .as_deref()
                .and_then(SemanticMode::parse)
                .unwrap_or_default(),
            semantic_home_override: normalize_optional_path_env("OBSIDIAN_SEMANTIC_HOME"),
            daemon_path_override: normalize_optional_path_env("OBSIDIAN_SEMANTIC_DAEMON_PATH"),
            daemon_endpoint_override: normalize_optional_string_env("OBSIDIAN_SEMANTIC_ENDPOINT"),
            daemon_download_url: std::env::var("OBSIDIAN_SEMANTIC_DAEMON_DOWNLOAD_URL")
                .ok()
                .map(|raw| raw.trim().to_string())
                .filter(|value| !value.is_empty()),
            model_name: std::env::var("OBSIDIAN_SEMANTIC_MODEL")
                .ok()
                .map(|raw| raw.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| DEFAULT_MODEL_NAME.to_string()),
            connect_timeout_ms: parse_u64_env("OBSIDIAN_SEMANTIC_CONNECT_TIMEOUT_MS")
                .unwrap_or(DEFAULT_SEMANTIC_CONNECT_TIMEOUT_MS)
                .clamp(100, 86_400_000),
            connect_retries: parse_u32_env("OBSIDIAN_SEMANTIC_CONNECT_RETRIES")
                .unwrap_or(DEFAULT_SEMANTIC_CONNECT_RETRIES)
                .clamp(0, 10),
            retry_backoff_ms: parse_u64_env("OBSIDIAN_SEMANTIC_RETRY_BACKOFF_MS")
                .unwrap_or(DEFAULT_SEMANTIC_RETRY_BACKOFF_MS)
                .clamp(50, 60_000),
            prefetch_count: parse_usize_env("OBSIDIAN_SEMANTIC_PREFETCH")
                .unwrap_or(DEFAULT_SEMANTIC_PREFETCH_COUNT)
                .clamp(1, 1_000),
        }
    }
}

fn normalize_vault_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let normalized = strip_matching_outer_quotes(trimmed).trim();
    // Shell arguments already preserve the intended path. Some clients pass
    // literal quote wrappers that still need to be removed.
    let final_value = if normalized == trimmed {
        raw
    } else if normalized.is_empty() {
        trimmed
    } else {
        normalized
    };
    PathBuf::from(final_value)
}

pub(crate) fn normalize_optional_path_env(var_name: &str) -> Option<PathBuf> {
    let raw = std::env::var_os(var_name)?;
    let path = match raw.to_str() {
        Some(value) => normalize_vault_path(value.trim()),
        None => PathBuf::from(raw),
    };
    (!path.as_os_str().is_empty()).then_some(path)
}

pub(crate) fn exclusion_env() -> Result<Vec<String>, String> {
    Ok(optional_env("OBSIDIAN_EXCLUDE_PATHS")?
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|rule| !rule.is_empty())
        .map(str::to_owned)
        .collect())
}

fn normalize_optional_string_env(var_name: &str) -> Option<String> {
    std::env::var(var_name)
        .ok()
        .map(|raw| raw.trim().to_string())
        .map(|raw| strip_matching_outer_quotes(&raw).trim().to_string())
        .filter(|value| !value.is_empty())
}

fn parse_u64_env(var_name: &str) -> Option<u64> {
    std::env::var(var_name).ok()?.trim().parse::<u64>().ok()
}

fn parse_u32_env(var_name: &str) -> Option<u32> {
    std::env::var(var_name).ok()?.trim().parse::<u32>().ok()
}

fn parse_usize_env(var_name: &str) -> Option<usize> {
    std::env::var(var_name).ok()?.trim().parse::<usize>().ok()
}

fn strip_matching_outer_quotes(mut value: &str) -> &str {
    loop {
        let is_double_quoted = value.starts_with('"') && value.ends_with('"');
        let is_single_quoted = value.starts_with('\'') && value.ends_with('\'');
        if (is_double_quoted || is_single_quoted) && value.len() >= 2 {
            value = &value[1..value.len() - 1];
            continue;
        }
        return value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn positional_vault_preserves_native_bytes() {
        use std::os::unix::ffi::OsStringExt;

        let path = OsString::from_vec(b"/vault-\xff".to_vec());
        let cli = parse_cli_args([path.clone()].into_iter()).unwrap();
        assert_eq!(cli.vault_path, Some(PathBuf::from(path)));
    }

    #[test]
    fn positional_vault_preserves_whitespace_unless_quoted() {
        for (input, expected) in [
            (" Notes", " Notes"),
            ("Notes ", "Notes "),
            ("\u{2003}京都\u{a0}", "\u{2003}京都\u{a0}"),
            (" \"'My Vault'\" ", "My Vault"),
        ] {
            let cli = parse_cli_args([input.into()].into_iter()).unwrap();
            assert_eq!(cli.vault_path.unwrap().as_os_str(), expected);
        }
    }

    #[test]
    fn normalize_vault_path_keeps_plain_value() {
        assert_eq!(
            normalize_vault_path("/tmp/my-vault"),
            PathBuf::from("/tmp/my-vault")
        );
    }

    #[test]
    fn normalize_vault_path_strips_double_quotes() {
        assert_eq!(
            normalize_vault_path("\"/tmp/my-vault\""),
            PathBuf::from("/tmp/my-vault")
        );
    }

    #[test]
    fn normalize_vault_path_strips_single_quotes_and_spaces() {
        assert_eq!(
            normalize_vault_path("  '/tmp/my-vault'  "),
            PathBuf::from("/tmp/my-vault")
        );
    }

    #[test]
    fn normalize_vault_path_handles_multiple_quote_layers() {
        assert_eq!(
            normalize_vault_path(" \"'/tmp/my-vault'\" "),
            PathBuf::from("/tmp/my-vault")
        );
    }

    #[test]
    fn semantic_runtime_config_defaults_model() {
        let cfg = SemanticRuntimeConfig::load_from_env();
        assert!(!cfg.model_name.is_empty());
    }

    #[test]
    fn embedding_batch_size_defaults_and_accepts_positive_usize() {
        assert_eq!(parse_embedding_batch_size(None).unwrap(), 32);
        assert_eq!(parse_embedding_batch_size(Some(" 1 ")).unwrap(), 1);
        assert_eq!(parse_embedding_batch_size(Some("256")).unwrap(), 256);
        assert_eq!(
            parse_embedding_batch_size(Some(&usize::MAX.to_string())).unwrap(),
            usize::MAX
        );
    }

    #[test]
    fn embedding_batch_size_rejects_invalid_explicit_values() {
        for raw in ["", "  ", "0", "-1", "1.5", "many", "184467440737095516160"] {
            let error = parse_embedding_batch_size(Some(raw)).unwrap_err();
            assert!(error.contains("OBSIDIAN_EMBEDDING_BATCH_SIZE"), "{raw:?}");
        }
    }

    #[test]
    fn embedding_api_timeout_defaults_and_accepts_supported_range() {
        use std::time::Duration;

        assert_eq!(
            parse_embedding_api_timeout(None).unwrap(),
            Duration::from_secs(30)
        );
        for seconds in [1, 120, 86_400] {
            assert_eq!(
                parse_embedding_api_timeout(Some(&format!(" {seconds} "))).unwrap(),
                Duration::from_secs(seconds)
            );
        }
    }

    #[test]
    fn embedding_api_timeout_rejects_invalid_explicit_values() {
        for raw in [
            "",
            "  ",
            "0",
            "86401",
            "-1",
            "1.5",
            "slow",
            "184467440737095516160",
        ] {
            let error = parse_embedding_api_timeout(Some(raw)).unwrap_err();
            assert!(
                error.contains("OBSIDIAN_EMBEDDING_API_TIMEOUT_SECS"),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn semantic_mode_parse_known_values() {
        assert_eq!(SemanticMode::parse("auto"), Some(SemanticMode::Auto));
        assert_eq!(SemanticMode::parse("daemon"), Some(SemanticMode::Daemon));
        assert_eq!(SemanticMode::parse("local"), Some(SemanticMode::Local));
        assert_eq!(SemanticMode::parse("DAEMON"), Some(SemanticMode::Daemon));
    }

    #[test]
    fn semantic_mode_parse_unknown_value() {
        assert_eq!(SemanticMode::parse("unexpected"), None);
    }

    #[test]
    fn semantic_mode_as_str_roundtrip() {
        assert_eq!(SemanticMode::Auto.as_str(), "auto");
        assert_eq!(SemanticMode::Daemon.as_str(), "daemon");
        assert_eq!(SemanticMode::Local.as_str(), "local");
    }

    // ── ToolFilter ────────────────────────────────────────────────

    #[test]
    fn tool_filter_empty_is_full() {
        assert_eq!(ToolFilter::parse(""), Ok(ToolFilter::Full));
        assert_eq!(ToolFilter::parse("  "), Ok(ToolFilter::Full));
    }

    #[test]
    fn tool_filter_profile_full() {
        let filter = ToolFilter::parse("full").unwrap();
        assert_eq!(filter, ToolFilter::Profile("full".into()));
        assert!(filter.disabled_tools().is_empty());
    }

    #[test]
    fn tool_filter_profile_core() {
        let filter = ToolFilter::parse("core").unwrap();
        assert_eq!(filter, ToolFilter::Profile("core".into()));
        let disabled = filter.disabled_tools();
        assert_eq!(disabled.len(), ALL_TOOL_NAMES.len() - PROFILE_CORE.len());
        assert!(disabled.contains("search_semantic"));
        assert!(disabled.contains("wikilinks"));
        assert!(disabled.contains("periodic"));
        assert!(disabled.contains("open_in_obsidian"));
        assert!(!disabled.contains("note_read"));
        assert!(!disabled.contains("note_read_many"));
    }

    #[test]
    fn tool_filter_profile_read() {
        let filter = ToolFilter::parse("read").unwrap();
        assert_eq!(filter, ToolFilter::Profile("read".into()));
        assert!(filter.disabled_tools().contains("frontmatter"));
        let disabled = filter.disabled_tools();
        assert_eq!(disabled.len(), ALL_TOOL_NAMES.len() - PROFILE_READ.len());
        assert!(disabled.contains("note_create"));
        assert!(disabled.contains("note_write"));
        assert!(!disabled.contains("note_read"));
        assert!(!disabled.contains("note_read_many"));
        assert!(!disabled.contains("search_semantic"));
    }

    #[test]
    fn tool_filter_profile_minimal() {
        let filter = ToolFilter::parse("minimal").unwrap();
        assert_eq!(filter, ToolFilter::Profile("minimal".into()));
        let disabled = filter.disabled_tools();
        assert_eq!(disabled.len(), ALL_TOOL_NAMES.len() - PROFILE_MINIMAL.len());
        assert!(disabled.contains("search_regex"));
        assert!(disabled.contains("wikilinks"));
        assert!(disabled.contains("note_read_many"));
        assert!(!disabled.contains("note_read"));
        assert!(!disabled.contains("vault_list"));
    }

    #[test]
    fn tool_filter_case_insensitive_profile() {
        assert_eq!(
            ToolFilter::parse("CORE").unwrap(),
            ToolFilter::Profile("core".into())
        );
        assert_eq!(
            ToolFilter::parse("Read").unwrap(),
            ToolFilter::Profile("read".into())
        );
    }

    #[test]
    fn tool_filter_allow_list() {
        let filter = ToolFilter::parse("note_read,vault_list").unwrap();
        let expected: HashSet<String> = ["note_read", "vault_list"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(filter, ToolFilter::AllowList(expected));
        let disabled = filter.disabled_tools();
        assert_eq!(disabled.len(), ALL_TOOL_NAMES.len() - 2);
        assert!(!disabled.contains("note_read"));
        assert!(!disabled.contains("vault_list"));
        assert!(disabled.contains("note_create"));
    }

    #[test]
    fn tool_filter_single_valid_tool_is_allow_list() {
        let filter = ToolFilter::parse("note_read_many").unwrap();
        let expected: HashSet<String> = std::iter::once("note_read_many".to_string()).collect();
        assert_eq!(filter, ToolFilter::AllowList(expected));
    }

    #[test]
    fn tool_filter_deny_list() {
        let filter = ToolFilter::parse("!open_in_obsidian,!wikilinks").unwrap();
        assert_eq!(
            ToolFilter::parse(" !open_in_obsidian, wikilinks ").unwrap(),
            filter
        );
        let expected: HashSet<String> = ["open_in_obsidian", "wikilinks"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(filter, ToolFilter::DenyList(expected));
        let disabled = filter.disabled_tools();
        assert_eq!(disabled.len(), 2);
        assert!(disabled.contains("open_in_obsidian"));
        assert!(disabled.contains("wikilinks"));
    }

    #[test]
    fn tool_filter_unknown_single_word_errors() {
        let result = ToolFilter::parse("nonexistent");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("Valid profiles"));
    }

    #[test]
    fn tool_filter_deny_list_with_unknown_tool() {
        let filter = ToolFilter::parse("!fake_tool,!note_read").unwrap();
        let disabled = filter.disabled_tools();
        assert!(disabled.contains("fake_tool"));
        assert!(disabled.contains("note_read"));
    }

    #[test]
    fn tool_filter_accepts_unknown_mcp_names_in_lists() {
        let name = "x".repeat(128);
        for parse in [ToolFilter::parse, ToolFilter::parse_authenticated] {
            let allowed = parse("note_read,Test_1.x-y").unwrap();
            assert!(!allowed.disabled_tools().contains("note_read"));
            assert!(allowed.disabled_tools().contains("note_write"));
            let denied = parse(&format!("!note_read,{name}")).unwrap();
            assert!(denied.disabled_tools().contains("note_read"));
            assert!(denied.disabled_tools().contains(&name));
            assert!(parse(&format!("!note_read,{name}x")).is_err());
        }
    }

    #[test]
    fn tool_filter_headers_require_a_single_decodable_value_when_present() {
        use axum::http::{HeaderMap, HeaderValue};

        for authenticated in [false, true] {
            let parse = |headers: &HeaderMap| ToolFilter::from_headers(headers, authenticated);
            let mut headers = HeaderMap::new();
            assert_eq!(parse(&headers), Ok(ToolFilter::Full));
            headers.append("X-Obsidian-Tools", HeaderValue::from_static("read"));
            assert_eq!(parse(&headers), ToolFilter::parse("read"));
            headers.append("x-obsidian-tools", HeaderValue::from_static("full"));
            assert!(parse(&headers).is_err());
            headers.insert(
                "X-Obsidian-Tools",
                HeaderValue::from_bytes(b"\xff").unwrap(),
            );
            assert!(parse(&headers).is_err());
        }
    }

    #[test]
    fn tool_filter_rejects_malformed_lists_for_all_callers() {
        for raw in [
            "note_read,!note_write",
            "note_read!",
            "!note!read",
            "!!note_delete",
            "!",
            "!,note_delete",
            "!note_delete,!",
            "!note_delete, note_create, !note_write",
            "!note_delete, !note_create, note_write",
            "!note_delete,",
            "! note_delete",
            "!note_delete;note_create",
            "note_read,,search_text",
            "note_read,note write",
        ] {
            assert!(ToolFilter::parse(raw).is_err(), "{raw}");
            assert!(ToolFilter::parse_authenticated(raw).is_err(), "{raw}");
        }
    }

    // ── EmbeddingProvider ─────────────────────────────────────────

    #[test]
    fn embedding_provider_parse_known_values() {
        assert_eq!(
            EmbeddingProvider::parse("local"),
            Some(EmbeddingProvider::Local)
        );
        assert_eq!(
            EmbeddingProvider::parse("api"),
            Some(EmbeddingProvider::Api)
        );
    }

    #[test]
    fn embedding_provider_parse_case_insensitive() {
        assert_eq!(
            EmbeddingProvider::parse("LOCAL"),
            Some(EmbeddingProvider::Local)
        );
        assert_eq!(
            EmbeddingProvider::parse("Api"),
            Some(EmbeddingProvider::Api)
        );
        assert_eq!(
            EmbeddingProvider::parse("API"),
            Some(EmbeddingProvider::Api)
        );
    }

    #[test]
    fn embedding_provider_parse_unknown_returns_none() {
        assert_eq!(EmbeddingProvider::parse("unknown"), None);
        assert_eq!(EmbeddingProvider::parse(""), None);
        assert_eq!(EmbeddingProvider::parse("  "), None);
    }

    #[test]
    fn embedding_provider_as_str_roundtrip() {
        assert_eq!(EmbeddingProvider::Local.as_str(), "local");
        assert_eq!(EmbeddingProvider::Api.as_str(), "api");
        assert_eq!(
            EmbeddingProvider::parse(EmbeddingProvider::Local.as_str()),
            Some(EmbeddingProvider::Local)
        );
        assert_eq!(
            EmbeddingProvider::parse(EmbeddingProvider::Api.as_str()),
            Some(EmbeddingProvider::Api)
        );
    }

    // ── vault_slug ────────────────────────────────────────────────

    #[test]
    fn vault_slug_unix_path() {
        let path = Path::new("/Users/me/Dropbox/MyVault");
        assert_eq!(vault_slug(path), "Users-me-Dropbox-MyVault");
    }

    #[test]
    fn vault_slug_windows_style_path() {
        let path = Path::new("C:\\Users\\me\\Vault");
        assert_eq!(vault_slug(path), "C-Users-me-Vault");
    }

    #[test]
    fn vault_slug_windows_extended_path() {
        let path = Path::new(r"\\?\C:\Users\me\Vault");
        assert_eq!(vault_slug(path), "C-Users-me-Vault");
    }

    #[test]
    fn vault_slug_replaces_filename_invalid_chars() {
        let path = Path::new(r"/Users/me/Bad:Name?*");
        assert_eq!(vault_slug(path), "Users-me-Bad-Name--");
    }

    #[test]
    fn vault_slug_strips_leading_slash() {
        let path = Path::new("/a/b/c");
        assert_eq!(vault_slug(path), "a-b-c");
    }

    #[test]
    fn vault_slug_root_path() {
        let path = Path::new("/");
        assert_eq!(vault_slug(path), "");
    }

    #[test]
    fn vault_slug_no_truncation_under_limit() {
        // 50-char segment x2 + 1 separator = 101 chars, well under 200
        let segment = "a".repeat(50);
        let raw = format!("/{segment}/{segment}");
        let path = Path::new(&raw);
        let slug = vault_slug(path);
        assert_eq!(slug.len(), 101);
        assert!(slug.len() < SLUG_MAX_LEN);
    }

    #[test]
    fn vault_slug_exactly_200_chars() {
        // `/` + 200 chars → strip leading `/` → 200-char slug
        let segment = "x".repeat(SLUG_MAX_LEN);
        let raw = format!("/{segment}");
        let path = Path::new(&raw);
        let slug = vault_slug(path);
        assert_eq!(slug.len(), SLUG_MAX_LEN);
        assert!(!slug.contains('-'), "no hash suffix for exactly 200 chars");
    }

    #[test]
    fn vault_slug_long_path_truncation() {
        let segment = "a".repeat(250);
        let raw = format!("/{segment}");
        let path = Path::new(&raw);
        let slug = vault_slug(path);
        // 200 truncated + '-' + 8-char hash = 209
        assert_eq!(slug.len(), SLUG_MAX_LEN + 1 + SLUG_HASH_SUFFIX_LEN);
        assert!(slug[SLUG_MAX_LEN..].starts_with('-'));
    }

    #[test]
    fn vault_slug_long_path_deterministic() {
        let segment = "a".repeat(250);
        let raw = format!("/{segment}");
        let path = Path::new(&raw);
        assert_eq!(vault_slug(path), vault_slug(path));
    }

    #[test]
    fn vault_slug_special_chars_preserved() {
        let path = Path::new("/Users/me/My Vault (2)");
        let slug = vault_slug(path);
        assert_eq!(slug, "Users-me-My Vault (2)");
    }
}
