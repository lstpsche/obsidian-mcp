//! MCP tool handlers — thin wrappers that translate MCP requests into vault operations.

pub mod graph;
pub mod metadata;
pub mod navigation;
pub mod notes;
mod output;
pub mod periodic;
pub mod search;
pub mod utility;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::{IntoCallToolResult, schema_for_output};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{
    CallToolResult, ContentBlock, ErrorData, Implementation, JsonObject, ServerCapabilities,
    ServerConfig,
};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::Schema;
use schemars::transform::{RecursiveTransform, Transform};
use serde_json::Value;

use crate::access::store::AuthorizedClient;
use crate::client::semantic_daemon::{DaemonConnectPolicy, SemanticDaemonClient, VaultAttachment};
use crate::config::SemanticMode;
use crate::daemon::bootstrap::PendingBootstrap;
use crate::daemon::protocol;
use crate::error::{VaultError, VaultResult};
use crate::vault::Vault;

fn edit_error(error: VaultError) -> ErrorData {
    if matches!(error, VaultError::SourceChanged { .. }) {
        // A client may have only edit tools. Server-side checks also observe
        // revisions and may resolve aliases that the caller did not name.
        return ErrorData::new(
            rmcp::model::ErrorCode::INVALID_REQUEST,
            "Note changed. Read it again with note_read and max_bytes before editing.",
            Some(serde_json::json!({"code": "source_changed"})),
        );
    }
    error.into()
}

/// JSON Schema for a value that may be any JSON type.
///
/// `serde_json::Value` deliberately emits an unconstrained schema in Schemars,
/// so tool inputs need this explicit schema to prevent clients from guessing
/// that structured values should be JSON-encoded strings.
pub(crate) fn json_value_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": ["array", "boolean", "null", "number", "object", "string"]
    })
}

/// JSON Schema for an optional object-valued tool input.
pub(crate) fn json_object_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": ["object", "null"],
        "additionalProperties": true
    })
}

/// Deserialize an optional dynamic JSON field while preserving explicit null.
///
/// Serde normally maps both a missing `Option<Value>` and an explicit JSON
/// `null` to `None`. The tool handlers need to distinguish those cases because
/// null is a valid frontmatter value.
pub(crate) fn deserialize_optional_json_value<'de, D>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    <serde_json::Value as serde::Deserialize>::deserialize(deserializer).map(Some)
}

/// Deserialize an optional object-valued input and reject every other JSON type.
pub(crate) fn deserialize_optional_json_object<'de, D>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = <Option<serde_json::Value> as serde::Deserialize>::deserialize(deserializer)?;
    match value {
        Some(serde_json::Value::Object(_)) | None => Ok(value),
        Some(_) => Err(<D::Error as serde::de::Error>::custom(
            "expected a JSON object or null",
        )),
    }
}

#[derive(Clone)]
pub struct SemanticRuntime {
    pub mode: SemanticMode,
    pub daemon_client: Option<SemanticDaemonClient>,
    pub pending_daemon_bootstrap: Option<Arc<PendingDaemonBootstrap>>,
    pub daemon_unavailable_reason: Option<String>,
    pub prefetch_count: usize,
    pub attachments: Arc<RuntimeAttachments>,
    pub local_fallback_active: Arc<AtomicBool>,
    pub daemon_health_pending: Arc<AtomicBool>,
}

/// All HTTP handlers for a configured runtime share its daemon holders.
#[derive(Default)]
pub struct RuntimeAttachments {
    scopes: Mutex<AttachmentState>,
}

type AttachmentSlot = Arc<tokio::sync::Mutex<AttachmentWork>>;

#[derive(Default)]
struct AttachmentWork {
    held: Option<Arc<VaultAttachment>>,
    acquisition: Option<tokio::task::JoinHandle<VaultResult<Arc<VaultAttachment>>>>,
}

impl Drop for AttachmentWork {
    fn drop(&mut self) {
        if let Some(task) = &self.acquisition {
            task.abort();
        }
    }
}

#[derive(Default)]
struct AttachmentState {
    slots: HashMap<(PathBuf, String, bool), AttachmentSlot>,
    negotiating: usize,
    stricter_owner_seen: bool,
}

struct Negotiation {
    runtime: std::sync::Weak<RuntimeAttachments>,
    stricter_scope: bool,
}

impl Drop for Negotiation {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.upgrade() {
            let mut state = runtime.state();
            state.stricter_owner_seen |= self.stricter_scope;
            state.negotiating -= 1;
        }
    }
}

impl RuntimeAttachments {
    fn state(&self) -> std::sync::MutexGuard<'_, AttachmentState> {
        self.scopes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn handle(
        self: &Arc<Self>,
        vault: &Vault,
        client: &SemanticDaemonClient,
        local_selected: &AtomicBool,
        expired: Option<&str>,
    ) -> VaultResult<Arc<VaultAttachment>> {
        if vault.is_remote() || vault.is_authenticated() {
            return Err(VaultError::InvalidPath(
                "SFTP vaults cannot attach to the local semantic daemon".into(),
            ));
        }
        let local_scope_id = vault.exclude().scope_id(vault.root());
        let key = (
            vault.root().to_owned(),
            local_scope_id.clone(),
            vault.watch_enabled(),
        );
        let slot = {
            let mut state = self.state();
            if local_selected.load(Ordering::Acquire) {
                return Err(VaultError::DaemonUnavailable(
                    "local fallback is already selected".into(),
                ));
            }
            Arc::clone(state.slots.entry(key).or_default())
        };
        client
            .with_deadline("ensure_vault", async {
                let mut work = slot.lock().await;
                let task = {
                    let mut state = self.state();
                    if local_selected.load(Ordering::Acquire) {
                        return Err(VaultError::DaemonUnavailable(
                            "local fallback is already selected".into(),
                        ));
                    }
                    if let Some(attachment) = &work.held
                        && expired != Some(attachment.result.attachment_id.as_str())
                    {
                        return Ok(Arc::clone(attachment));
                    }
                    work.held = None;
                    work.acquisition.get_or_insert_with(|| {
                        state.negotiating += 1;
                        drop(state);
                        let mut negotiation = Negotiation {
                            runtime: Arc::downgrade(self),
                            stricter_scope: false,
                        };
                        let root = vault.root().to_owned();
                        let watch = vault.watch_enabled();
                        let scope = protocol::IndexScope::new(vault.exclude().patterns());
                        let client = client.clone();
                        tokio::spawn(async move {
                            let attachment =
                                client.attach_vault(&root, &scope, watch, None).await?;
                            negotiation.stricter_scope =
                                attachment.result.scope_id != local_scope_id;
                            drop(negotiation);
                            Ok(Arc::new(attachment))
                        })
                    })
                };
                // A timed-out/cancelled waiter releases the mutex. The runtime
                // still owns the same acquisition task and its open socket.
                let result = task
                    .await
                    .map_err(|error| {
                        VaultError::DaemonProtocol(format!(
                            "daemon attachment task failed: {error}"
                        ))
                    })
                    .and_then(|result| result);
                work.acquisition = None;
                if let Ok(attachment) = &result {
                    work.held = Some(Arc::clone(attachment));
                }
                result
            })
            .await
    }

    fn select_local(&self, selected: &AtomicBool, error: &VaultError) -> bool {
        let mut scopes = self.state();
        if scopes.stricter_owner_seen || scopes.negotiating > 0 {
            return false;
        }
        if !selected.swap(true, Ordering::AcqRel) {
            scopes.slots.clear();
            tracing::warn!(error = %error, "semantic daemon unavailable; local fallback selected until MCP restarts");
        }
        true
    }

