//! Text, regex, tag, and frontmatter search tools across vault notes.

use rmcp::model::{CallToolResult, ContentBlock, ErrorCode};
use schemars::JsonSchema;
use serde::Deserialize;

#[cfg(all(test, any(unix, has_embeddings)))]
use crate::config::SemanticMode;
use crate::daemon::protocol;
use crate::error::{VaultError, VaultResult};
use crate::models::{SearchField, SemanticPage};
use crate::vault::Vault;
pub(super) use crate::vault::search_utils::LexicalResult;
use crate::vault::search_utils::SnippetBudget;

use super::SemanticRuntime;

const MAX_RESULTS_CAP: usize = 200;
const MAX_CONTEXT_LEN_CAP: usize = 2000;

/// Keep MCP-only options outside the public Rust parameter structs.
#[derive(Deserialize, JsonSchema)]
pub(super) struct SearchInput<T> {
    #[serde(flatten)]
    params: T,
    /// Select the first N matches per file in source order.
    /// Must be positive. By default, include all matches within the response limits.
    #[schemars(range(min = 1))]
    max_matches_per_file: Option<usize>,
    /// Share touching or overlapping contexts and put later positions in `also`.
    /// Limits count individual matches before grouping. Ignored at zero context.
    #[serde(default)]
    group_matches: bool,
}

impl<T> From<T> for SearchInput<T> {
    fn from(params: T) -> Self {
        Self {
            params,
            max_matches_per_file: None,
            group_matches: false,
        }
    }
}

fn snippet_budget(
    context_length: Option<usize>,
    max_matches_per_file: Option<usize>,
) -> Result<SnippetBudget, rmcp::ErrorData> {
    if max_matches_per_file == Some(0) {
        return Err(rmcp::ErrorData::invalid_params(
            "max_matches_per_file must be a positive integer",
            None,
        ));
    }
    Ok(SnippetBudget::bounded(
        context_length.unwrap_or(100).min(MAX_CONTEXT_LEN_CAP),
        max_matches_per_file,
    ))
}

fn lexical_result(
    snippets: &SnippetBudget,
    result: VaultResult<Vec<LexicalResult>>,
) -> Result<CallToolResult, rmcp::ErrorData> {
    // RMCP suppresses a cancelled reply. Report a failed invocation without
    // serializing partial results or logging a protocol error.
    if snippets.is_cancelled() {
        return Ok(CallToolResult::error(vec![ContentBlock::text(
            "Search cancelled",
        )]));
    }
    let hits = result.map_err(|error| match error.lexical_input_hint() {
        Some(hint) => rmcp::ErrorData::invalid_params(hint, None),
        None => error.into(),
    })?;
    // Indenting nested positions can outweigh the context saved on short notes.
    if hits.iter().any(LexicalResult::has_grouped_matches) {
        let text = serde_json::to_string(&hits)
            .map_err(|error| VaultError::Other(format!("JSON serialization failed: {error}")))?;
        return super::output::with_text(&super::output::Results { results: hits }, text);
    }
    super::output::results(hits)
}

// ── search_text ─────────────────────────────────────────────────────

#[derive(Deserialize, JsonSchema, Default)]
pub struct SearchTextParams {
    /// Use a few keywords or an indexed expression such as `cache AND expiry`.
    /// Apostrophes, parentheses and colons can change or invalidate the expression.
    /// Without the index, the whole query is a literal substring.
    pub query: String,
    /// Characters of context around each match (default: 100).
    #[serde(default)]
    pub context_length: Option<usize>,
    /// Maximum number of file results to return (default: 20).
    #[serde(default)]
    pub max_results: Option<usize>,
    /// Allow one edit in indexed text terms. Ignored for literal search. Default: false.
    #[serde(default)]
    pub fuzzy: Option<bool>,
    /// Default fields for unqualified indexed terms. Ignored for literal search.
    /// Allowed values: `title`, `headings`, `tags`, `body`, `frontmatter`.
    #[serde(default)]
    pub fields: Option<Vec<SearchField>>,
}

pub async fn search_text(
    vault: &Vault,
    params: SearchTextParams,
) -> Result<CallToolResult, rmcp::ErrorData> {
    search_text_with_snippets(vault, params.into(), || false).await
}

pub(super) async fn search_text_with_snippets(
    vault: &Vault,
    input: SearchInput<SearchTextParams>,
    is_cancelled: impl Fn() -> bool + Send + Sync + 'static,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let params = input.params;
    let snippets = snippet_budget(params.context_length, input.max_matches_per_file)?
        .group_matches(input.group_matches)
        .cancel_if(is_cancelled);
    let max_results = params.max_results.unwrap_or(20).min(MAX_RESULTS_CAP);
    let fuzzy = params.fuzzy.unwrap_or(false);

    let fields = params.fields.as_deref();
    let results = vault
        .search_text_with_limit(&params.query, snippets.clone(), max_results, fuzzy, fields)
        .await;
    lexical_result(&snippets, results)
}

// ── search_regex ────────────────────────────────────────────────────

#[derive(Deserialize, JsonSchema, Default)]
pub struct SearchRegexParams {
    /// Regular expression pattern to search for.
    pub pattern: String,
    /// Characters of context around each match (default: 100).
    #[serde(default)]
    pub context_length: Option<usize>,
    /// Maximum number of file results to return (default: 20).
    #[serde(default)]
    pub max_results: Option<usize>,
}

pub async fn search_regex(
    vault: &Vault,
    params: SearchRegexParams,
) -> Result<CallToolResult, rmcp::ErrorData> {
    search_regex_with_snippets(vault, params.into(), || false).await
}

pub(super) async fn search_regex_with_snippets(
    vault: &Vault,
    input: SearchInput<SearchRegexParams>,
    is_cancelled: impl Fn() -> bool + Send + Sync + 'static,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let params = input.params;
    let snippets = snippet_budget(params.context_length, input.max_matches_per_file)?
        .group_matches(input.group_matches)
        .cancel_if(is_cancelled);
    let max_results = params.max_results.unwrap_or(20).min(MAX_RESULTS_CAP);

    let results = vault
        .search_regex_with_limit(&params.pattern, snippets.clone(), max_results)
        .await;
    lexical_result(&snippets, results)
}

// ── search_metadata ─────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum FrontmatterOperator {
    /// Exact equality (or array-contains for list fields).
    #[default]
    Eq,
    /// Substring match for strings; element membership for arrays.
    Contains,
    /// Field exists regardless of value.
    Exists,
}

#[derive(Deserialize, JsonSchema, Default)]
pub struct SearchMetadataParams {
    /// Type of metadata search: `"tag"` to find notes by tag, or `"frontmatter"` to query by frontmatter field.
    #[serde(rename = "type")]
    pub search_type: String,
    /// Tag to search for (without the `#` prefix). Required when type is `"tag"`.
    #[serde(default)]
    pub tag: Option<String>,
    /// If true, also match nested tags (e.g. `inbox` matches `inbox/read`). Default: true. Only used when type is `"tag"`.
    #[serde(default)]
    pub include_nested: Option<bool>,
    /// Frontmatter field name to query. Required when type is `"frontmatter"`.
    #[serde(default)]
    pub field: Option<String>,
    /// Value to compare against. Required for `eq` and `contains` operators;
    /// ignored for `exists`. Pass arrays and objects directly; a JSON-encoded
    /// string is compared as a literal string. Only used when type is `"frontmatter"`.
    #[serde(
        default,
        deserialize_with = "crate::tools::deserialize_optional_json_value"
    )]
    #[schemars(schema_with = "crate::tools::json_value_schema")]
    pub value: Option<serde_json::Value>,
    /// Comparison operator (default: `eq`). Only used when type is `"frontmatter"`.
    #[serde(default)]
    pub operator: Option<FrontmatterOperator>,
}

