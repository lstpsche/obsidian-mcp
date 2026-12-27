//! Utility tools: vault info and open-in-Obsidian.

use std::fmt::Write as _;
use std::path::Path;
use std::process::Stdio;

use rmcp::model::CallToolResult;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::daemon::protocol::{self, SemanticPhase, SemanticStatus};
use crate::error::{VaultError, VaultResult};
use crate::models::VaultStats;
use crate::vault::Vault;

use super::SemanticRuntime;

// ── vault_info ──────────────────────────────────────────────────────────

#[derive(Deserialize, JsonSchema, Default)]
pub struct VaultInfoParams {}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct VaultInfo {
    #[serde(flatten)]
    pub stats: VaultStats,
    pub vault_name: String,
    pub vault_path: String,
    /// Active exclusion glob patterns (merged from all sources).
    pub exclude_patterns: Vec<String>,
    /// Resolved external data directory, or `null` when using default (vault-root `.obsidian-mcp/`).
    pub mcp_data_dir: Option<String>,
    /// Passive status of the selected semantic backend; inspection never activates indexing.
    pub embeddings: EmbeddingInfo,
    /// Passive remote source status. Local output retains its existing shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::vault::storage::SourceStatus>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct PendingVaultInfo {
    vault_name: String,
    vault_path: String,
    mcp_data_dir: Option<String>,
    embeddings: EmbeddingInfo,
    source: crate::vault::storage::SourceStatus,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
#[schemars(extend("type" = "object"))]
pub(super) enum VaultInfoOutput {
    Ready(VaultInfo),
    Pending(PendingVaultInfo),
    Authenticated(AuthenticatedVaultInfo),
}

#[derive(Serialize, JsonSchema)]
pub(super) struct AuthenticatedVaultInfo {
    #[serde(flatten)]
    stats: VaultStats,
    vault_name: String,
    embeddings: EmbeddingInfo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingSource {
    Local,
    Daemon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingAvailability {
    Available,
    Disabled,
    Unavailable,
    Unattached,
    Unsupported,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct EmbeddingSnapshot {
    pub phase: SemanticPhase,
    /// A compatible snapshot can remain queryable while warming or degraded.
    pub queryable: bool,
    pub indexed_notes: usize,
    pub total_notes: usize,
    pub pending_notes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl From<SemanticStatus> for EmbeddingSnapshot {
    fn from(status: SemanticStatus) -> Self {
        Self {
            phase: status.phase,
            queryable: status.ready,
            indexed_notes: status.indexed_notes,
            total_notes: status.total_notes,
            pending_notes: status.pending_notes,
            last_error: status.last_error,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct EmbeddingInfo {
    pub source: EmbeddingSource,
    pub availability: EmbeddingAvailability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<EmbeddingSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

async fn embedding_info(vault: &Vault, runtime: &SemanticRuntime) -> VaultResult<EmbeddingInfo> {
    if vault.is_authenticated() || vault.is_remote() || runtime.uses_local_backend() {
        #[cfg(has_embeddings)]
        {
            let status = match vault
                .catalog_work(|vault| {
                    if vault.is_authenticated() {
                        vault.authenticated_embedding_status()
                    } else {
                        Ok(vault.embedding_status())
                    }
                })
                .await
            {
                Ok(status) => status,
                Err(error) if vault.is_authenticated() => return Err(error),
                Err(error) => {
                    return Ok(EmbeddingInfo {
                        source: EmbeddingSource::Local,
                        availability: EmbeddingAvailability::Unavailable,
                        status: None,
                        error: Some(error.to_string()),
                    });
                }
            };
            let status = status.map(|status| EmbeddingSnapshot {
                phase: match status.phase {
                    crate::vault::embedding_runtime::EmbeddingPhase::Warming => {
                        SemanticPhase::Warming
                    }
                    crate::vault::embedding_runtime::EmbeddingPhase::Ready => SemanticPhase::Ready,
                    crate::vault::embedding_runtime::EmbeddingPhase::Degraded => {
                        SemanticPhase::Degraded
                    }
                },
                queryable: status.queryable,
                indexed_notes: status.indexed_notes,
                total_notes: status.total_notes,
                pending_notes: status.pending_notes,
                last_error: status.last_error,
            });
            return Ok(EmbeddingInfo {
                source: EmbeddingSource::Local,
                availability: if status.is_some() {
                    EmbeddingAvailability::Available
                } else if vault.embeddings_requested() {
                    EmbeddingAvailability::Unavailable
                } else {
                    EmbeddingAvailability::Disabled
                },
                error: (status.is_none() && vault.embeddings_requested())
                    .then(|| "semantic source initialization is incomplete".to_owned()),
                status,
            });
        }
        #[cfg(not(has_embeddings))]
        return Ok(EmbeddingInfo {
            source: EmbeddingSource::Local,
            availability: EmbeddingAvailability::Unsupported,
            status: None,
            error: Some("this binary was compiled without a local embedding backend".into()),
        });
    }

    let Some(client) = runtime.resolved_daemon_client() else {
        return Ok(EmbeddingInfo {
            source: EmbeddingSource::Daemon,
            availability: EmbeddingAvailability::Unavailable,
            status: None,
            error: Some(
                runtime
                    .daemon_unavailable_reason
                    .clone()
                    .unwrap_or_else(|| "semantic daemon client is not initialized".into()),
            ),
        });
    };
    let status = async {
        runtime.ensure_daemon_health().await?;
        client
            .vault_status(
                vault.root(),
                &protocol::IndexScope::new(vault.exclude().patterns()),
            )
            .await
    }
    .await;
    Ok(match status {
        Ok(status) => EmbeddingInfo {
            source: EmbeddingSource::Daemon,
            availability: EmbeddingAvailability::Available,
            status: Some(status.into()),
            error: None,
        },
        Err(error) => EmbeddingInfo {
            source: EmbeddingSource::Daemon,
            availability: match &error {
                VaultError::DaemonRpc { code, .. } if *code == protocol::ERR_VAULT_NOT_ATTACHED => {
                    EmbeddingAvailability::Unattached
                }
                VaultError::DaemonRpc { code, .. }
                    if matches!(
                        *code,
                        protocol::ERR_METHOD_NOT_FOUND | protocol::ERR_UNSUPPORTED_CAPABILITY
                    ) =>
                {
                    EmbeddingAvailability::Unsupported
                }
                _ => EmbeddingAvailability::Unavailable,
            },
            status: None,
            error: Some(error.to_string()),
        },
    })
}

/// Return aggregate vault statistics.
pub async fn vault_info(
    vault: &Vault,
    runtime: &SemanticRuntime,
    _params: VaultInfoParams,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let stats = vault.catalog_work(|vault| vault.vault_stats()).await;
    let vault_name = crate::vault::path::logical_file_name(vault.root())
        .unwrap_or_default()
        .to_owned();
    if vault.is_scoped() {
        let stats = stats?;
        let mut embeddings = embedding_info(vault, runtime).await?;
        if !vault.is_authenticated() {
            // The private reader shares source-wide semantic progress.
            embeddings.status = None;
        } else if let Some(status) = &mut embeddings.status
            && status.last_error.is_some()
        {
            status.last_error =
                Some("Semantic indexing is unavailable; contact the vault owner".into());
        }
        if embeddings.error.is_some() {
            embeddings.error =
                Some("Semantic service is unavailable; contact the vault owner".into());
        }
        return super::output::json(&VaultInfoOutput::Authenticated(AuthenticatedVaultInfo {
            stats,
            vault_name,
            embeddings,
        }));
    }
    let source = vault.source_status();
    let vault_path = vault.source_location();
    let mcp_data_dir = vault
        .resolved_mcp_data()
        .and_then(|path| (Some(path) != vault.mcp_home()).then(|| path.display().to_string()));
    let embeddings = embedding_info(vault, runtime).await?;
    let catalog_unavailable = matches!(
        &stats,
        Err(VaultError::Storage {
            kind: crate::error::StorageErrorKind::Warming
                | crate::error::StorageErrorKind::Unavailable,
            ..
        })
    );
    if let Some(source) = source.as_ref()
        && (!vault.catalog_ready() || source.availability == "unavailable" || catalog_unavailable)
    {
        return super::output::json(&VaultInfoOutput::Pending(PendingVaultInfo {
            vault_name,
            vault_path,
            mcp_data_dir,
            embeddings,
            source: source.clone(),
        }));
    }
    let info = VaultInfo {
        stats: stats?,
        vault_name,
        vault_path,
        exclude_patterns: vault.exclude().patterns().to_vec(),
        mcp_data_dir,
        embeddings,
        source,
    };
    super::output::json(&VaultInfoOutput::Ready(info))
}

// ── open_in_obsidian ────────────────────────────────────────────────────

#[derive(Deserialize, JsonSchema, Default)]
pub struct OpenInObsidianParams {
    /// Note path relative to vault root.
    pub path: String,
    /// Ask Obsidian to open the note in a new tab group.
    #[serde(default)]
    pub new_leaf: bool,
}

/// Open a note in the Obsidian app via the `obsidian://` URI scheme.
pub async fn open_in_obsidian(
    vault: &Vault,
    params: OpenInObsidianParams,
) -> Result<CallToolResult, rmcp::ErrorData> {
    if vault.is_authenticated() {
        return Err(rmcp::ErrorData::new(
            rmcp::model::ErrorCode::INVALID_REQUEST,
            "Opening the owner's Obsidian application is unavailable to authenticated clients",
            None::<serde_json::Value>,
        ));
    }
    if vault.is_remote() {
        return Err(rmcp::ErrorData::new(
            rmcp::model::ErrorCode::INVALID_REQUEST,
            "A remote-only vault cannot be opened in the local Obsidian application",
            None::<serde_json::Value>,
        ));
    }
    let requested_path = Path::new(&params.path);
    let uri_path = match vault.canonical_existing_relative_path(requested_path).await {
        Ok(path) => path,
        Err(VaultError::NoteNotFound(_)) => {
            vault.validate_path(requested_path).await?;
            requested_path.to_owned()
        }
        Err(err) => return Err(err.into()),
    };

    let uri_path = crate::vault::path::logical_separators(&uri_path);
    let uri_path = uri_path.to_string_lossy();
    let vault_name = vault
        .root()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut uri = format!(
        "obsidian://open?vault={}&file={}",
        percent_encode(&vault_name),
        percent_encode(&uri_path),
    );

    if params.new_leaf {
        uri.push_str("&paneType=split");
    }

    launch_uri(&uri)?;

    super::output::message(format!("Requested that Obsidian open {uri_path}"))
}

/// Percent-encode a string for use in URI query parameters.
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Launch a URI using the platform's default handler.
fn launch_uri(uri: &str) -> Result<(), VaultError> {
    let launcher = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "linux") {
        "xdg-open"
    } else if cfg!(target_os = "windows") {
        "explorer"
    } else {
        return Err(VaultError::Other(
            "unsupported platform for opening URIs".into(),
        ));
    };

    let mut child = tokio::process::Command::new(launcher)
        .arg(uri)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| VaultError::Other(format!("failed to launch Obsidian URI: {e}")))?;
    // xdg-open can stay alive for the lifetime of the desktop application.
    tokio::spawn(async move {
        match child.wait().await {
            Ok(status) if status.success() => {}
            // Explorer may exit with code 1 after handing the URI to its handler.
            Ok(status) if cfg!(windows) => tracing::debug!(%status, "Explorer URI launcher exited"),
            Ok(status) => tracing::warn!(%status, "Obsidian URI launcher exited unsuccessfully"),
            Err(error) => tracing::warn!(%error, "failed to wait for Obsidian URI launcher"),
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SemanticMode;
    use crate::test_helpers::{create_test_vault, test_config};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn test_runtime(mode: SemanticMode) -> SemanticRuntime {
        SemanticRuntime {
            mode,
            pending_daemon_bootstrap: None,
            daemon_client: None,
            daemon_unavailable_reason: None,
            prefetch_count: 50,
            attachments: Default::default(),
            local_fallback_active: Arc::new(AtomicBool::new(false)),
            daemon_health_pending: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    #[cfg(unix)]
    fn test_daemon_health(capabilities: Vec<String>) -> protocol::HealthResult {
        protocol::HealthResult {
            daemon_version: env!("CARGO_PKG_VERSION").into(),
            daemon_api_version: protocol::DAEMON_API_VERSION,
            pid: 1,
            status: "ok".into(),
            uptime_ms: 1,
            model_name: "test-model".into(),
            semantic_home: "/tmp/semantic".into(),
            capabilities,
        }
    }

    fn assert_info_schema(result: &CallToolResult) -> serde_json::Value {
        let structured = result.structured_content.as_ref().unwrap();
        let schema = serde_json::to_value(schemars::schema_for!(VaultInfo)).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        validator.validate(structured).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(crate::test_helpers::extract_text(result))
                .unwrap(),
            *structured
        );
        structured.clone()
    }

    #[test]
    fn initializing_source_info_has_no_fabricated_aggregate_counts() {
        let pending = VaultInfoOutput::Pending(PendingVaultInfo {
            vault_name: "notes".into(),
            vault_path: "sftp://vault-server/notes".into(),
            mcp_data_dir: None,
            embeddings: EmbeddingInfo {
                source: EmbeddingSource::Local,
                availability: EmbeddingAvailability::Unavailable,
                status: None,
                error: Some("source initialization is incomplete".into()),
            },
            source: crate::vault::storage::SourceStatus {
                kind: "sftp".into(),
                location: "sftp://vault-server/notes".into(),
                availability: "initializing".into(),
                catalog_phase: "warming".into(),
                last_scan: None,
                last_verification: None,
                error: None,
            },
        });
        let value = serde_json::to_value(&pending).unwrap();
        for field in [
            "total_notes",
            "total_files",
            "total_tags",
            "total_links",
            "vault_size_bytes",
        ] {
            assert!(value.get(field).is_none());
        }
        let schema = serde_json::to_value(schemars::schema_for!(VaultInfoOutput)).unwrap();
        jsonschema::validator_for(&schema)
            .unwrap()
            .validate(&value)
            .unwrap();
    }

    #[tokio::test]
    async fn vault_info_returns_stats() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("note.md"), "# Hello")
            .await
            .unwrap();

        let result = vault_info(
            &vault,
            &test_runtime(SemanticMode::Local),
            VaultInfoParams {},
        )
        .await;
        assert!(result.is_ok());

        let call_result = result.unwrap();
        assert_info_schema(&call_result);
        let json_str = call_result.content[0]
            .as_text()
            .expect("expected text content")
            .text
            .as_str();
        let info: VaultInfo = serde_json::from_str(json_str).unwrap();
        assert_eq!(info.stats.total_notes, 1);
        assert_eq!(info.stats.excluded_notes, 0);
        assert!(info.exclude_patterns.is_empty());
        assert!(info.mcp_data_dir.is_none());
        assert!(!info.vault_path.is_empty());
        assert_eq!(info.embeddings.source, EmbeddingSource::Local);
        assert!(info.embeddings.status.is_none());
        #[cfg(has_embeddings)]
        assert_eq!(
            info.embeddings.availability,
            EmbeddingAvailability::Disabled
        );
        #[cfg(not(has_embeddings))]
        assert_eq!(
            info.embeddings.availability,
            EmbeddingAvailability::Unsupported
        );
    }

    #[tokio::test]
    async fn vault_info_reports_daemon_unavailable_without_changing_owner() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();
        let mut runtime = test_runtime(SemanticMode::Auto);
        runtime.daemon_unavailable_reason = Some("daemon connection timed out".into());
        let result = vault_info(&vault, &runtime, VaultInfoParams {})
            .await
            .unwrap();
        let info = assert_info_schema(&result);
        assert_eq!(info["embeddings"]["source"], "daemon");
        assert_eq!(info["embeddings"]["availability"], "unavailable");
        assert_eq!(info["embeddings"]["error"], "daemon connection timed out");
        assert!(info["embeddings"].get("status").is_none());
        assert!(!runtime.uses_local_backend());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vault_info_uses_only_passive_daemon_status_and_preserves_provenance() {
        use crate::client::semantic_daemon::{DaemonConnectPolicy, SemanticDaemonClient};
        use crate::daemon::server::IpcEndpoint;
        use serde_json::json;
        use tokio::io::{AsyncWriteExt, BufReader};

        let cases = [
            (
                json!({"result": {
                    "phase": "degraded", "ready": true, "indexed_notes": 2,
                    "total_notes": 2, "pending_notes": 2, "last_error": "embedding API request timed out"
                }}),
                "available",
            ),
            (
                json!({"error": {"code": protocol::ERR_VAULT_NOT_ATTACHED, "message": "vault not attached"}}),
                "unattached",
            ),
            (
                json!({"error": {"code": protocol::ERR_METHOD_NOT_FOUND, "message": "unknown method"}}),
                "unsupported",
            ),
            (
                json!({"error": {"code": protocol::ERR_INTERNAL, "message": "status unavailable"}}),
                "unavailable",
            ),
        ];
        for (mut response, availability) in cases {
            let dir = tempfile::tempdir().unwrap();
            create_test_vault(dir.path());
            let vault = Vault::open(&test_config(dir.path())).await.unwrap();
            let socket_path = dir.path().join("semanticd.sock");
            let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
            let expected_root = vault.root().display().to_string();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let request = crate::test_daemon_rpc::scoped_request(
                    &mut BufReader::new(reader),
                    &mut writer,
                )
                .await;
                assert_eq!(request["method"], "vault_status");
                assert_eq!(
                    request["params"],
                    json!({"vault_root": expected_root, "index_scope":protocol::IndexScope::default()})
                );
                response["jsonrpc"] = json!("2.0");
                response["id"] = request["id"].clone();
                writer
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            });
            let mut runtime = test_runtime(SemanticMode::Auto);
            runtime.daemon_client = Some(SemanticDaemonClient::with_health(
                IpcEndpoint::UnixSocket(socket_path),
                DaemonConnectPolicy {
                    retries: 0,
                    ..Default::default()
                },
                test_daemon_health(protocol::semantic_capabilities()),
            ));
            let result = vault_info(&vault, &runtime, VaultInfoParams {})
                .await
                .unwrap();
            let info = assert_info_schema(&result);
            assert_eq!(info["embeddings"]["source"], "daemon");
            assert_eq!(info["embeddings"]["availability"], availability);
            if availability == "available" {
                assert_eq!(info["embeddings"]["status"]["phase"], "degraded");
                assert_eq!(info["embeddings"]["status"]["queryable"], true);
                assert_eq!(info["embeddings"]["status"]["indexed_notes"], 2);
                assert_eq!(info["embeddings"]["status"]["pending_notes"], 2);
            } else {
                assert!(info["embeddings"].get("status").is_none());
                assert!(info["embeddings"]["error"].is_string());
            }
            assert!(!runtime.attachments.is_attached());
            assert!(!runtime.uses_local_backend());
            server.await.unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vault_info_rechecks_unsupported_evidence_without_attaching() {
        use crate::client::semantic_daemon::{DaemonConnectPolicy, SemanticDaemonClient};
        use crate::daemon::server::IpcEndpoint;
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();
        let socket_path = dir.path().join("semantic.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut line = String::new();
            BufReader::new(reader).read_line(&mut line).await.unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "health");
            let response = json!({
                "jsonrpc": "2.0", "id": request["id"],
                "result": test_daemon_health(Vec::new())
            });
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        });
        let mut runtime = test_runtime(SemanticMode::Auto);
        runtime.daemon_client = Some(SemanticDaemonClient::with_health(
            IpcEndpoint::UnixSocket(socket_path),
            DaemonConnectPolicy {
                retries: 0,
                ..Default::default()
            },
            test_daemon_health(Vec::new()),
        ));

        let result = vault_info(&vault, &runtime, VaultInfoParams {})
            .await
            .unwrap();
        let info = assert_info_schema(&result);
        assert_eq!(info["embeddings"]["source"], "daemon");
        assert_eq!(info["embeddings"]["availability"], "unsupported");
        assert!(info["embeddings"].get("status").is_none());
        assert!(
            info["embeddings"]["error"]
                .as_str()
                .unwrap()
                .contains(protocol::SEMANTIC_SOURCE_EVIDENCE_CAPABILITY)
        );
        assert!(!runtime.attachments.is_attached());
        assert!(!runtime.uses_local_backend());
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("passive inspection must recheck daemon health")
            .unwrap();
    }

    #[tokio::test]
    async fn open_in_obsidian_rejects_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = open_in_obsidian(
            &vault,
            OpenInObsidianParams {
                path: "../../etc/passwd".into(),
                new_leaf: false,
            },
        )
        .await;

        assert!(result.is_err());
    }

    #[test]
    fn percent_encode_preserves_safe_chars() {
        assert_eq!(percent_encode("hello"), "hello");
        assert_eq!(percent_encode("my-note_v2.md"), "my-note_v2.md");
    }

    #[test]
    fn percent_encode_encodes_special_chars() {
        assert_eq!(percent_encode("path/to/note"), "path%2Fto%2Fnote");
        assert_eq!(percent_encode("hello world"), "hello%20world");
        assert_eq!(percent_encode("a&b=c"), "a%26b%3Dc");
        assert_eq!(percent_encode("100%"), "100%25");
    }

    #[test]
    fn percent_encode_handles_unicode() {
        let encoded = percent_encode("café");
        assert!(encoded.contains('%'));
        assert!(encoded.starts_with("caf"));
    }
}