    #[cfg(all(test, any(unix, has_embeddings)))]
    fn is_attached(&self) -> bool {
        self.state().slots.values().any(|slot| {
            slot.try_lock().map_or(true, |work| {
                work.held.is_some() || work.acquisition.is_some()
            })
        })
    }
}

/// Shared startup continuation; passive status only observes an initialized client.
pub struct PendingDaemonBootstrap {
    bootstrap: tokio::sync::Mutex<PendingBootstrap>,
    policy: DaemonConnectPolicy,
    client: tokio::sync::OnceCell<SemanticDaemonClient>,
}

impl PendingDaemonBootstrap {
    pub fn new(bootstrap: PendingBootstrap, policy: DaemonConnectPolicy) -> Self {
        Self {
            bootstrap: tokio::sync::Mutex::new(bootstrap),
            policy,
            client: tokio::sync::OnceCell::new(),
        }
    }

    async fn resolve(&self) -> crate::error::VaultResult<&SemanticDaemonClient> {
        let client = self
            .client
            .get_or_try_init(|| async {
                let initialized = self.bootstrap.lock().await.resume().await?;
                Ok::<_, VaultError>(SemanticDaemonClient::with_health(
                    initialized.endpoint,
                    self.policy,
                    initialized.health,
                ))
            })
            .await?;
        // Bootstrap completion and semantic support have different lifetimes.
        // Keep the inspected owner so health can recover without bootstrapping again.
        client.require_semantic_capabilities().await?;
        Ok(client)
    }
}

impl SemanticRuntime {
    /// Inspect a resolved client without resuming bootstrap or starting a daemon.
    pub fn resolved_daemon_client(&self) -> Option<&SemanticDaemonClient> {
        self.daemon_client.as_ref().or_else(|| {
            self.pending_daemon_bootstrap
                .as_ref()
                .and_then(|pending| pending.client.get())
        })
    }

    /// Resume startup only for a request that intends to use semantic search.
    pub async fn resolve_daemon_client(&self) -> crate::error::VaultResult<&SemanticDaemonClient> {
        if let Some(client) = self.resolved_daemon_client() {
            return Ok(client);
        }
        if let Some(pending) = &self.pending_daemon_bootstrap {
            return pending.resolve().await;
        }
        Err(VaultError::DaemonUnavailable(
            self.daemon_unavailable_reason
                .clone()
                .unwrap_or_else(|| "semantic daemon client is not initialized".into()),
        ))
    }

    /// Retry a deferred startup handshake before using the resolved daemon.
    pub async fn ensure_daemon_health(&self) -> crate::error::VaultResult<()> {
        let client = self.resolved_daemon_client().ok_or_else(|| {
            VaultError::DaemonUnavailable("semantic daemon client is not initialized".into())
        })?;
        // The shared client either reuses finalized bootstrap health or completes
        // one deferred handshake. Capability failures retain their typed cause.
        client.require_semantic_capabilities().await?;
        self.daemon_health_pending.store(false, Ordering::Release);
        Ok(())
    }

    pub fn uses_local_backend(&self) -> bool {
        self.mode == SemanticMode::Local
            || (self.mode == SemanticMode::Auto
                && self.local_fallback_active.load(Ordering::Acquire))
    }

    /// Select local ownership for this MCP lifetime after a daemon outage.
    /// A timeout or a warming index does not establish that the daemon stopped.
    pub fn activate_local_fallback(&self, error: &VaultError) -> bool {
        let unavailable = match error {
            VaultError::DaemonUnavailable(_) => true,
            VaultError::DaemonRpc { code, .. } => matches!(
                *code,
                protocol::ERR_DAEMON_UNAVAILABLE | protocol::ERR_BOOTSTRAP_REQUIRED
            ),
            _ => false,
        };
        if self.mode != SemanticMode::Auto || !unavailable {
            return false;
        }
        self.attachments
            .select_local(&self.local_fallback_active, error)
    }
}

pub struct ObsidianMcp {
    vault: Vault,
    hybrid_alpha: f32,
    semantic_runtime: SemanticRuntime,
    pub tool_router: ToolRouter<Self>,
}

static INVOCATION_SEQUENCE: AtomicU64 = AtomicU64::new(1);

// Stateless HTTP can construct a handler per request. Prepare only the static
// tool definitions here and apply each handler's filters to its own clone.
static TOOL_ROUTER: LazyLock<ToolRouter<ObsidianMcp>> = LazyLock::new(|| {
    let mut router = ObsidianMcp::tool_router();
    for route in router.map.values_mut() {
        let tool = &mut route.attr;
        tool.input_schema = portable_schema(&tool.input_schema);
        tool.output_schema = tool.output_schema.as_deref().map(portable_schema);
    }
    router
});

// Schemars emits unsigned format hints that Ajv doesn't recognize. Keep the
// integer type and bounds, visiting only schema nodes (never defaults or examples).
fn portable_schema(raw: &JsonObject) -> Arc<JsonObject> {
    let mut root = Schema::from(raw.clone());
    RecursiveTransform(|schema: &mut Schema| {
        let integer = match schema.get("type") {
            Some(Value::Array(types)) => {
                types.as_slice() == ["integer", "null"] || types.as_slice() == ["null", "integer"]
            }
            Some(ty) => ty == "integer",
            None => false,
        };
        if integer
            && matches!(
                schema.get("format").and_then(Value::as_str),
                Some("uint" | "uint8" | "uint64")
            )
        {
            schema.remove("format");
        }
    })
    .transform(&mut root);
    Arc::new(std::mem::take(root.ensure_object()))
}

#[tool_router]
impl ObsidianMcp {
    pub fn new(
        vault: Vault,
        hybrid_alpha: f32,
        semantic_runtime: SemanticRuntime,
        mut disabled_tools: HashSet<String>,
    ) -> Self {
        if vault.is_remote() {
            disabled_tools.insert("open_in_obsidian".to_owned());
        }
        let mut tool_router = TOOL_ROUTER.clone();
        if !disabled_tools.is_empty() {
            tracing::info!(
                count = disabled_tools.len(),
                "disabling tools per filter config"
            );
            for name in disabled_tools {
                tool_router.disable_route(name);
            }
        }
        Self {
            tool_router,
            vault,
            hybrid_alpha,
            semantic_runtime,
        }
    }

    // ── Navigation ──────────────────────────────────────────────────