pub async fn search_metadata(
    vault: &Vault,
    params: SearchMetadataParams,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let search_type = params.search_type.as_str();

    if search_type.eq_ignore_ascii_case("tag") {
        search_metadata_tag(vault, &params).await
    } else if search_type.eq_ignore_ascii_case("frontmatter") {
        search_metadata_frontmatter(vault, &params).await
    } else {
        Err(rmcp::ErrorData::new(
            ErrorCode::INVALID_PARAMS,
            format!("Unknown type '{search_type}'. Valid values: \"tag\", \"frontmatter\""),
            None::<serde_json::Value>,
        ))
    }
}

async fn search_metadata_tag(
    vault: &Vault,
    params: &SearchMetadataParams,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let tag = params.tag.as_deref().ok_or_else(|| {
        rmcp::ErrorData::new(
            ErrorCode::INVALID_PARAMS,
            "'tag' is required when type is \"tag\"",
            None::<serde_json::Value>,
        )
    })?;
    let tag = tag.strip_prefix('#').unwrap_or(tag).to_owned();
    let include_nested = params.include_nested.unwrap_or(true);

    let results = vault
        .catalog_work(move |vault| {
            if include_nested {
                vault.search_by_tag_prefix(&tag)
            } else {
                vault.search_by_tag(&tag)
            }
        })
        .await?;

    super::output::results(results)
}

async fn search_metadata_frontmatter(
    vault: &Vault,
    params: &SearchMetadataParams,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let field = params
        .field
        .as_deref()
        .ok_or_else(|| {
            rmcp::ErrorData::new(
                ErrorCode::INVALID_PARAMS,
                "'field' is required when type is \"frontmatter\"",
                None::<serde_json::Value>,
            )
        })?
        .to_owned();
    let operator = params.operator.clone().unwrap_or_default();

    let results = match operator {
        FrontmatterOperator::Exists => {
            vault
                .catalog_work(move |vault| vault.search_frontmatter_exists(&field))
                .await?
        }
        FrontmatterOperator::Eq | FrontmatterOperator::Contains => {
            let contains = matches!(operator, FrontmatterOperator::Contains);
            let value = params.value.clone().ok_or_else(|| {
                let name = if contains { "contains" } else { "eq" };
                rmcp::ErrorData::new(
                    ErrorCode::INVALID_PARAMS,
                    format!("'value' is required for '{name}' operator"),
                    None::<serde_json::Value>,
                )
            })?;
            vault
                .catalog_work(move |vault| {
                    if contains {
                        vault.search_frontmatter_contains(&field, &value)
                    } else {
                        vault.search_frontmatter(&field, &value)
                    }
                })
                .await?
        }
    };

    super::output::results(results)
}

// ── search_semantic ──────────────────────────────────────────────────

#[cfg(has_embeddings)]
const DEFAULT_PREFETCH_COUNT: usize = 50;

#[derive(Deserialize, JsonSchema, Default)]
pub struct SearchSemanticParams {
    /// Ask a natural-language question. With lexical_prefetch=true, use
    /// search_text keywords or query syntax instead (for example, "cache expire").
    pub query: String,
    /// Number of notes to return (default: 10). Use top_k or max_results, never both.
    #[serde(default, alias = "max_results")]
    pub top_k: Option<usize>,
    /// If true, include the full note content in each result. Default: false.
    #[serde(default)]
    pub include_content: Option<bool>,
    /// When true, first retrieves top candidates via BM25 lexical search,
    /// then re-ranks by combining lexical and semantic scores. Only lexical
    /// candidates are eligible; paraphrases without keyword overlap can be
    /// omitted. Requires both Tantivy and embeddings. Default: false.
    #[serde(default)]
    pub lexical_prefetch: Option<bool>,
    /// Blending weight for hybrid re-ranking: `alpha * BM25 + (1-alpha) * semantic`.
    /// Only used when `lexical_prefetch` is true. Lower values favor semantic similarity.
    /// Overrides `OBSIDIAN_SEMANTIC_ALPHA` for this query. Range: 0.0–1.0, default: 0.25.
    #[serde(default)]
    pub alpha: Option<f32>,
}

pub(super) type SemanticSearchResult = crate::models::SemanticNoteResult;

pub async fn search_semantic(
    vault: &Vault,
    params: SearchSemanticParams,
    default_alpha: f32,
    runtime: &SemanticRuntime,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let top_k = params.top_k.unwrap_or(10).min(MAX_RESULTS_CAP);
    let include_content = params.include_content.unwrap_or(false);
    let lexical_prefetch = params.lexical_prefetch.unwrap_or(false);
    let alpha = params.alpha.unwrap_or(default_alpha).clamp(0.0, 1.0);

    if vault.is_remote() && runtime.mode == crate::config::SemanticMode::Daemon {
        return Err(rmcp::ErrorData::new(
            ErrorCode::INVALID_REQUEST,
            "SFTP vaults do not support the shared semantic daemon",
            None::<serde_json::Value>,
        ));
    }
    let local = || {
        search_semantic_local(
            vault,
            &params.query,
            top_k,
            include_content,
            lexical_prefetch,
            alpha,
        )
    };
    let results = if vault.is_remote() || runtime.uses_local_backend() {
        local().await
    } else {
        let result = search_semantic_daemon(
            vault,
            &params,
            top_k,
            include_content,
            lexical_prefetch,
            alpha,
            runtime,
        )
        .await;
        // A concurrent fallback affects later searches. Only this call's own
        // outage may switch it to the local backend.
        if let Err(error) = &result
            && (runtime.daemon_client.is_some() || runtime.pending_daemon_bootstrap.is_some())
            && local_backend_available(vault)
            && runtime.activate_local_fallback(error)
        {
            local().await
        } else {
            result
        }
    };
    let results = match results {
        Ok(results) => results,
        Err(error) => {
            if lexical_prefetch && let Some(hint) = error.lexical_input_hint() {
                return Err(rmcp::ErrorData::invalid_params(hint, None));
            }
            return Err(if vault.is_authenticated() {
                authenticated_semantic_tool_error(error)
            } else if vault.is_scoped() {
                scoped_semantic_tool_error(error)
            } else {
                to_semantic_tool_error(error)
            });
        }
    };

    semantic_output(results)
}

fn semantic_output(
    mut page: SemanticPage<SemanticSearchResult>,
) -> Result<CallToolResult, rmcp::ErrorData> {
    page.coverage = page.coverage.filter(|c| c.vector_notes < c.total_notes);
    // Keep the original result array in the first text block.
    let text = serde_json::to_string_pretty(&page.results)
        .map_err(|error| VaultError::Other(format!("JSON serialization failed: {error}")))?;
    let mut output = super::output::with_text(&page, text)?;
    if let Some(coverage) = page.coverage {
        output.content.push(ContentBlock::text(format!(
            "Incomplete semantic index. {} of {} visible notes were searchable by meaning.",
            coverage.vector_notes, coverage.total_notes
        )));
    }
    Ok(output)
}

async fn search_semantic_daemon(
    vault: &Vault,
    params: &SearchSemanticParams,
    top_k: usize,
    include_content: bool,
    lexical_prefetch: bool,
    alpha: f32,
    runtime: &SemanticRuntime,
) -> VaultResult<SemanticPage<SemanticSearchResult>> {
    if runtime.uses_local_backend() {
        return Err(VaultError::DaemonUnavailable(
            "local fallback is already selected".into(),
        ));
    }
    let client = runtime.resolve_daemon_client().await?;
    runtime.ensure_daemon_health().await?;
    let handle = runtime
        .attachments
        .handle(vault, client, &runtime.local_fallback_active, None)
        .await?;
    let allowed_paths = vault
        .catalog_work(|vault| Ok(vault.indexed_paths()))
        .await?;
    let hybrid = lexical_prefetch.then_some((runtime.prefetch_count.max(top_k), alpha));
    let query = async |attachment: &crate::client::semantic_daemon::VaultAttachment| {
        client
            .search(
                attachment,
                &params.query,
                top_k,
                include_content,
                Some(&allowed_paths),
                hybrid,
            )
            .await
    };
    let mut daemon_result = match query(&handle).await {
        Err(VaultError::DaemonRpc {
            code: protocol::ERR_VAULT_NOT_ATTACHED,
            ..
        }) => {
            let replacement = runtime
                .attachments
                .handle(
                    vault,
                    client,
                    &runtime.local_fallback_active,
                    Some(&handle.result.attachment_id),
                )
                .await?;
            query(&replacement).await?
        }
        result => result?,
    };

    let allowed_paths = allowed_paths
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    if daemon_result.results.len() > top_k {
        return Err(VaultError::DaemonProtocol(
            "semantic daemon returned more notes than requested".into(),
        ));
    }
    if let Some(coverage) = &mut daemon_result.coverage {
        if daemon_result.results.len() > coverage.vector_notes
            || coverage.vector_notes > coverage.total_notes
            || coverage.total_notes > allowed_paths.len()
        {
            return Err(VaultError::DaemonProtocol(
                "semantic daemon returned inconsistent coverage".into(),
            ));
        }
        // The MCP catalog can already include notes the daemon has not seen.
        coverage.total_notes = allowed_paths.len();
    }
    let mut seen = std::collections::HashSet::new();
    for hit in &daemon_result.results {
        if !allowed_paths.contains(&hit.path) || !seen.insert(hit.path.as_str()) {
            return Err(VaultError::DaemonProtocol(
                "semantic daemon returned duplicate notes or a note outside the requested scope"
                    .into(),
            ));
        }
    }
    for hit in &daemon_result.results {
        vault
            .check_result_revision(std::path::Path::new(&hit.path), &hit.source_revision)
            .await?;
    }
    Ok(daemon_result.map(SemanticSearchResult::from))
}