    #[tool(
        name = "vault_list",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<navigation::VaultListOutput>(),
        description = "List files and directories in the vault. Supports recursive listing, glob filtering, and tree view (format: \"tree\"). List mode returns a JSON array of paths, or objects with indexed title, tags, size, and timestamps when include_metadata is true. Tree mode returns a tree-formatted string."
    )]
    async fn vault_list(
        &self,
        Parameters(params): Parameters<navigation::VaultListParams>,
    ) -> Result<CallToolResult, ErrorData> {
        navigation::vault_list(&self.vault, params).await
    }

    // ── Note CRUD ───────────────────────────────────────────────────

    #[tool(
        name = "note_read",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<notes::NoteReadOutput>(),
        description = "Read raw Markdown. With only path, returns the entire note. Set max_bytes for a UTF-8 page and source_revision. Use that revision as expected_revision with range to read another page."
    )]
    async fn note_read(
        &self,
        Parameters(params): Parameters<notes::NoteReadParams>,
    ) -> Result<CallToolResult, ErrorData> {
        notes::note_read(&self.vault, params).await
    }

    #[tool(
        name = "note_read_many",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for_output::<notes::NoteReadManyOutput>(),
        description = "Read multiple notes in one bounded call. Provide exactly one of `paths` or `dir`; directory reads are non-recursive by default. The server inspects at most 100 files and returns at most 262144 combined content bytes. Oversized or unprocessed notes are reported in `skipped`; use note_read for an intentionally oversized note."
    )]
    async fn note_read_many(
        &self,
        Parameters(params): Parameters<notes::NoteReadManyParams>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, ErrorData> {
        match notes::read_many(&self.vault, params, move || context.ct.is_cancelled()).await? {
            Some(batch) => Json(batch).into_call_tool_result(),
            // RMCP suppresses the reply but logs protocol errors before dropping them.
            None => {
                Ok(CallToolResult::error(vec![ContentBlock::text("Batch read cancelled")]).into())
            }
        }
    }

    #[tool(
        name = "note_create",
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false),
        output_schema = schema_for_output::<output::MessageOutput>(),
        description = "Create a new note with optional content and YAML frontmatter. Parent directories are created automatically. Fails if the note already exists."
    )]
    async fn note_create(
        &self,
        Parameters(params): Parameters<notes::NoteCreateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        output::message(notes::note_create(&self.vault, params).await?)
    }

    #[tool(
        name = "note_write",
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<output::MessageOutput>(),
        description = "Replace the entire note or create it if missing."
    )]
    async fn note_write(
        &self,
        Parameters(params): Parameters<notes::NoteWriteParams>,
    ) -> Result<CallToolResult, ErrorData> {
        output::message(notes::note_write(&self.vault, params).await?)
    }

    #[tool(
        name = "note_insert",
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false),
        output_schema = schema_for_output::<output::MessageOutput>(),
        description = "Append at the end (default) or insert at the beginning after frontmatter. Only appending can create a missing note."
    )]
    async fn note_insert(
        &self,
        Parameters(params): Parameters<notes::NoteInsertParams>,
    ) -> Result<CallToolResult, ErrorData> {
        output::message(notes::note_insert(&self.vault, params).await?)
    }

    #[tool(
        name = "note_patch",
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = false, open_world_hint = false),
        output_schema = schema_for_output::<output::MessageOutput>(),
        description = "Append, prepend or replace content at a unique heading, block ID or frontmatter field. Use heading text such as \"Log\", \"## Log\" or \"February::Log\". Headings inside quotes and lists cannot be patched."
    )]
    async fn note_patch(
        &self,
        Parameters(params): Parameters<notes::NotePatchParams>,
    ) -> Result<CallToolResult, ErrorData> {
        output::message(notes::note_patch(&self.vault, params).await?)
    }

    #[tool(
        name = "note_delete",
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = false, open_world_hint = false),
        output_schema = schema_for_output::<output::MessageOutput>(),
        description = "Permanently delete a file, symlink or empty folder. Requires `confirm: true`. The server does not move it to trash."
    )]
    async fn note_delete(
        &self,
        Parameters(params): Parameters<notes::NoteDeleteParams>,
    ) -> Result<CallToolResult, ErrorData> {
        output::message(notes::note_delete(&self.vault, params).await?)
    }

    #[tool(
        name = "note_move",
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = false, open_world_hint = false),
        output_schema = schema_for_output::<output::MessageOutput>(),
        description = "Move or rename a note. Parent directories at the destination are created automatically."
    )]
    async fn note_move(
        &self,
        Parameters(params): Parameters<notes::NoteMoveParams>,
    ) -> Result<CallToolResult, ErrorData> {
        output::message(notes::note_move(&self.vault, params).await?)
    }

    // ── Search ──────────────────────────────────────────────────────

    #[tool(
        name = "search_text",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<output::Results<Vec<crate::models::SearchResult>>>(),
        description = "Find notes and snippets with BM25 ranking, stemming, optional fuzzy matching and field selection. Without the index, search raw note text literally, ignoring case."
    )]
    async fn search_text(
        &self,
        Parameters(input): Parameters<search::SearchInput<search::SearchTextParams>>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        search::search_text_with_snippets(
            &self.vault,
            input.params,
            input.max_matches_per_file,
            move || context.ct.is_cancelled(),
        )
        .await
    }

    #[tool(
        name = "search_regex",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<output::Results<Vec<crate::models::SearchResult>>>(),
        description = "Scan note contents with a Rust regex without surrounding slashes. Escape regex characters for literal substrings, code symbols and long IDs. Returns context snippets. Can require remote reads on SFTP."
    )]
    async fn search_regex(
        &self,
        Parameters(input): Parameters<search::SearchInput<search::SearchRegexParams>>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        search::search_regex_with_snippets(
            &self.vault,
            input.params,
            input.max_matches_per_file,
            move || context.ct.is_cancelled(),
        )
        .await
    }

    #[tool(
        name = "search_metadata",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<output::Results<Vec<crate::models::NoteMetadata>>>(),
        description = "Search notes by metadata. Set type=\"tag\" to find notes with a specific tag (both inline #tags and frontmatter tags), or type=\"frontmatter\" to query by frontmatter field value. For tags: provide `tag` (required) and optional `include_nested`. For frontmatter: provide `field` (required), optional `operator` (eq/contains/exists), and `value` (required for eq/contains)."
    )]
    async fn search_metadata(
        &self,
        Parameters(params): Parameters<search::SearchMetadataParams>,
    ) -> Result<CallToolResult, ErrorData> {
        search::search_metadata(&self.vault, params).await
    }

    #[tool(
        name = "search_semantic",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = true),
        output_schema = schema_for_output::<crate::models::SemanticPage<search::SemanticSearchResult>>(),
        description = "Find conceptually related notes without requiring exact keyword matches. Check coverage for visible notes missing from the semantic index, even when there are no hits. Results identify whole-note or passage evidence and its source_revision. A passage or preview can omit distant conditions: expand with note_read using expected_revision and the evidence range or section_range, or inspect other headings with note_inspect fields=[\"headings\"]. include_content=true returns complete raw notes when their indexed revision is current."
    )]
    async fn search_semantic(
        &self,
        Parameters(params): Parameters<search::SearchSemanticParams>,
    ) -> Result<CallToolResult, ErrorData> {
        search::search_semantic(
            &self.vault,
            params,
            self.hybrid_alpha,
            &self.semantic_runtime,
        )
        .await
    }

    // ── Metadata ────────────────────────────────────────────────────

    #[tool(
        name = "note_inspect",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<metadata::NoteInspectOutput>(),
        description = "Inspect a note. Views: \"metadata\" (default) returns tags, headings, outgoing links, block refs, backlinks count, frontmatter, and file stats. \"targets\" lists candidate headings with Markdown level markers, block refs, and frontmatter fields (use before note_patch)."
    )]
    async fn note_inspect(
        &self,
        Parameters(params): Parameters<metadata::NoteInspectParams>,
    ) -> Result<CallToolResult, ErrorData> {
        metadata::note_inspect(&self.vault, params).await
    }

    #[tool(
        name = "frontmatter",
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = false, open_world_hint = false),
        output_schema = schema_for_output::<metadata::FrontmatterOutput>(),
        description = "Read, set, or remove frontmatter fields on a note. Actions: \"get\" returns all frontmatter as JSON (or null), \"set\" upserts a field (requires key + value), \"remove\" deletes a field (requires key)."
    )]
    async fn frontmatter(
        &self,
        Parameters(params): Parameters<metadata::FrontmatterParams>,
    ) -> Result<CallToolResult, ErrorData> {
        metadata::frontmatter(&self.vault, params).await
    }

    // ── Graph / Links ───────────────────────────────────────────────

    #[tool(
        name = "wikilinks",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<graph::WikilinksOutput>(),
        description = "Find \"backlinks\" or \"outgoing\" wikilinks for a note, \"broken\" targets for one note or all notes, or \"orphans\" with no connections. Only visible indexed Markdown notes can resolve. Existing attachments can appear as broken."
    )]
    async fn wikilinks(
        &self,
        Parameters(params): Parameters<graph::WikilinksParams>,
    ) -> Result<CallToolResult, ErrorData> {
        graph::wikilinks(&self.vault, params).await
    }

    // ── Periodic Notes ──────────────────────────────────────────────

    #[tool(
        name = "periodic",
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false),
        output_schema = schema_for_output::<periodic::PeriodicOutput>(),
        description = "Manage periodic notes (daily, weekly, monthly, quarterly, yearly). \
            Actions: \"get\" — read note content (params: period, date?); \
            \"create\" — create from template or custom content (params: period, date?, content?); \
            \"list\" — list recent notes newest-first (params: period, limit?)."
    )]
    async fn periodic(
        &self,
        Parameters(params): Parameters<periodic::PeriodicParams>,
    ) -> Result<CallToolResult, ErrorData> {
        periodic::periodic(&self.vault, params).await
    }

    // ── Utility ─────────────────────────────────────────────────────

    #[tool(
        name = "vault_info",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<utility::VaultInfoOutput>(),
        description = "Return aggregate vault statistics and passive semantic backend status. Inspecting status does not start indexing or attach a daemon vault."
    )]
    async fn vault_info(
        &self,
        Parameters(params): Parameters<utility::VaultInfoParams>,
    ) -> Result<CallToolResult, ErrorData> {
        utility::vault_info(&self.vault, &self.semantic_runtime, params).await
    }

    #[tool(
        name = "open_in_obsidian",
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false),
        output_schema = schema_for_output::<output::MessageOutput>(),
        description = "Ask the local Obsidian desktop app to open a note. Success means the URI launcher started."
    )]
    async fn open_in_obsidian(
        &self,
        Parameters(params): Parameters<utility::OpenInObsidianParams>,
    ) -> Result<CallToolResult, ErrorData> {
        utility::open_in_obsidian(&self.vault, params).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ObsidianMcp {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, ErrorData> {
        let Some(client) = self.request_client(&context)? else {
            return self
                .tool_router
                .call(rmcp::handler::server::tool::ToolCallContext::new(
                    self, request, context,
                ))
                .await;
        };
        let tool = crate::config::ALL_TOOL_NAMES
            .iter()
            .copied()
            .find(|name| *name == request.name.as_ref())
            .unwrap_or("unknown");
        let action = invocation_action(tool, request.arguments.as_ref());
        let result = async {
            let router = self.authorized_router(&client, &context).await?;
            let vault = self.vault.clone();
            let request_client = client.clone();
            let vault = tokio::task::spawn_blocking(move || vault.with_access(request_client))
                .await
                .map_err(|_| {
                    ErrorData::internal_error("Authorized view initialization failed", None)
                })?
                .map_err(ErrorData::from)?;
            let server = Self {
                vault,
                hybrid_alpha: self.hybrid_alpha,
                semantic_runtime: self.semantic_runtime.clone(),
                tool_router: router,
            };
            server
                .tool_router
                .call(rmcp::handler::server::tool::ToolCallContext::new(
                    &server, request, context,
                ))
                .await
        }
        .await;
        let outcome = result
            .as_ref()
            .err()
            .and_then(|error| error.data.as_ref())
            .and_then(|data| data.get("outcome"))
            .and_then(serde_json::Value::as_str)
            .filter(|outcome| {
                matches!(
                    *outcome,
                    "not_dispatched" | "not_committed" | "committed" | "unknown"
                )
            })
            .unwrap_or_else(|| match &result {
                // RMCP reports argument deserialization failures inside a tool response.
                Ok(rmcp::model::CallToolResponse::Complete(reply))
                    if reply.is_error != Some(true) =>
                {
                    "completed"
                }
                _ => "failed",
            });
        // This audit describes the invocation independently of whether a
        // later revocation allows its acknowledgement to reach the caller.
        // All fields are server-defined IDs or finite labels, never source text.
        tracing::info!(
            operation_id = INVOCATION_SEQUENCE.fetch_add(1, Ordering::Relaxed),
            client_id = client.client_id(),
            credential_id = client.credential_id(),
            policy = client.policy_hash(),
            tool,
            action,
            outcome,
            "authenticated invocation finished"
        );
        // Results can outlive source/provider waits. HTTP additionally checks at
        // actual outbound frame publication; stdio checks here before handoff.
        let _permit = client
            .permit_async()
            .await
            .map_err(|error| ErrorData::from(VaultError::from(error)))?;
        result.map_err(authenticated_error)
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, ErrorData> {
        let client = self.request_client(&context)?;
        let tools = match &client {
            Some(client) => self.authorized_router(client, &context).await?.list_all(),
            None => self.tool_router.list_all(),
        };
        let modern = context
            .protocol_version()
            .is_some_and(|version| version >= rmcp::model::ProtocolVersion::V_2026_07_28);
        let _permit = match &client {
            Some(client) => Some(
                client
                    .permit_async()
                    .await
                    .map_err(|error| ErrorData::from(VaultError::from(error)))?,
            ),
            None => None,
        };
        Ok(rmcp::model::ListToolsResult {
            result_type: Some(rmcp::model::ResultType::COMPLETE),
            tools,
            meta: None,
            next_cursor: None,
            ttl_ms: modern.then_some(0),
            cache_scope: modern.then_some(if self.vault.is_scoped() {
                rmcp::model::CacheScope::Private
            } else {
                rmcp::model::CacheScope::Public
            }),
        })
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Check tools/list for available operations. Use paths relative to the \
                 configured Markdown folder (vault) with / separators.",
            )
    }
}

fn invocation_action(
    tool: &str,
    arguments: Option<&serde_json::Map<String, serde_json::Value>>,
) -> &'static str {
    match tool {
        "frontmatter" => match arguments
            .and_then(|args| args.get("action"))
            .and_then(serde_json::Value::as_str)
        {
            Some(action) if action.eq_ignore_ascii_case("get") => "read",
            Some(action)
                if action.eq_ignore_ascii_case("set") || action.eq_ignore_ascii_case("remove") =>
            {
                "update"
            }
            _ => "invalid",
        },
        "periodic" => match arguments
            .and_then(|args| args.get("action"))
            .and_then(serde_json::Value::as_str)
        {
            Some(action)
                if action.eq_ignore_ascii_case("get") || action.eq_ignore_ascii_case("list") =>
            {
                "read"
            }
            Some(action) if action.eq_ignore_ascii_case("create") => "create",
            _ => "invalid",
        },
        "note_create" => "create",
        "note_write" => "write",
        "note_insert" => "insert",
        "note_patch" => "update",
        "note_delete" => "delete",
        "note_move" => "move",
        "unknown" => "invalid",
        _ => "read",
    }
}

impl ObsidianMcp {
    fn request_client(
        &self,
        context: &rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<Option<AuthorizedClient>, ErrorData> {
        if !self.vault.is_authenticated() {
            return Ok(None);
        }
        let client = match context.extensions.get::<axum::http::request::Parts>() {
            Some(parts) => parts.extensions.get::<AuthorizedClient>(),
            None => self.vault.access_client(),
        };
        client.cloned().map(Some).ok_or_else(|| {
            ErrorData::internal_error("Authenticated request context is unavailable", None)
        })
    }

    async fn authorized_router(
        &self,
        client: &AuthorizedClient,
        context: &rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<ToolRouter<Self>, ErrorData> {
        let permit = client
            .permit_async()
            .await
            .map_err(|error| ErrorData::from(VaultError::from(error)))?;
        let policy = permit.policy();
        let mut router = self.tool_router.clone();
        router.disable_route("open_in_obsidian");
        if !policy.has_write_access() {
            for name in [
                "note_create",
                "note_write",
                "note_insert",
                "note_patch",
                "note_delete",
                "note_move",
            ] {
                router.disable_route(name);
            }
        }
        if let Some(parts) = context.extensions.get::<axum::http::request::Parts>() {
            for name in crate::config::ToolFilter::from_headers(&parts.headers, true)
                .map_err(|_| ErrorData::invalid_params("Invalid X-Obsidian-Tools filter", None))?
                .disabled_tools()
            {
                router.disable_route(name);
            }
        }
        Ok(router)
    }
}

fn authenticated_error(mut error: ErrorData) -> ErrorData {
    if error.code == rmcp::model::ErrorCode::RESOURCE_NOT_FOUND {
        error.message = "Resource not found".into();
        error.data = None;
    } else if error.code == rmcp::model::ErrorCode::INTERNAL_ERROR {
        if error
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|code| {
                matches!(code, "authorization_unavailable" | "semantic_unavailable")
            })
        {
            return error;
        }
        // Provider, storage and parser diagnostics can contain machine paths or
        // source bytes. Keep only the outcome needed to reconcile a mutation.
        let outcome = error
            .data
            .as_ref()
            .and_then(|data| data.get("outcome"))
            .cloned();
        error.message = "Vault operation failed; contact the vault owner".into();
        error.data = outcome.map(|outcome| serde_json::json!({"outcome": outcome}));
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ALL_TOOL_NAMES;
    use crate::test_helpers::{create_test_vault, test_config};
    use crate::vault::Vault;
    use rmcp::ServiceExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[test]
    fn edit_conflicts_hide_internally_observed_revisions_and_alias_targets() {
        let error = edit_error(VaultError::SourceChanged {
            path: "target.md".into(),
            expected_revision: "a".repeat(64),
            current_revision: "b".repeat(64),
        });
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_REQUEST);
        assert_eq!(
            error.data,
            Some(serde_json::json!({"code":"source_changed"}))
        );
        assert!(!error.message.contains("target.md"));
        assert!(!error.message.contains(&"a".repeat(64)));
        assert!(!error.message.contains(&"b".repeat(64)));
    }

    fn test_runtime() -> SemanticRuntime {
        SemanticRuntime {
            mode: SemanticMode::Local,
            pending_daemon_bootstrap: None,
            daemon_client: None,
            daemon_unavailable_reason: None,
            prefetch_count: 50,
            attachments: Default::default(),
            local_fallback_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            daemon_health_pending: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    #[test]
    fn local_fallback_selection_is_shared_and_survives_later_requests() {
        let mut runtime = test_runtime();
        runtime.mode = SemanticMode::Auto;
        let next_handler = runtime.clone();
        assert!(!next_handler.uses_local_backend());
        assert!(runtime.activate_local_fallback(&VaultError::DaemonUnavailable("offline".into())));
        assert!(next_handler.uses_local_backend());
        assert!(
            !next_handler.activate_local_fallback(&VaultError::DaemonTimeout {
                operation: "query".into(),
                timeout_ms: 100,
            })
        );
        assert!(runtime.uses_local_backend());
    }

    #[test]
    fn semantic_policy_failures_and_timeouts_keep_daemon_ownership() {
        let mut runtime = test_runtime();
        runtime.mode = SemanticMode::Auto;
        for error in [
            VaultError::DaemonTimeout {
                operation: "health".into(),
                timeout_ms: 100,
            },
            VaultError::DaemonRpc {
                code: protocol::ERR_VAULT_NOT_READY,
                message: "warming".into(),
                data: None,
            },
            VaultError::DaemonRpc {
                code: protocol::ERR_INCOMPATIBLE_API_VERSION,
                message: "incompatible owner".into(),
                data: None,
            },
            VaultError::DaemonRpc {
                code: protocol::ERR_INVALID_PARAMS,
                message: "invalid exclusion rule".into(),
                data: None,
            },
            VaultError::DaemonBootstrap("invalid owner configuration".into()),
            VaultError::DaemonIpc("owner closed the connection".into()),
        ] {
            assert!(!runtime.activate_local_fallback(&error));
            assert!(!runtime.uses_local_backend());
        }
        runtime.mode = SemanticMode::Daemon;
        assert!(!runtime.activate_local_fallback(&VaultError::DaemonUnavailable("offline".into())));
        assert!(!runtime.uses_local_backend());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_handlers_share_initial_and_replacement_attachments() {
        use crate::daemon::server::IpcEndpoint;
        use serde_json::json;

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let mut config = test_config(directory.path());
        config.exclude_patterns = vec!["Private/".into()];
        let vault = Vault::open(&config).await.unwrap();
        let expected_scope = vault.exclude().scope_id(vault.root());
        let server = tokio::spawn(async move {
            let mut holders = Vec::new();
            for id in ["rejected", "original", "replacement"] {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let mut reader = BufReader::new(reader);
                let request =
                    crate::test_daemon_rpc::scoped_request(&mut reader, &mut writer).await;
                assert_eq!(request["method"], "ensure_vault");
                assert_eq!(
                    request["params"]["index_scope"],
                    json!({"version":1, "exclude_patterns":["Private/**"]})
                );
                assert_eq!(request["params"]["watch"], false);
                if id == "rejected" {
                    let error = json!({"jsonrpc":"2.0","id":request["id"],"error":{
                        "code":protocol::ERR_INVALID_PARAMS,"message":"operator policy requires repair"
                    }});
                    writer
                        .write_all(format!("{error}\n").as_bytes())
                        .await
                        .unwrap();
                    continue;
                }
                let response = json!({"jsonrpc":"2.0", "id":request["id"], "result":{
                    "vault_id":"vault", "scope_id":expected_scope, "attachment_id":id,
                    "watch_enabled":false, "ready":true, "model_name":"model"
                }});
                writer
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
                holders.push((reader, writer));
            }
        });
        let client = SemanticDaemonClient::new(IpcEndpoint::UnixSocket(socket), Default::default());
        let mut runtime = test_runtime();
        runtime.mode = SemanticMode::Auto;
        let clone = runtime.clone();
        let error = runtime
            .attachments
            .handle(&vault, &client, &runtime.local_fallback_active, None)
            .await
            .unwrap_err();
        assert!(matches!(
            &error,
            VaultError::DaemonRpc {
                code: protocol::ERR_INVALID_PARAMS,
                ..
            }
        ));
        assert!(!runtime.activate_local_fallback(&error));
        let acquire = async |runtime: &SemanticRuntime, expired: Option<&str>| {
            runtime
                .attachments
                .handle(&vault, &client, &runtime.local_fallback_active, expired)
                .await
                .unwrap()
        };
        let (first, second) = tokio::join!(acquire(&runtime, None), acquire(&clone, None));
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.result.attachment_id, "original");
        let expired = Some(first.result.attachment_id.as_str());
        let (first, second) = tokio::join!(acquire(&runtime, expired), acquire(&clone, expired));
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.result.attachment_id, "replacement");
        assert!(Arc::ptr_eq(&first, &acquire(&clone, expired).await));
        server.await.unwrap();
        assert!(runtime.activate_local_fallback(&VaultError::DaemonUnavailable("offline".into())));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn slow_attachment_outlives_timed_out_and_cancelled_waiters_until_runtime_drop() {
        use crate::daemon::server::IpcEndpoint;
        use serde_json::json;
        use std::time::Duration;
        use tokio::sync::oneshot;

        for finish in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let vault = Vault::open(&test_config(directory.path())).await.unwrap();
            let socket = directory.path().join("slow-daemon.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let (seen, accepted) = oneshot::channel();
            let (release, gate) = oneshot::channel();
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let mut reader = BufReader::new(reader);
                let request =
                    crate::test_daemon_rpc::scoped_request(&mut reader, &mut writer).await;
                assert_eq!(request["method"], "ensure_vault");
                seen.send(()).unwrap();
                let mut line = String::new();
                tokio::select! {
                    closed = reader.read_line(&mut line) => {
                        assert!(!finish, "the sole holder disconnected during its cold scan");
                        assert_eq!(closed.unwrap(), 0);
                    }
                    completed = gate => {
                        completed.unwrap();
                        let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":{
                            "scope_id":"stricter","attachment_id":"retained","vault_id":"vault",
                            "ready":true,"watch_enabled":false,"model_name":"model"
                        }});
                        writer.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                        assert_eq!(reader.read_line(&mut line).await.unwrap(), 0);
                    }
                }
            });
            let mut runtime = test_runtime();
            runtime.mode = SemanticMode::Auto;
            let clone = runtime.clone();
            let client = SemanticDaemonClient::new(
                IpcEndpoint::UnixSocket(socket),
                DaemonConnectPolicy {
                    timeout: Duration::from_millis(300),
                    retries: 0,
                    retry_backoff: Duration::ZERO,
                },
            );
            let acquire = async |runtime: &SemanticRuntime| {
                runtime
                    .attachments
                    .handle(&vault, &client, &runtime.local_fallback_active, None)
                    .await
            };
            let mut cancelled = Box::pin(acquire(&runtime));
            tokio::select! {
                result = &mut cancelled => panic!("attachment unexpectedly finished: {result:?}"),
                result = accepted => result.unwrap(),
            }
            drop(cancelled);
            drop(runtime);
            for _ in 0..2 {
                assert!(matches!(
                    acquire(&clone).await,
                    Err(VaultError::DaemonTimeout { .. })
                ));
                assert!(
                    !clone
                        .activate_local_fallback(&VaultError::DaemonUnavailable("offline".into()))
                );
            }
            if finish {
                release.send(()).unwrap();
                let attachment = acquire(&clone).await.unwrap();
                assert_eq!(attachment.result.attachment_id, "retained");
                assert!(
                    !clone
                        .activate_local_fallback(&VaultError::DaemonUnavailable("offline".into()))
                );
            }
            drop(clone);
            tokio::time::timeout(Duration::from_secs(3), peer)
                .await
                .expect("dropping the last runtime must withdraw its grant")
                .unwrap();
        }
    }

    async fn call_tool_raw(
        server: ObsidianMcp,
        name: &str,
        arguments: serde_json::Value,
    ) -> serde_json::Value {
        request_raw(
            server,
            "tools/call",
            serde_json::json!({
                "name": name,
                "arguments": arguments
            }),
        )
        .await
    }

    async fn request_raw(
        server: ObsidianMcp,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value {
        let (server_transport, client_transport) = tokio::io::duplex(1024 * 1024);
        let server_handle = tokio::spawn(async move {
            server
                .serve(server_transport)
                .await
                .unwrap()
                .waiting()
                .await
                .unwrap();
        });
        let (client_read, mut client_write) = tokio::io::split(client_transport);
        let mut client_lines = BufReader::new(client_read).lines();

        let mut initialize = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "test-client", "version": "0.0.1"}
            }
        }))
        .unwrap();
        initialize.push(b'\n');
        client_write.write_all(&initialize).await.unwrap();
        let _initialize_response = client_lines.next_line().await.unwrap().unwrap();

        let mut initialized = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .unwrap();
        initialized.push(b'\n');
        client_write.write_all(&initialized).await.unwrap();

        let mut call = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": method,
            "params": params
        }))
        .unwrap();
        call.push(b'\n');
        client_write.write_all(&call).await.unwrap();

        let response =
            serde_json::from_str(&client_lines.next_line().await.unwrap().unwrap()).unwrap();
        client_write.shutdown().await.unwrap();
        drop(client_lines);
        server_handle.await.unwrap();
        response
    }

    #[tokio::test]
    async fn tool_filters_are_enforced_over_protocol() {
        let tmp = tempfile::tempdir().unwrap();
        create_test_vault(tmp.path());
        let vault = Vault::open(&test_config(tmp.path())).await.unwrap();
        for filter in [
            "full",
            "core",
            "read",
            "minimal",
            "note_read,vault_list",
            "!note_delete,!note_write",
        ] {
            let disabled = crate::config::ToolFilter::parse(filter)
                .unwrap()
                .disabled_tools();
            let server = ObsidianMcp::new(vault.clone(), 0.25, test_runtime(), disabled.clone());
            let response = request_raw(server, "tools/list", serde_json::json!({})).await;
            let advertised: HashSet<&str> = response["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect();
            let expected: HashSet<&str> = ALL_TOOL_NAMES
                .iter()
                .copied()
                .filter(|name| !disabled.contains(*name))
                .collect();
            assert_eq!(advertised, expected, "filter {filter}");
        }
        let disabled = ALL_TOOL_NAMES.iter().map(|name| name.to_string()).collect();
        let server = ObsidianMcp::new(vault, 0.25, test_runtime(), disabled);
        let response = request_raw(server, "tools/list", serde_json::json!({})).await;
        assert_eq!(response["result"]["tools"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn restricted_stdio_conceals_authorized_view_initialization_errors() {
        use crate::access::clients::{ClientPolicy, Grant, Role};
        use crate::access::store::{AccessStore, read_token_file};

        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let vault_path = root.join("vault");
        std::fs::create_dir_all(vault_path.join("Shared")).unwrap();
        let unrelated = "Shared/unrelated.md";
        let changed = "Shared/aaa-private-stage-marker.md";
        std::fs::write(vault_path.join(unrelated), "Unrelated readable source").unwrap();
        std::fs::write(vault_path.join(changed), "Original source").unwrap();

        let data = root.join("private/data");
        let store =
            AccessStore::initialize(&root.join("private/access.json"), &vault_path, &data).unwrap();
        store
            .update(None, |policy| {
                for (name, directory, role) in [
                    ("owner", "", Role::Editor),
                    ("reader", "Shared", Role::Reader),
                ] {
                    policy.clients.insert(
                        name.into(),
                        ClientPolicy {
                            grants: vec![Grant::directory("content", directory, role)],
                            ..Default::default()
                        },
                    );
                }
                Ok(())
            })
            .unwrap();
        let mut clients = Vec::new();
        for name in ["owner", "reader"] {
            let token_path = root.join(format!("private/{name}.token"));
            store.issue_token(name, &token_path, None).unwrap();
            clients.push(
                store
                    .authenticate(read_token_file(&token_path).unwrap().expose())
                    .unwrap(),
            );
        }
        let mut config = test_config(&vault_path);
        config.mcp_data_dir = Some(data);
        let source = Vault::open_authenticated(&config).await.unwrap();
        let owner = source.with_access(clients.remove(0)).unwrap();
        let reader = source.with_access(clients.remove(0)).unwrap();

        // A different readable corpus advances the shared source observation
        // without refreshing this reader's retained projection. The next source
        // edit makes reader initialization reconcile a malformed document.
        owner
            .write_note(std::path::Path::new(changed), "New indexed source")
            .await
            .unwrap();
        std::fs::write(
            vault_path.join(changed),
            "---\nprivate-stage-content-marker: [\n---\nMalformed source",
        )
        .unwrap();

        let server = ObsidianMcp::new(reader, 0.25, test_runtime(), HashSet::new());
        let response =
            call_tool_raw(server, "note_read", serde_json::json!({"path": unrelated})).await;
        assert_eq!(response["error"]["code"], -32603, "{response}");
        assert_eq!(
            response["error"]["message"], "Vault operation failed; contact the vault owner",
            "{response}"
        );
        assert!(
            response["error"]["data"].get("path").is_none(),
            "{response}"
        );
        for marker in ["aaa-private-stage-marker", "private-stage-content-marker"] {
            assert!(!response.to_string().contains(marker), "{response}");
        }
    }

    #[tokio::test]
    async fn vault_list_honors_the_folder_argument_used_by_bulk_reads() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("Plans")).unwrap();
        std::fs::write(tmp.path().join("Plans/today.md"), "Today").unwrap();
        std::fs::write(tmp.path().join("elsewhere.md"), "Elsewhere").unwrap();
        let vault = Vault::open(&test_config(tmp.path())).await.unwrap();
        let list = |arguments| {
            let server = ObsidianMcp::new(vault.clone(), 0.25, test_runtime(), HashSet::new());
            call_tool_raw(server, "vault_list", arguments)
        };
        for key in ["path", "dir"] {
            let response = list(serde_json::json!({(key): "Plans", "recursive": true})).await;
            assert_eq!(
                response["result"]["structuredContent"]["results"],
                serde_json::json!(["Plans/today.md"])
            );
        }
        for invalid in [
            serde_json::json!({"path": "", "dir": "Plans"}),
            serde_json::json!({"dir": ["Plans"]}),
        ] {
            let response = list(invalid).await;
            assert_eq!(response["result"]["isError"], true, "{response}");
            assert!(response["result"].get("structuredContent").is_none());
        }
    }

    #[tokio::test]
    async fn disabled_calls_are_rejected_before_execution_or_deserialization() {
        let tmp = tempfile::tempdir().unwrap();
        create_test_vault(tmp.path());
        let path = tmp.path().join("note.md");
        std::fs::write(&path, "Keep this note").unwrap();
        let vault = Vault::open(&test_config(tmp.path())).await.unwrap();
        let disabled = crate::config::ToolFilter::parse("read")
            .unwrap()
            .disabled_tools();
        for (name, arguments) in [
            (
                "note_delete",
                serde_json::json!({"path": "note.md", "confirm": true}),
            ),
            ("note_delete", serde_json::json!({})),
            (
                "frontmatter",
                serde_json::json!({"action": "set", "path": "note.md", "key": "tag", "value": "changed"}),
            ),
            (
                "frontmatter",
                serde_json::json!({"action": "remove", "path": "note.md", "key": "tag"}),
            ),
        ] {
            let server = ObsidianMcp::new(vault.clone(), 0.25, test_runtime(), disabled.clone());
            let response = call_tool_raw(server, name, arguments).await;
            assert_eq!(response["error"]["code"], -32602);
            assert_eq!(response["error"]["message"], "tool not found");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "Keep this note");
        }
        let server = ObsidianMcp::new(vault, 0.25, test_runtime(), disabled);
        let response =
            call_tool_raw(server, "note_read", serde_json::json!({"path": "note.md"})).await;
        assert!(response.get("error").is_none(), "{response}");
        assert_eq!(response["result"]["content"][0]["text"], "Keep this note");
    }

    #[tokio::test]
    async fn frontmatter_remains_available_when_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        create_test_vault(tmp.path());
        let vault = Vault::open(&test_config(tmp.path())).await.unwrap();
        for filter in ["full", "core", "frontmatter"] {
            std::fs::write(tmp.path().join("note.md"), "Keep this note").unwrap();
            let disabled = crate::config::ToolFilter::parse(filter)
                .unwrap()
                .disabled_tools();
            let server = ObsidianMcp::new(vault.clone(), 0.25, test_runtime(), disabled.clone());
            let response = call_tool_raw(
                server,
                "frontmatter",
                serde_json::json!({
                    "action": "set", "path": "note.md", "key": "tag", "value": "saved"
                }),
            )
            .await;
            assert!(response.get("error").is_none(), "{filter}: {response}");
            let server = ObsidianMcp::new(vault.clone(), 0.25, test_runtime(), disabled);
            let response = call_tool_raw(
                server,
                "frontmatter",
                serde_json::json!({
                    "action": "get", "path": "note.md"
                }),
            )
            .await;
            assert!(response.get("error").is_none(), "{filter}: {response}");
            let properties: serde_json::Value =
                serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(properties["tag"], "saved");
        }
    }

    #[tokio::test]
    async fn edit_tools_reject_unrecognized_arguments_before_changing_notes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("Log.md");
        std::fs::write(&path, "Original").unwrap();
        let vault = Vault::open(&test_config(tmp.path())).await.unwrap();
        let server = || ObsidianMcp::new(vault.clone(), 0.25, test_runtime(), HashSet::new());

        for (name, arguments) in [
            (
                "note_delete",
                serde_json::json!({"path": "Log.md", "confirm": true, "dry_run": true}),
            ),
            (
                "note_write",
                serde_json::json!({"path": "Log.md", "content": "Replacement", "mode": "append"}),
            ),
            (
                "frontmatter",
                serde_json::json!({"path": "Log.md", "action": "set", "key": "draft", "value": false, "if_absent": true}),
            ),
        ] {
            let reply = call_tool_raw(server(), name, arguments).await;
            assert_eq!(
                std::fs::read_to_string(&path).ok().as_deref(),
                Some("Original"),
                "{name}"
            );
            assert_eq!(reply["result"]["isError"], true, "{reply}");
        }
        let server = server();
        for name in [
            "note_create",
            "note_write",
            "note_insert",
            "note_patch",
            "note_delete",
            "note_move",
            "frontmatter",
            "periodic",
        ] {
            let schema = &server.tool_router.get(name).unwrap().input_schema;
            assert_eq!(
                schema.get("additionalProperties"),
                Some(&false.into()),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn frontmatter_tool_inputs_publish_explicit_json_types() {
        let tmp = tempfile::tempdir().unwrap();
        create_test_vault(tmp.path());
        let vault = Vault::open(&test_config(tmp.path())).await.unwrap();
        let server = ObsidianMcp::new(vault, 0.25, test_runtime(), HashSet::new());

        let input_schema = |name: &str| {
            let tool = server
                .tool_router
                .get(name)
                .unwrap_or_else(|| panic!("missing tool '{name}'"));
            serde_json::Value::Object(tool.input_schema.as_ref().clone())
        };

        let note_create = input_schema("note_create");
        assert_eq!(
            note_create.pointer("/properties/frontmatter/type"),
            Some(&serde_json::json!(["object", "null"]))
        );
        assert_eq!(
            note_create.pointer("/properties/frontmatter/additionalProperties"),
            Some(&serde_json::json!(true))
        );

        let dynamic_types =
            serde_json::json!(["array", "boolean", "null", "number", "object", "string"]);
        for tool_name in ["frontmatter", "search_metadata"] {
            let schema = input_schema(tool_name);
            assert_eq!(
                schema.pointer("/properties/value/type"),
                Some(&dynamic_types),
                "unexpected value schema for '{tool_name}'"
            );
            assert!(
                !schema["required"]
                    .as_array()
                    .is_some_and(|required| required.contains(&serde_json::json!("value"))),
                "'value' must remain optional for '{tool_name}'"
            );
        }
    }

    #[test]
    fn portable_schemas_change_only_unsigned_integer_formats() {
        let raw = serde_json::json!({
            "properties": {
                "format": {"type": "string", "format": "date-time"},
                "code": {"type": "string", "format": "uint"},
                "mixed": {"type": ["integer", "string"], "format": "uint"},
                "signed": {"type": "integer", "format": "int64"},
                "count": {"type": ["integer", "null"], "format": "uint", "minimum": 1},
                "records": {"type": "array", "items": {"type": "integer", "format": "uint64"}}
            },
            "$defs": {"Level": {"type": "integer", "format": "uint8", "minimum": 0, "maximum": 255}},
            "default": {"type": "integer", "format": "uint"},
            "examples": [{"type": "integer", "format": "uint64"}]
        });
        let actual = portable_schema(raw.as_object().unwrap());
        let mut expected = raw.clone();
        for node in [
            "/properties/count",
            "/properties/records/items",
            "/$defs/Level",
        ] {
            expected
                .pointer_mut(node)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("format");
        }
        assert_eq!(actual.as_ref(), expected.as_object().unwrap());
    }

    #[tokio::test]
    async fn note_read_many_publishes_typed_input_and_output_schemas() {
        let tmp = tempfile::tempdir().unwrap();
        create_test_vault(tmp.path());
        let vault = Vault::open(&test_config(tmp.path())).await.unwrap();
        let server = ObsidianMcp::new(vault, 0.25, test_runtime(), HashSet::new());
        let tool = server
            .tool_router
            .get("note_read_many")
            .expect("missing note_read_many tool");

        let input_schema = serde_json::Value::Object(tool.input_schema.as_ref().clone());
        assert!(
            input_schema
                .pointer("/properties/max_files/format")
                .is_none()
        );
        assert_eq!(
            input_schema.pointer("/properties/paths/maxItems"),
            Some(&serde_json::json!(100))
        );
        assert_eq!(
            input_schema.pointer("/properties/max_files/maximum"),
            Some(&serde_json::json!(100))
        );
        assert_eq!(
            input_schema.pointer("/properties/max_bytes/maximum"),
            Some(&serde_json::json!(262144))
        );

        let output_schema = serde_json::Value::Object(
            tool.output_schema
                .as_ref()
                .expect("note_read_many must advertise outputSchema")
                .as_ref()
                .clone(),
        );
        assert_eq!(output_schema["type"], "object");
        assert!(
            output_schema
                .pointer("/properties/content_bytes/format")
                .is_none()
        );
        for field in ["notes", "skipped", "skipped_count", "content_bytes"] {
            assert!(
                output_schema["required"]
                    .as_array()
                    .is_some_and(|required| required.contains(&serde_json::json!(field))),
                "output schema must require '{field}'"
            );
        }
    }

    #[tokio::test]
    async fn cancelled_private_catalog_stops_after_the_first_open() {
        use crate::test_helpers::{EXACT_FILE_OPENS, private_scope};

        let dir = tempfile::tempdir().unwrap();
        let scope_id = "slack-t1-dm-u1";
        let granted = format!("Organize/Work/{scope_id}");
        let folder = dir.path().join(&granted);
        std::fs::create_dir_all(&folder).unwrap();
        let note = "---\nmemory_schema: slack-code/1\nsensitivity: normal\ntenant_id: tenant\n\
                    star_label: star\nworkspace_id: T1\naudience_kind: dm\naudience_id: U1\n---\nneedle";
        for name in ["one.md", "two.md"] {
            std::fs::write(folder.join(name), note).unwrap();
        }
        let cancelled = || EXACT_FILE_OPENS.get() > 0;
        let mut opens = Vec::new();
        for ranked in [false, true] {
            let mut config = test_config(dir.path());
            config.tantivy = ranked;
            let vault = Vault::open(&config)
                .await
                .unwrap()
                .with_read_scope(private_scope(scope_id, &granted))
                .unwrap();
            let batch = || notes::NoteReadManyParams {
                dir: Some(granted.clone()),
                ..Default::default()
            };
            assert_eq!(
                notes::note_read_many(&vault, batch())
                    .await
                    .unwrap()
                    .0
                    .notes
                    .len(),
                2
            );
            EXACT_FILE_OPENS.set(0);
            let result = notes::read_many(&vault, batch(), cancelled).await.unwrap();
            assert!(result.is_none());
            opens.push(EXACT_FILE_OPENS.take());
            let text = search::SearchTextParams {
                query: "needle".into(),
                ..Default::default()
            };
            let result = search::search_text_with_snippets(&vault, text, None, cancelled)
                .await
                .unwrap();
            assert_eq!(result.is_error, Some(true));
            assert!(result.structured_content.is_none());
            opens.push(EXACT_FILE_OPENS.take());
            let regex = search::SearchRegexParams {
                pattern: "needle".into(),
                ..Default::default()
            };
            let result = search::search_regex_with_snippets(&vault, regex, None, cancelled)
                .await
                .unwrap();
            assert_eq!(result.is_error, Some(true));
            assert!(result.structured_content.is_none());
            opens.push(EXACT_FILE_OPENS.take());
        }
        assert_eq!(opens, [1; 6]);
    }

    #[tokio::test]
    async fn cancelled_reads_and_searches_fail_without_partial_output() {
        use rmcp::model::{CallToolRequestParams, CallToolResponse, RequestId};
        use rmcp::service::{RequestContext, serve_directly};

        let tmp = tempfile::tempdir().unwrap();
        create_test_vault(tmp.path());
        let vault = Vault::open(&test_config(tmp.path())).await.unwrap();
        let server = ObsidianMcp::new(vault, 0.25, test_runtime(), HashSet::new());
        let (transport, _client) = tokio::io::duplex(128);
        let mut running = serve_directly(server, transport, None);
        for (tool, param, value) in [
            ("note_read_many", "dir", ""),
            ("search_text", "query", "note"),
            ("search_regex", "pattern", "note"),
        ] {
            let request = CallToolRequestParams::new(tool)
                .with_arguments(JsonObject::from_iter([(param.into(), Value::from(value))]));
            let context = RequestContext::new(RequestId::Number(1), running.peer().clone());
            context.ct.cancel();

            let response = running.service().call_tool(request, context).await.unwrap();
            let CallToolResponse::Complete(result) = response else {
                panic!("expected a terminal tool result");
            };
            assert_eq!(result.is_error, Some(true), "{tool}");
            assert!(result.structured_content.is_none(), "{tool}");
        }
        running.close().await.unwrap();
    }

    #[tokio::test]
    async fn note_read_many_raw_mcp_returns_matching_text_and_structured_content() {
        let tmp = tempfile::tempdir().unwrap();
        create_test_vault(tmp.path());
        std::fs::write(tmp.path().join("one.md"), "one").unwrap();
        std::fs::write(tmp.path().join("two.md"), "two").unwrap();
        let vault = Vault::open(&test_config(tmp.path())).await.unwrap();
        let server = ObsidianMcp::new(vault, 0.25, test_runtime(), HashSet::new());

        let response = call_tool_raw(
            server,
            "note_read_many",
            serde_json::json!({"paths": ["two.md", "one.md"]}),
        )
        .await;

        let text = response
            .pointer("/result/content/0/text")
            .and_then(serde_json::Value::as_str)
            .expect("missing compatibility text content");
        let text_value: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(text_value, response["result"]["structuredContent"]);
        assert_eq!(
            text_value.pointer("/notes/0/path"),
            Some(&serde_json::json!("two.md"))
        );
        assert_eq!(
            text_value.pointer("/notes/1/path"),
            Some(&serde_json::json!("one.md"))
        );
        assert_eq!(text_value["skipped_count"], 0);
    }

    #[tokio::test]
    async fn note_create_rejects_stringified_frontmatter_before_writing() {
        let tmp = tempfile::tempdir().unwrap();
        create_test_vault(tmp.path());
        let vault = Vault::open(&test_config(tmp.path())).await.unwrap();
        let server = ObsidianMcp::new(vault, 0.25, test_runtime(), HashSet::new());

        let response = call_tool_raw(
            server,
            "note_create",
            serde_json::json!({
                "path": "invalid.md",
                "content": "body",
                "frontmatter": "{\"tags\":[\"rust\",\"mcp\"]}"
            }),
        )
        .await;
        assert_eq!(response["result"]["isError"], true);
        assert!(
            response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("failed to deserialize parameters")
        );
        assert!(!tmp.path().join("invalid.md").exists());
    }
}