#[cfg(has_embeddings)]
async fn search_semantic_local(
    vault: &Vault,
    query: &str,
    top_k: usize,
    include_content: bool,
    lexical_prefetch: bool,
    alpha: f32,
) -> VaultResult<SemanticPage<SemanticSearchResult>> {
    let storage = vault.storage().await?;
    let scoring_vault = vault.clone();
    let scoring_query = query.to_owned();
    let SemanticPage {
        results: hits,
        coverage,
    } = tokio::task::spawn_blocking(move || {
        if !scoring_vault.is_authenticated() {
            scoring_vault.activate_embeddings();
        }
        if lexical_prefetch {
            scoring_vault.search_hybrid_ranked(
                &scoring_query,
                top_k,
                DEFAULT_PREFETCH_COUNT.max(top_k),
                alpha,
            )
        } else {
            scoring_vault.search_semantic_ranked(&scoring_query, top_k)
        }
    })
    .await
    .map_err(|error| {
        VaultError::Other(format!("local semantic search worker failed: {error}"))
    })??;
    let timeout = if vault.is_remote() {
        Some(crate::config::source::SftpSettings::from_env()?.timeout)
    } else {
        None
    };
    if vault.is_authenticated() {
        for hit in &hits {
            vault
                .check_result_revision(&hit.path, hit.source_revision())
                .await?;
        }
    }
    let results = if vault.is_scoped() {
        crate::vault::semantic_results::render_many_authorized(vault, hits, query, include_content)
            .await?
    } else {
        crate::vault::semantic_results::render_many_source(
            &storage,
            hits,
            query,
            include_content,
            timeout,
        )
        .await?
    };
    // Source context acquisition may discover that the authority which admitted
    // these observations has changed. Ordinary outages can still return hits.
    vault.require_semantic_catalog_async().await?;
    for result in &results {
        vault
            .check_result_revision(&result.path, &result.source_revision)
            .await?;
    }
    Ok(SemanticPage { results, coverage })
}

#[cfg(not(has_embeddings))]
async fn search_semantic_local(
    _vault: &Vault,
    _query: &str,
    _top_k: usize,
    _include_content: bool,
    _lexical_prefetch: bool,
    _alpha: f32,
) -> VaultResult<SemanticPage<SemanticSearchResult>> {
    Err(VaultError::Embedding(
        "Semantic search is not available. Rebuild with --features embeddings or --features embeddings-api".to_string(),
    ))
}

fn local_backend_available(vault: &Vault) -> bool {
    #[cfg(has_embeddings)]
    {
        vault.embeddings_configured()
    }
    #[cfg(not(has_embeddings))]
    {
        let _ = vault;
        false
    }
}

fn to_semantic_tool_error(err: VaultError) -> rmcp::ErrorData {
    match err {
        VaultError::Embedding(message) => rmcp::ErrorData::new(
            ErrorCode::INVALID_REQUEST,
            message,
            None::<serde_json::Value>,
        ),
        VaultError::DaemonRpc {
            code,
            message,
            data,
        } if code == protocol::ERR_VAULT_NOT_READY => {
            rmcp::ErrorData::new(ErrorCode::INVALID_REQUEST, message, data)
        }
        other => other.into(),
    }
}

fn scoped_semantic_tool_error(error: VaultError) -> rmcp::ErrorData {
    if matches!(error, VaultError::EmbeddingInputTooLong { .. }) {
        return error.into();
    }
    tracing::warn!(%error, "scoped semantic search failed");
    rmcp::ErrorData::new(
        ErrorCode::INTERNAL_ERROR,
        "Semantic memory search is unavailable; inspect local service diagnostics.",
        None::<serde_json::Value>,
    )
}

pub(crate) fn authenticated_semantic_tool_error(error: VaultError) -> rmcp::ErrorData {
    if matches!(
        error,
        VaultError::EmbeddingInputTooLong { .. }
            | VaultError::AccessDenied { .. }
            | VaultError::Authorization(_)
            | VaultError::SourceChanged { .. }
    ) {
        return error.into();
    }
    if matches!(
        error,
        VaultError::Storage {
            kind: crate::error::StorageErrorKind::Warming,
            ..
        }
    ) {
        return rmcp::ErrorData::new(
            ErrorCode::INVALID_REQUEST,
            "Semantic search is warming; retry shortly",
            Some(serde_json::json!({"code": "semantic_warming"})),
        );
    }
    rmcp::ErrorData::new(
        ErrorCode::INTERNAL_ERROR,
        "Semantic search is unavailable; contact the vault owner",
        Some(serde_json::json!({"code": "semantic_unavailable"})),
    )
}

// ── tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::path::Path;
    #[cfg(unix)]
    use std::path::PathBuf;

    use super::*;
    #[cfg(has_embeddings)]
    use crate::config::EmbeddingProvider;
    use crate::test_helpers::{create_test_vault, extract_text, tantivy_config, test_config};
    #[cfg(unix)]
    use crate::{
        client::semantic_daemon::{DaemonConnectPolicy, SemanticDaemonClient},
        daemon::server::IpcEndpoint,
    };
    use serde_json::json;
    #[cfg(unix)]
    use tokio::io::{AsyncWriteExt, BufReader};

    #[test]
    fn authenticated_semantic_errors_use_the_captured_failure_without_a_live_status_lookup() {
        let warming = authenticated_semantic_tool_error(VaultError::storage(
            "search",
            "",
            crate::error::StorageErrorKind::Warming,
            "authorized semantic corpus is warming",
        ));
        assert_eq!(warming.data.unwrap()["code"], "semantic_warming");
        let provider = authenticated_semantic_tool_error(VaultError::EmbeddingRequest {
            message: "synthetic-provider-private-detail".into(),
            retryable: true,
            retry_after: None,
        });
        let text = serde_json::to_string(&provider).unwrap();
        assert_eq!(provider.data.unwrap()["code"], "semantic_unavailable");
        assert!(!text.contains("synthetic-provider-private-detail"));
    }

    #[test]
    fn scoped_semantic_failures_do_not_expose_source_inventory_or_other_audiences() {
        let error = super::scoped_semantic_tool_error(crate::error::VaultError::Embedding(
            "not ready (17/23, 6 pending): failed Organize/People/another-dm/private-title.md"
                .into(),
        ));
        let response = serde_json::to_string(&error).unwrap();
        for forbidden in ["17/23", "6 pending", "another-dm", "private-title"] {
            assert!(!response.contains(forbidden), "{response}");
        }
        let input_error =
            super::scoped_semantic_tool_error(crate::error::VaultError::EmbeddingInputTooLong {
                tokens: 12,
                max_tokens: 10,
            });
        assert!(input_error.message.contains("12 tokens"));
    }

    #[cfg(unix)]
    fn inspected_runtime(socket_path: PathBuf, mode: SemanticMode) -> SemanticRuntime {
        let client = SemanticDaemonClient::with_health(
            IpcEndpoint::UnixSocket(socket_path),
            DaemonConnectPolicy::default(),
            protocol::HealthResult {
                daemon_version: env!("CARGO_PKG_VERSION").into(),
                daemon_api_version: protocol::DAEMON_API_VERSION,
                pid: 1,
                status: "ok".into(),
                uptime_ms: 1,
                model_name: "test-model".into(),
                semantic_home: "/tmp/semantic".into(),
                capabilities: protocol::semantic_capabilities(),
            },
        );
        SemanticRuntime {
            mode,
            pending_daemon_bootstrap: None,
            daemon_client: Some(client),
            daemon_unavailable_reason: None,
            prefetch_count: 50,
            attachments: Default::default(),
            local_fallback_active: Default::default(),
            daemon_health_pending: Default::default(),
        }
    }

    #[cfg(unix)]
    fn start_prefetch_capture_server(socket_path: PathBuf) -> tokio::task::JoinHandle<usize> {
        tokio::spawn(async move {
            if socket_path.exists() {
                let _ = std::fs::remove_file(&socket_path);
            }
            let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind unix socket");
            let mut captured_prefetch = 0usize;

            for _ in 0..2 {
                let (stream, _) = listener.accept().await.expect("accept client");
                let (reader, mut writer) = tokio::io::split(stream);
                let mut reader = BufReader::new(reader);
                let request =
                    crate::test_daemon_rpc::scoped_request(&mut reader, &mut writer).await;
                let id = request
                    .get("id")
                    .cloned()
                    .expect("request should include id");
                let method = request
                    .get("method")
                    .and_then(serde_json::Value::as_str)
                    .expect("request should include method");

                let response = match method {
                    "ensure_vault" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "vault_id": "test-vault",
                            "scope_id": "scope", "attachment_id": "holder",
                            "ready": true,
                            "watch_enabled": true,
                            "model_name": "BAAI/bge-small-en-v1.5"
                        }
                    }),
                    "search_hybrid" => {
                        captured_prefetch = request
                            .get("params")
                            .and_then(|params| params.get("prefetch"))
                            .and_then(serde_json::Value::as_u64)
                            .expect("search_hybrid should include prefetch")
                            as usize;
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "results": []
                            }
                        })
                    }
                    other => panic!("unexpected method in daemon test server: {other}"),
                };

                writer
                    .write_all(
                        format!(
                            "{}\n",
                            serde_json::to_string(&response).expect("serialize response")
                        )
                        .as_bytes(),
                    )
                    .await
                    .expect("write response");
                writer.flush().await.expect("flush response");
            }

            captured_prefetch
        })
    }

    #[cfg(unix)]
    fn start_semantic_filter_server(
        socket_path: PathBuf,
        filtered_path: &'static str,
        raw_note: String,
        coverage: serde_json::Value,
    ) -> tokio::task::JoinHandle<usize> {
        let source_revision = crate::vault::source::source_revision(&raw_note);
        let source_bytes = raw_note.len();
        let body_start = source_bytes - crate::vault::frontmatter::get_body(&raw_note).len();
        let snippet = "Rust is a systems language.";
        let snippet_start = raw_note.find(snippet).unwrap();
        tokio::spawn(async move {
            if socket_path.exists() {
                let _ = std::fs::remove_file(&socket_path);
            }
            let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind unix socket");
            let mut captured_top_k = 0usize;

            for _ in 0..2 {
                let (stream, _) = listener.accept().await.expect("accept client");
                let (reader, mut writer) = tokio::io::split(stream);
                let mut reader = BufReader::new(reader);
                let request =
                    crate::test_daemon_rpc::scoped_request(&mut reader, &mut writer).await;
                let id = request
                    .get("id")
                    .cloned()
                    .expect("request should include id");
                let method = request
                    .get("method")
                    .and_then(serde_json::Value::as_str)
                    .expect("request should include method");

                let response = match method {
                    "ensure_vault" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "vault_id": "test-vault",
                            "scope_id": "scope", "attachment_id": "holder",
                            "ready": true,
                            "watch_enabled": true,
                            "model_name": "BAAI/bge-small-en-v1.5"
                        }
                    }),
                    "search_semantic" => {
                        let allowed = request["params"]["allowed_paths"]
                            .as_array()
                            .expect("path scope");
                        assert!(allowed.iter().any(|path| path == "rust.md"));
                        assert!(!allowed.iter().any(|path| path == filtered_path));
                        captured_top_k = request
                            .get("params")
                            .and_then(|params| params.get("top_k"))
                            .and_then(serde_json::Value::as_u64)
                            .expect("search_semantic should include top_k")
                            as usize;
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "coverage": coverage,
                                "results": [
                                    {
                                        "path": "rust.md",
                                        "title": "rust",
                                        "score": 0.9,
                                        "tags": ["lang", "systems"],
                                        "source_revision": source_revision,
                                        "source_bytes": source_bytes,
                                        "source_status": "current",
                                        "evidence": {
                                            "scope": "note",
                                            "cosine_similarity": 0.9,
                                            "range": {"start_byte":body_start,"end_byte":source_bytes},
                                            "heading_path": []
                                        },
                                        "snippet": snippet,
                                        "preview": {
                                            "range": {"start_byte":snippet_start,"end_byte":snippet_start + snippet.len()},
                                            "complete_evidence": false
                                        },
                                        "content": null,
                                        "subpath": null
                                    }
                                ]
                            }
                        })
                    }
                    other => panic!("unexpected method in daemon test server: {other}"),
                };

                writer
                    .write_all(
                        format!(
                            "{}\n",
                            serde_json::to_string(&response).expect("serialize response")
                        )
                        .as_bytes(),
                    )
                    .await
                    .expect("write response");
                writer.flush().await.expect("flush response");
            }

            captured_top_k
        })
    }

    #[cfg(all(unix, has_embeddings))]
    fn start_semantic_not_ready_server(socket_path: PathBuf) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            if socket_path.exists() {
                let _ = std::fs::remove_file(&socket_path);
            }
            let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind unix socket");

            for _ in 0..2 {
                let (stream, _) = listener.accept().await.expect("accept client");
                let (reader, mut writer) = tokio::io::split(stream);
                let mut reader = BufReader::new(reader);
                let request =
                    crate::test_daemon_rpc::scoped_request(&mut reader, &mut writer).await;
                let id = request
                    .get("id")
                    .cloned()
                    .expect("request should include id");
                let method = request
                    .get("method")
                    .and_then(serde_json::Value::as_str)
                    .expect("request should include method");

                let response = match method {
                    "ensure_vault" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "vault_id": "warming-vault",
                            "scope_id": "scope", "attachment_id": "holder",
                            "ready": false,
                            "watch_enabled": true,
                            "model_name": "test-model",
                            "phase": "warming",
                            "indexed_notes": 1,
                            "total_notes": 4,
                            "pending_notes": 3
                        }
                    }),
                    "search_semantic" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": protocol::ERR_VAULT_NOT_READY,
                            "message": "semantic index is warming; retry the query shortly",
                            "data": {
                                "phase": "warming",
                                "ready": false,
                                "indexed_notes": 1,
                                "total_notes": 4,
                                "pending_notes": 3
                            }
                        }
                    }),
                    other => panic!("unexpected method in daemon test server: {other}"),
                };

                writer
                    .write_all(
                        format!(
                            "{}\n",
                            serde_json::to_string(&response).expect("serialize response")
                        )
                        .as_bytes(),
                    )
                    .await
                    .expect("write response");
                writer.flush().await.expect("flush response");
            }
        })
    }

    async fn setup_search_vault() -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());

        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(
                Path::new("rust.md"),
                "---\ntags: [lang, systems]\nstatus: stable\n---\n# Rust\nRust is a systems language.\n",
            )
            .await
            .unwrap();
        vault
            .write_note(
                Path::new("python.md"),
                "---\ntags: [lang, scripting]\nstatus: in progress\n---\n# Python\nPython is dynamic.\n",
            )
            .await
            .unwrap();
        vault
            .write_note(
                Path::new("notes.md"),
                "# Notes\nSome random notes about #inbox stuff.\n\n#inbox/read #inbox/todo\n",
            )
            .await
            .unwrap();
        vault
            .write_note(
                Path::new("empty.md"),
                "# Empty\nNothing interesting here.\n",
            )
            .await
            .unwrap();

        (dir, vault)
    }

    #[cfg(unix)]
    async fn setup_excluded_search_vault() -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        std::fs::create_dir_all(dir.path().join("Archive")).unwrap();
        std::fs::write(
            dir.path().join("Archive/hidden.md"),
            "# Hidden\nThis excluded note should not be visible.\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("rust.md"),
            "---\ntags: [lang, systems]\n---\n# Rust\nRust is a systems language.\n",
        )
        .unwrap();

        let mut config = test_config(dir.path());
        config.exclude_patterns = vec!["Archive/".into()];
        let vault = Vault::open(&config).await.unwrap();

        (dir, vault)
    }

    // ── search_text ─────────────────────────────────────────────────

    #[tokio::test]
    async fn malformed_index_queries_provide_literal_search_guidance_without_echoing_input() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("note.md"), "job::enqueue").unwrap();
        let vault = Vault::open(&tantivy_config(directory.path()))
            .await
            .unwrap();
        for params in [
            SearchTextParams {
                query: "private::job".into(),
                ..Default::default()
            },
            SearchTextParams {
                query: "[private]".into(),
                fuzzy: Some(true),
                ..Default::default()
            },
            SearchTextParams {
                query: "private:job".into(),
                fields: Some(vec![SearchField::Body]),
                ..Default::default()
            },
            SearchTextParams {
                query: "*^2".into(),
                ..Default::default()
            },
            SearchTextParams {
                query: "body:*".into(),
                ..Default::default()
            },
            SearchTextParams {
                query: "private OR path:(* OR job)^2".into(),
                ..Default::default()
            },
            SearchTextParams {
                query: "private OR (*^2)".into(),
                fuzzy: Some(true),
                ..Default::default()
            },
            SearchTextParams {
                query: "job AND + *".into(),
                ..Default::default()
            },
            SearchTextParams {
                query: "/ready OR *^2".into(),
                ..Default::default()
            },
            SearchTextParams {
                query: "private (job)*^2".into(),
                ..Default::default()
            },
            SearchTextParams {
                query: "private job^2*^2".into(),
                ..Default::default()
            },
        ] {
            let error = search_text(&vault, params).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
            assert!(error.message.contains("search_regex"));
            assert!(!format!("{error:?}").contains("private"));
        }
        let quoted = SearchTextParams {
            query: "\"job::enqueue\"".into(),
            ..Default::default()
        };
        let result = search_text(&vault, quoted).await.unwrap();
        let hit = &result.structured_content.unwrap()["results"][0];
        assert_eq!(hit["path"], "note.md");
        assert_eq!(hit["matches"][0]["context"], "job::enqueue");
        for query in [
            "*",
            "(*)^2",
            "job*",
            "/job*",
            "body:/job*",
            "job* NOT\ttest",
            "/job* OR (*)^2",
            "job OR *?test",
            r#""job enq"*"#,
            r#""job *^2" OR /enqueue"#,
        ] {
            let result = search_text(
                &vault,
                SearchTextParams {
                    query: query.into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert_eq!(
                result.structured_content.unwrap()["results"][0]["path"],
                "note.md",
                "{query}"
            );
        }
    }

    #[tokio::test]
    async fn search_text_finds_match() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_text(
            &vault,
            SearchTextParams {
                query: "systems".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("rust.md"));
        assert!(!text.contains("python.md"));
    }

    #[tokio::test]
    async fn search_text_limits_results() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_text(
            &vault,
            SearchTextParams {
                query: "is".into(),
                max_results: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        let parsed: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert_eq!(parsed.len(), 1);
    }

    #[tokio::test]
    async fn grouped_search_reads_once_and_reduces_short_responses() {
        use crate::test_helpers::EXACT_FILE_OPENS;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.md"), "red and red").unwrap();
        for ranked in [false, true] {
            let mut config = test_config(dir.path());
            config.tantivy = ranked;
            let vault = Vault::open(&config).await.unwrap();
            for regex in [false, true] {
                let search = async |group_matches: bool| {
                    EXACT_FILE_OPENS.set(0);
                    let result = if regex {
                        let args = json!({"pattern":"red","group_matches":group_matches});
                        search_regex_with_snippets(
                            &vault,
                            serde_json::from_value(args).unwrap(),
                            || false,
                        )
                        .await
                    } else {
                        let args = json!({"query":"red","group_matches":group_matches});
                        search_text_with_snippets(
                            &vault,
                            serde_json::from_value(args).unwrap(),
                            || false,
                        )
                        .await
                    }
                    .unwrap();
                    assert_eq!(EXACT_FILE_OPENS.get(), 1);
                    result
                };
                let separate = search(false).await;
                let grouped = search(true).await;
                let text = extract_text(&grouped);
                assert!(extract_text(&separate).contains('\n'));
                assert!(!text.contains('\n'));
                assert!(text.len() < extract_text(&separate).len());
                assert!(
                    serde_json::to_vec(&grouped).unwrap().len()
                        < serde_json::to_vec(&separate).unwrap().len()
                );
                let matches = json!([{
                    "line":0,"context":"red and red","match_start":0,"match_end":3,
                    "also":[{"line":0,"match_start":8,"match_end":11}]
                }]);
                // Compare scores within each representation. Parsing a JSON
                // float can round the last bit of the in-memory score.
                let parse = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
                let mut expected = parse(extract_text(&separate));
                expected[0]["matches"] = matches.clone();
                assert_eq!(parse(text), expected);
                let mut expected = separate.structured_content.unwrap();
                expected["results"][0]["matches"] = matches;
                assert_eq!(grouped.structured_content, Some(expected));
            }
        }
    }

    #[tokio::test]
    async fn cancelled_search_stops_between_files_even_without_a_match() {
        use crate::test_helpers::{EXACT_FILE_OPENS, test_config};
        let dir = tempfile::tempdir().unwrap();
        for name in ["first.md", "second.md"] {
            std::fs::write(dir.path().join(name), "needle").unwrap();
        }
        let cancelled = || EXACT_FILE_OPENS.get() > 0;
        for ranked in [false, true] {
            let mut config = test_config(dir.path());
            config.tantivy = ranked;
            let vault = Vault::open(&config).await.unwrap();
            for (regex, group_matches) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                EXACT_FILE_OPENS.set(0);
                let result = if regex {
                    let params = SearchRegexParams {
                        pattern: "absent".into(),
                        ..Default::default()
                    };
                    let mut input = SearchInput::from(params);
                    input.group_matches = group_matches;
                    search_regex_with_snippets(&vault, input, cancelled).await
                } else {
                    let params = SearchTextParams {
                        query: "needle".into(),
                        ..Default::default()
                    };
                    let mut input = SearchInput::from(params);
                    input.group_matches = group_matches;
                    search_text_with_snippets(&vault, input, cancelled).await
                }
                .unwrap();
                assert_eq!(EXACT_FILE_OPENS.get(), 1);
                assert_eq!(result.is_error, Some(true));
                assert!(result.structured_content.is_none());
            }
        }
    }

    #[tokio::test]
    async fn file_limits_bound_search_reads_and_preserve_matches() {
        use crate::test_helpers::{EXACT_FILE_OPENS, test_config};
        let dir = tempfile::tempdir().unwrap();
        for n in 0..205 {
            std::fs::write(dir.path().join(format!("note-{n}.md")), "needle needle").unwrap();
        }
        for ranked in [true, false] {
            let mut config = test_config(dir.path());
            config.tantivy = ranked;
            let vault = Vault::open(&config).await.unwrap();
            for limit in [None, Some(0), Some(1), Some(200), Some(300)] {
                let expected = limit.unwrap_or(20).min(200);
                for (fuzzy, fields) in [
                    (false, None),
                    (true, None),
                    (false, Some(vec![SearchField::Body])),
                ] {
                    EXACT_FILE_OPENS.set(0);
                    let result = search_text(
                        &vault,
                        SearchTextParams {
                            query: "needle".into(),
                            max_results: limit,
                            fuzzy: Some(fuzzy),
                            fields,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                    let output = result.structured_content.unwrap();
                    let hits = output["results"].as_array().unwrap();
                    assert_eq!(hits.len(), expected);
                    assert!(
                        hits.iter()
                            .all(|hit| hit["matches"].as_array().unwrap().len() == 2)
                    );
                    assert_eq!(EXACT_FILE_OPENS.get(), expected);
                }
                EXACT_FILE_OPENS.set(0);
                let result = search_regex(
                    &vault,
                    SearchRegexParams {
                        pattern: "need.e".into(),
                        max_results: limit,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
                assert_eq!(
                    result.structured_content.unwrap()["results"]
                        .as_array()
                        .unwrap()
                        .len(),
                    expected
                );
                assert_eq!(EXACT_FILE_OPENS.get(), expected);
            }
            let no_context = SnippetBudget::bounded(0, None);
            let snippets = SnippetBudget::bounded(10, None);
            EXACT_FILE_OPENS.set(0);
            let hits = vault
                .search_text_with_limit("needle", no_context.clone(), 1, false, None)
                .await
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(EXACT_FILE_OPENS.get(), usize::from(!ranked));

            EXACT_FILE_OPENS.set(0);
            assert!(
                vault
                    .search_regex_with_limit("[", snippets.clone(), 0)
                    .await
                    .is_err()
            );
            if ranked {
                assert!(
                    vault
                        .search_text_with_limit("\"", snippets.clone(), 0, false, None)
                        .await
                        .is_err()
                );
                assert!(
                    vault
                        .search_text_with_limit("\"", snippets, 0, true, None)
                        .await
                        .unwrap()
                        .is_empty()
                );
            }
            assert_eq!(EXACT_FILE_OPENS.get(), 0);
            let all = vault.search_text("needle", 0).await.unwrap();
            assert_eq!(all.len(), if ranked { 200 } else { 205 });
            let first = vault
                .search_text_with_limit("needle", no_context, 1, false, None)
                .await
                .unwrap();
            assert_eq!(first[0].path, all[0].path);
            assert_eq!(vault.search_regex("needle", 0).await.unwrap().len(), 205);
        }
    }

    #[tokio::test]
    async fn search_text_empty_query_returns_empty() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_text(
            &vault,
            SearchTextParams {
                query: String::new(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        let parsed: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert!(parsed.is_empty());
    }

    // ── search_regex ────────────────────────────────────────────────

    #[tokio::test]
    async fn search_regex_valid_pattern() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_regex(
            &vault,
            SearchRegexParams {
                pattern: r"(?i)python".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("python.md"));
    }

    #[tokio::test]
    async fn search_regex_invalid_pattern_returns_error() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_regex(
            &vault,
            SearchRegexParams {
                pattern: "[invalid".into(),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn search_regex_limits_results() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_regex(
            &vault,
            SearchRegexParams {
                pattern: r"\w+".into(),
                max_results: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        let parsed: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert!(parsed.len() <= 2);
    }

    // ── search_metadata (tag) ──────────────────────────────────────

    #[tokio::test]
    async fn search_metadata_tag_exact() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_metadata(
            &vault,
            SearchMetadataParams {
                search_type: "tag".into(),
                tag: Some("inbox".into()),
                include_nested: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("notes.md"));
        let parsed: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert_eq!(parsed.len(), 1);
    }

    #[tokio::test]
    async fn search_metadata_tag_include_nested() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_metadata(
            &vault,
            SearchMetadataParams {
                search_type: "tag".into(),
                tag: Some("inbox".into()),
                include_nested: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("notes.md"));
    }

    #[tokio::test]
    async fn search_metadata_tag_strips_hash_prefix() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_metadata(
            &vault,
            SearchMetadataParams {
                search_type: "tag".into(),
                tag: Some("#lang".into()),
                include_nested: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        let parsed: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert_eq!(parsed.len(), 2);
    }

    #[tokio::test]
    async fn search_metadata_tag_missing_tag_errors() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_metadata(
            &vault,
            SearchMetadataParams {
                search_type: "tag".into(),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_err());
    }

    // ── search_metadata (frontmatter) ───────────────────────────────

    #[tokio::test]
    async fn search_metadata_frontmatter_eq() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_metadata(
            &vault,
            SearchMetadataParams {
                search_type: "frontmatter".into(),
                field: Some("status".into()),
                value: Some(serde_json::json!("stable")),
                operator: Some(FrontmatterOperator::Eq),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("rust.md"));
        let parsed: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert_eq!(parsed.len(), 1);
    }

    #[tokio::test]
    async fn search_metadata_frontmatter_eq_array_contains() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_metadata(
            &vault,
            SearchMetadataParams {
                search_type: "frontmatter".into(),
                field: Some("tags".into()),
                value: Some(serde_json::json!("systems")),
                operator: Some(FrontmatterOperator::Eq),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("rust.md"));
    }

    #[tokio::test]
    async fn search_metadata_frontmatter_contains_substring() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_metadata(
            &vault,
            SearchMetadataParams {
                search_type: "frontmatter".into(),
                field: Some("status".into()),
                value: Some(serde_json::json!("progress")),
                operator: Some(FrontmatterOperator::Contains),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("python.md"));
        let parsed: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert_eq!(parsed.len(), 1);
    }

    #[tokio::test]
    async fn search_metadata_frontmatter_exists() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_metadata(
            &vault,
            SearchMetadataParams {
                search_type: "frontmatter".into(),
                field: Some("status".into()),
                operator: Some(FrontmatterOperator::Exists),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        let parsed: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert_eq!(parsed.len(), 2); // rust.md + python.md
    }

    #[tokio::test]
    async fn search_metadata_frontmatter_exists_missing_field() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_metadata(
            &vault,
            SearchMetadataParams {
                search_type: "frontmatter".into(),
                field: Some("nonexistent".into()),
                operator: Some(FrontmatterOperator::Exists),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        let parsed: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert!(parsed.is_empty());
    }

    #[tokio::test]
    async fn search_metadata_frontmatter_eq_without_value_errors() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_metadata(
            &vault,
            SearchMetadataParams {
                search_type: "frontmatter".into(),
                field: Some("status".into()),
                operator: Some(FrontmatterOperator::Eq),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn search_metadata_preserves_and_matches_explicit_null_value() {
        let missing: SearchMetadataParams = serde_json::from_value(serde_json::json!({
            "type": "frontmatter",
            "field": "status"
        }))
        .unwrap();
        assert!(missing.value.is_none());

        let explicit_null: SearchMetadataParams = serde_json::from_value(serde_json::json!({
            "type": "frontmatter",
            "field": "status",
            "value": null
        }))
        .unwrap();
        assert_eq!(explicit_null.value, Some(serde_json::Value::Null));

        let (_dir, vault) = setup_search_vault().await;
        vault
            .set_frontmatter_field(Path::new("rust.md"), "reviewed_at", serde_json::Value::Null)
            .await
            .unwrap();
        let params: SearchMetadataParams = serde_json::from_value(serde_json::json!({
            "type": "frontmatter",
            "field": "reviewed_at",
            "operator": "eq",
            "value": null
        }))
        .unwrap();
        let result = search_metadata(&vault, params).await.unwrap();
        let parsed: Vec<serde_json::Value> = serde_json::from_str(extract_text(&result)).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["path"], "rust.md");
    }

    #[tokio::test]
    async fn search_metadata_frontmatter_missing_field_errors() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_metadata(
            &vault,
            SearchMetadataParams {
                search_type: "frontmatter".into(),
                value: Some(serde_json::json!("test")),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn search_metadata_invalid_type_errors() {
        let (_dir, vault) = setup_search_vault().await;
        let result = search_metadata(
            &vault,
            SearchMetadataParams {
                search_type: "invalid".into(),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_err());
    }

    // ── search_text with Tantivy BM25 ──────────────────────────────

    async fn setup_tantivy_vault() -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());

        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();

        vault
            .write_note(
                Path::new("rust.md"),
                "---\ntags: [lang, systems]\nstatus: stable\n---\n# Rust\nRust is a systems programming language.\n",
            )
            .await
            .unwrap();
        vault
            .write_note(
                Path::new("python.md"),
                "---\ntags: [lang, scripting]\nstatus: in progress\n---\n# Python\nPython is a dynamic scripting language.\n",
            )
            .await
            .unwrap();
        vault
            .write_note(
                Path::new("cooking.md"),
                "# Cooking Tips\nHow to make a great pasta dish.\n",
            )
            .await
            .unwrap();

        (dir, vault)
    }

    #[tokio::test]
    async fn search_text_tantivy_returns_scores() {
        let (_dir, vault) = setup_tantivy_vault().await;
        let result = search_text(
            &vault,
            SearchTextParams {
                query: "systems".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);
        let parsed: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();

        assert!(!parsed.is_empty());
        assert!(text.contains("rust.md"));
        // BM25 results should have a score
        assert!(parsed[0].get("score").is_some());
        assert!(parsed[0]["score"].as_f64().unwrap() > 0.0);
    }

    #[tokio::test]
    async fn search_text_tantivy_ranked_descending() {
        let (_dir, vault) = setup_tantivy_vault().await;
        let result = search_text(
            &vault,
            SearchTextParams {
                query: "language".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);
        let parsed: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();

        if parsed.len() >= 2 {
            let s0 = parsed[0]["score"].as_f64().unwrap();
            let s1 = parsed[1]["score"].as_f64().unwrap();
            assert!(s0 >= s1, "results should be sorted by score descending");
        }
    }

    #[tokio::test]
    async fn search_text_tantivy_fuzzy() {
        let (_dir, vault) = setup_tantivy_vault().await;
        let result = search_text(
            &vault,
            SearchTextParams {
                query: "pyhton".into(),
                fuzzy: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        assert!(
            text.contains("python.md"),
            "fuzzy should match 'pyhton' to 'python'"
        );
    }

    #[tokio::test]
    async fn search_text_tantivy_field_filter() {
        let (_dir, vault) = setup_tantivy_vault().await;
        let result = search_text(
            &vault,
            SearchTextParams {
                query: "cooking".into(),
                fields: Some(vec![SearchField::Title]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);

        assert!(
            text.contains("cooking.md"),
            "title search for 'cooking' should find cooking.md"
        );
    }

    #[tokio::test]
    async fn search_text_tantivy_context_snippets() {
        let (_dir, vault) = setup_tantivy_vault().await;
        let result = search_text(
            &vault,
            SearchTextParams {
                query: "pasta".into(),
                context_length: Some(50),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let text = extract_text(&result);
        let parsed: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();

        assert!(!parsed.is_empty());
        let matches = parsed[0]["matches"].as_array().unwrap();
        assert!(!matches.is_empty(), "should have context matches");
        assert!(matches[0]["context"].as_str().unwrap().contains("pasta"));
    }

    // ── SearchSemanticParams ────────────────────────────────────────

    #[test]
    fn semantic_params_defaults() {
        let params: SearchSemanticParams = serde_json::from_str(r#"{"query": "test"}"#).unwrap();
        assert_eq!(params.query, "test");
        assert!(params.alpha.is_none());
        assert!(params.lexical_prefetch.is_none());
        assert!(params.top_k.is_none());
    }

    #[test]
    fn semantic_search_accepts_one_result_limit() {
        for field in ["top_k", "max_results"] {
            let params: SearchSemanticParams =
                serde_json::from_value(serde_json::json!({"query":"test", (field):5})).unwrap();
            assert_eq!(params.top_k, Some(5));
        }
        for args in [
            serde_json::json!({"query":"test","top_k":5,"max_results":3}),
            serde_json::json!({"query":"test","max_results":-1}),
        ] {
            assert!(serde_json::from_value::<SearchSemanticParams>(args).is_err());
        }
    }

    #[test]
    fn semantic_params_with_alpha() {
        let params: SearchSemanticParams =
            serde_json::from_str(r#"{"query": "q", "alpha": 0.7, "lexical_prefetch": true}"#)
                .unwrap();
        assert!((params.alpha.unwrap() - 0.7).abs() < f32::EPSILON);
        assert_eq!(params.lexical_prefetch, Some(true));
    }

    #[cfg(unix)]
    fn validate_semantic_output(result: &CallToolResult) {
        let schema = serde_json::to_value(rmcp::handler::server::tool::schema_for_output::<
            SemanticPage<SemanticSearchResult>,
        >())
        .unwrap();
        let structured = result.structured_content.as_ref().unwrap();
        jsonschema::validator_for(&schema)
            .unwrap()
            .validate(structured)
            .unwrap();
        let text: Vec<serde_json::Value> = serde_json::from_str(extract_text(result)).unwrap();
        let entries = structured["results"].as_array().unwrap();
        assert_eq!(entries.len(), text.len());
        for (structured, text) in entries.iter().zip(text) {
            let mut structured = structured.clone();
            let score = structured["score"].as_f64().unwrap();
            let text_score = text["score"].as_f64().unwrap();
            assert!((score - text_score).abs() < f32::EPSILON as f64);
            structured["score"] = text["score"].clone();
            let cosine = structured["evidence"]["cosine_similarity"]
                .as_f64()
                .unwrap();
            let text_cosine = text["evidence"]["cosine_similarity"].as_f64().unwrap();
            assert!((cosine - text_cosine).abs() < f32::EPSILON as f64);
            structured["evidence"]["cosine_similarity"] =
                text["evidence"]["cosine_similarity"].clone();
            assert_eq!(structured, text);
        }
    }

    #[cfg(has_embeddings)]
    async fn vault_with_failing_local_model() -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let mut config = test_config(dir.path());
        config.embeddings = true;
        config.embedding_provider = Some(EmbeddingProvider::Local);
        config.embeddings_model = "definitely-not-a-real-local-model".into();
        let vault = Vault::open(&config).await.unwrap();
        (dir, vault)
    }

    #[cfg(all(unix, has_embeddings))]
    #[tokio::test]
    async fn concurrent_auto_fallback_preserves_an_in_flight_daemon_reply() {
        let (dir, vault) = vault_with_failing_local_model().await;
        let scope = vault.exclude().scope_id(vault.root());
        let outage = VaultError::DaemonUnavailable("another connection failed".into());
        for succeeds in [true, false] {
            let socket = dir.path().join(format!("query-{succeeds}.sock"));
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let runtime = inspected_runtime(socket, SemanticMode::Auto);
            let respond = async {
                for method in ["ensure_vault", "search_semantic"] {
                    let (stream, _) = listener.accept().await.unwrap();
                    let (reader, mut writer) = stream.into_split();
                    let request = crate::test_daemon_rpc::scoped_request(
                        &mut BufReader::new(reader),
                        &mut writer,
                    )
                    .await;
                    assert_eq!(request["method"], method);
                    let mut reply = json!({"jsonrpc":"2.0", "id":request["id"]});
                    if method == "ensure_vault" {
                        reply["result"] = json!({
                            "vault_id":"test", "scope_id":scope, "attachment_id":"held",
                            "ready":true, "watch_enabled":false, "model_name":"test"
                        });
                    } else {
                        assert!(runtime.activate_local_fallback(&outage));
                        if succeeds {
                            reply["result"] = json!({"results":[]});
                        } else {
                            reply["error"] = json!({
                                "code":protocol::ERR_VAULT_NOT_READY, "message":"still warming"
                            });
                        }
                    }
                    writer
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                }
            };
            let params = SearchSemanticParams {
                query: "rust".into(),
                ..Default::default()
            };
            let (_, result) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(respond, search_semantic(&vault, params, 0.25, &runtime))
            })
            .await
            .unwrap();
            assert!(runtime.uses_local_backend());
            if succeeds {
                assert_eq!(extract_text(&result.unwrap()), "[]");
            } else {
                assert_eq!(result.unwrap_err().message, "still warming");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_prefetch_preserves_configured_count() {
        let (_dir, vault) = setup_search_vault().await;
        let socket_dir = tempfile::tempdir().expect("tempdir");
        let socket_path = socket_dir.path().join("semanticd.sock");
        let server = start_prefetch_capture_server(socket_path.clone());

        let mut runtime = inspected_runtime(socket_path, SemanticMode::Daemon);
        runtime.prefetch_count = 7;

        let result = search_semantic(
            &vault,
            SearchSemanticParams {
                query: "systems language".to_string(),
                top_k: Some(5),
                include_content: Some(false),
                lexical_prefetch: Some(true),
                alpha: Some(0.25),
            },
            0.25,
            &runtime,
        )
        .await
        .expect("daemon search should succeed");
        validate_semantic_output(&result);
        assert_eq!(result.content.len(), 1);
        assert!(
            result
                .structured_content
                .as_ref()
                .unwrap()
                .get("coverage")
                .is_none()
        );
        let parsed: Vec<serde_json::Value> =
            serde_json::from_str(extract_text(&result)).expect("parse result");
        assert!(parsed.is_empty(), "mock daemon returns empty result set");

        let captured_prefetch = server.await.expect("server join");
        assert_eq!(
            captured_prefetch, 7,
            "runtime prefetch covers at least the requested result count"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_coverage_must_agree_with_visible_paths_and_hits() {
        let (_dir, vault) = setup_excluded_search_vault().await;
        for (total, vectors) in [(2, 1), (1, 2), (1, 0)] {
            let socket_dir = tempfile::tempdir().unwrap();
            let socket = socket_dir.path().join("semanticd.sock");
            let server = start_semantic_filter_server(
                socket.clone(),
                "Archive/hidden.md",
                vault.read_note(Path::new("rust.md")).await.unwrap(),
                json!({"total_notes":total,"vector_notes":vectors}),
            );
            let runtime = inspected_runtime(socket, SemanticMode::Daemon);
            let params = SearchSemanticParams {
                query: "rust".into(),
                ..Default::default()
            };
            let result =
                search_semantic_daemon(&vault, &params, 1, false, false, 0.25, &runtime).await;
            assert!(matches!(result, Err(VaultError::DaemonProtocol(_))));
            assert_eq!(server.await.unwrap(), 1);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_semantic_sends_visible_paths_before_ranking() {
        let (_dir, vault) = setup_search_vault().await;
        let socket_dir = tempfile::tempdir().expect("tempdir");
        let socket_path = socket_dir.path().join("semanticd.sock");
        let server = start_semantic_filter_server(
            socket_path.clone(),
            "missing-hidden.md",
            vault.read_note(Path::new("rust.md")).await.unwrap(),
            json!({"total_notes":1,"vector_notes":1}),
        );

        let runtime = inspected_runtime(socket_path, SemanticMode::Daemon);

        let result = search_semantic(
            &vault,
            SearchSemanticParams {
                query: "systems language".to_string(),
                top_k: Some(1),
                include_content: Some(false),
                lexical_prefetch: Some(false),
                alpha: None,
            },
            0.25,
            &runtime,
        )
        .await
        .expect("daemon search should succeed");
        validate_semantic_output(&result);
        // The MCP catalog has three newly visible notes the daemon lacks.
        assert_eq!(
            result.structured_content.as_ref().unwrap()["coverage"],
            json!({"total_notes":4,"vector_notes":1})
        );
        assert_eq!(result.content.len(), 2);
        assert!(result.content[1].as_text().unwrap().text.contains("1 of 4"));
        let parsed: Vec<serde_json::Value> =
            serde_json::from_str(extract_text(&result)).expect("parse result");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["path"], "rust.md");

        let captured_top_k = server.await.expect("server join");
        assert_eq!(captured_top_k, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_semantic_sends_exclusion_scope_before_ranking() {
        let (_dir, vault) = setup_excluded_search_vault().await;
        let socket_dir = tempfile::tempdir().expect("tempdir");
        let socket_path = socket_dir.path().join("semanticd.sock");
        let server = start_semantic_filter_server(
            socket_path.clone(),
            "Archive/hidden.md",
            vault.read_note(Path::new("rust.md")).await.unwrap(),
            json!({"total_notes":1,"vector_notes":1}),
        );

        let runtime = inspected_runtime(socket_path, SemanticMode::Daemon);

        let result = search_semantic(
            &vault,
            SearchSemanticParams {
                query: "systems language".to_string(),
                top_k: Some(1),
                include_content: Some(false),
                lexical_prefetch: Some(false),
                alpha: None,
            },
            0.25,
            &runtime,
        )
        .await
        .expect("daemon search should succeed");
        validate_semantic_output(&result);
        assert_eq!(result.content.len(), 1);
        assert!(
            result
                .structured_content
                .as_ref()
                .unwrap()
                .get("coverage")
                .is_none()
        );
        let parsed: Vec<serde_json::Value> =
            serde_json::from_str(extract_text(&result)).expect("parse result");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["path"], "rust.md");

        let captured_top_k = server.await.expect("server join");
        assert_eq!(captured_top_k, 1);
    }

    #[cfg(all(unix, has_embeddings))]
    #[tokio::test]
    async fn auto_mode_preserves_daemon_warming_error_without_local_fallback() {
        let (_dir, vault) = vault_with_failing_local_model().await;

        let socket_dir = tempfile::tempdir().expect("tempdir");
        let socket_path = socket_dir.path().join("semanticd.sock");
        let server = start_semantic_not_ready_server(socket_path.clone());
        let runtime = inspected_runtime(socket_path, SemanticMode::Auto);

        let error = search_semantic(
            &vault,
            SearchSemanticParams {
                query: "semantic".into(),
                top_k: Some(5),
                include_content: Some(false),
                lexical_prefetch: Some(false),
                alpha: None,
            },
            0.25,
            &runtime,
        )
        .await
        .expect_err("warming daemon must return an explicit MCP error");

        assert_eq!(error.code, ErrorCode::INVALID_REQUEST);
        assert_eq!(
            error.message,
            "semantic index is warming; retry the query shortly"
        );
        let data = error.data.expect("warming status data should reach MCP");
        assert_eq!(data["phase"], "warming");
        assert_eq!(data["ready"], false);
        assert!(
            runtime.attachments.is_attached(),
            "successful attachment must remain cached even while semantic warm-up continues"
        );
        // The fixture returned a different effective scope. A later outage cannot
        // authorize the local runtime to index more documents.
        assert!(
            !runtime.activate_local_fallback(&VaultError::DaemonUnavailable("disconnected".into()))
        );
        server.await.expect("server join");
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn auto_mode_still_falls_back_for_actual_daemon_unavailability() {
        let (_dir, vault) = vault_with_failing_local_model().await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while vault.embedding_load_error().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("invalid local backend should fail deterministically");

        let attachments = std::sync::Arc::<crate::tools::RuntimeAttachments>::default();
        let runtime = SemanticRuntime {
            mode: SemanticMode::Auto,
            pending_daemon_bootstrap: None,
            daemon_client: None,
            daemon_unavailable_reason: Some("semantic daemon is offline".into()),
            prefetch_count: 50,
            attachments: std::sync::Arc::clone(&attachments),
            local_fallback_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            daemon_health_pending: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        assert!(
            runtime.activate_local_fallback(&VaultError::DaemonUnavailable(
                "semantic daemon is offline".into(),
            ))
        );
        let error = search_semantic(
            &vault,
            SearchSemanticParams {
                query: "semantic".into(),
                top_k: Some(5),
                include_content: Some(false),
                lexical_prefetch: Some(false),
                alpha: None,
            },
            0.25,
            &runtime,
        )
        .await
        .expect_err("local backend failure should surface after daemon fallback");

        assert!(
            !error.message.contains("semantic daemon is offline"),
            "the local backend should have been attempted"
        );
        assert!(
            !attachments.is_attached(),
            "transport failure should invalidate the cached attachment"
        );
    }
}
