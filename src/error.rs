//! Unified `VaultError` type and conversion to `rmcp::ErrorData`.

use std::path::PathBuf;

use rmcp::model::ErrorCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageErrorKind {
    Unavailable,
    PermissionDenied,
    Unsupported,
    Protocol,
    RemoteFailure,
    ProjectionFailure,
    InvalidSource,
    Conflict,
    IdentityChanged,
    Warming,
    ResourceLimit,
}

/// The destination outcome, independently of local index publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutationOutcome {
    NotDispatched,
    NotCommitted,
    Committed,
    Unknown,
}

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("Access denied for {path}")]
    AccessDenied { path: PathBuf, visible: bool },

    #[error("Authorization failed: {0}")]
    Authorization(String),

    #[error(
        "Storage {operation} failed{at}{path}: {message} (outcome: {outcome:?})",
        at = if .path.is_empty() { "" } else { " for " }
    )]
    Storage {
        operation: String,
        path: String,
        kind: StorageErrorKind,
        message: String,
        outcome: MutationOutcome,
    },
    #[error("Note not found: {0}")]
    NoteNotFound(PathBuf),

    #[error("Directory not found: {0}")]
    DirectoryNotFound(PathBuf),

    #[error("Invalid path: {0}")]
    InvalidPath(String),

    #[error("Invalid source range: {0}")]
    InvalidSourceRange(String),

    #[error("Note changed since the requested revision: {path}")]
    SourceChanged {
        path: PathBuf,
        expected_revision: String,
        current_revision: String,
    },

    #[error("Semantic resource limit exceeded for {resource}: {actual} (maximum {limit})")]
    SemanticResourceLimit {
        resource: String,
        actual: usize,
        limit: usize,
    },

    #[error("Embedding input has {tokens} tokens (maximum {max_tokens})")]
    EmbeddingInputTooLong { tokens: usize, max_tokens: usize },

    #[error("Embedding configuration error: {0}")]
    EmbeddingConfiguration(String),

    #[error("Embedding cache requires rebuilding: {0}")]
    EmbeddingCacheIncompatible(String),

    #[error("Embedding request failed: {message}")]
    EmbeddingRequest {
        message: String,
        retryable: bool,
        retry_after: Option<std::time::Duration>,
    },

    #[error("Frontmatter parse error in {path}: {source}")]
    FrontmatterParse {
        path: PathBuf,
        source: serde_yaml::Error,
    },

    #[error("Invalid frontmatter for {path}: expected a JSON object, got {actual}")]
    InvalidFrontmatter { path: PathBuf, actual: &'static str },

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("File already exists: {0}")]
    AlreadyExists(PathBuf),

    #[error("Patch target not found: {target_type} '{target}' in {path}")]
    PatchTargetNotFound {
        path: PathBuf,
        target_type: String,
        target: String,
    },

    #[error("Invalid vault path: {0} is outside vault root")]
    OutsideVault(PathBuf),

    #[error("Invalid regex pattern '{pattern}': {source}")]
    InvalidRegex {
        pattern: String,
        source: regex::Error,
    },

    #[error("Invalid date format '{format}' for a date without a time: {source}")]
    InvalidDateFormat {
        format: String,
        source: std::fmt::Error,
    },

    #[error("Watcher error: {0}")]
    Watcher(String),

    #[error("Tantivy index error: {0}")]
    Tantivy(#[from] tantivy::TantivyError),

    #[error("Embedding error: {0}")]
    Embedding(String),

    #[error("Daemon IPC error: {0}")]
    DaemonIpc(String),

    #[error("Daemon protocol error: {0}")]
    DaemonProtocol(String),

    #[error("Daemon unavailable: {0}")]
    DaemonUnavailable(String),

    #[error("Daemon RPC error ({code}): {message}")]
    DaemonRpc {
        code: i64,
        message: String,
        data: Option<serde_json::Value>,
    },

    #[error("Daemon request timed out after {timeout_ms}ms: {operation}")]
    DaemonTimeout { operation: String, timeout_ms: u64 },

    #[error("Daemon bootstrap error: {0}")]
    DaemonBootstrap(String),

    #[error("{0}")]
    Other(String),
}

pub type VaultResult<T> = Result<T, VaultError>;

impl From<crate::access::store::AccessError> for VaultError {
    fn from(error: crate::access::store::AccessError) -> Self {
        match error {
            crate::access::store::AccessError::Denied { path, visible } => {
                Self::AccessDenied { path, visible }
            }
            other => Self::Authorization(other.to_string()),
        }
    }
}

impl VaultError {
    /// Finite operator diagnostics for delegated work. Provider/parser messages
    /// may echo source bytes, so authenticated logs must not format those values.
    pub(crate) fn diagnostic_category(&self) -> &'static str {
        match self {
            Self::AccessDenied { .. } => "permission_denied",
            Self::Authorization(_) => "authorization_unavailable",
            Self::Storage { .. } => "storage_error",
            Self::NoteNotFound(_) | Self::DirectoryNotFound(_) => "not_found",
            Self::InvalidPath(_) | Self::OutsideVault(_) => "invalid_path",
            Self::SourceChanged { .. } => "source_changed",
            Self::Io(_) => "io_error",
            Self::FrontmatterParse { .. } | Self::InvalidFrontmatter { .. } => {
                "invalid_frontmatter"
            }
            Self::EmbeddingRequest { .. } => "provider_error",
            Self::EmbeddingCacheIncompatible(_) => "cache_incompatible",
            Self::EmbeddingConfiguration(_) => "embedding_configuration",
            Self::Embedding(_) => "embedding_error",
            Self::SemanticResourceLimit { .. } => "resource_limit",
            Self::EmbeddingInputTooLong { .. } => "input_too_long",
            Self::Tantivy(_) => "lexical_index_error",
            Self::Watcher(_) => "watcher_error",
            Self::DaemonIpc(_)
            | Self::DaemonProtocol(_)
            | Self::DaemonUnavailable(_)
            | Self::DaemonRpc { .. }
            | Self::DaemonTimeout { .. }
            | Self::DaemonBootstrap(_) => "daemon_error",
            Self::InvalidSourceRange(_)
            | Self::AlreadyExists(_)
            | Self::PatchTargetNotFound { .. }
            | Self::InvalidDateFormat { .. }
            | Self::InvalidRegex { .. } => "invalid_operation",
            Self::Other(_) => "internal_error",
        }
    }

    pub fn storage(
        operation: impl Into<String>,
        path: impl Into<String>,
        kind: StorageErrorKind,
        message: impl Into<String>,
    ) -> Self {
        Self::Storage {
            operation: operation.into(),
            path: path.into(),
            kind,
            message: message.into(),
            outcome: MutationOutcome::NotDispatched,
        }
    }

    pub fn with_mutation_outcome(self, outcome: MutationOutcome) -> Self {
        match self {
            Self::Storage {
                operation,
                path,
                kind,
                message,
                ..
            } => Self::Storage {
                operation,
                path,
                kind,
                message,
                outcome,
            },
            other => other,
        }
    }

    pub(crate) const SNIPPET_COUNT: &str = "search snippets";
    pub(crate) const SNIPPET_BYTES: &str = "search context bytes";

    pub(crate) fn is_search_result_limit(&self) -> bool {
        matches!(self, Self::SemanticResourceLimit { resource, .. }
            if matches!(resource.as_str(), Self::SNIPPET_COUNT | Self::SNIPPET_BYTES))
    }

    /// Only classify invalid arguments at a search boundary. Tantivy's
    /// underlying parser diagnostics may include the full query.
    pub(crate) fn lexical_input_hint(&self) -> Option<&'static str> {
        if matches!(self, Self::InvalidRegex { .. }) {
            return Some("Cannot match the search literals. Shorten the query.");
        }
        matches!(self, Self::Tantivy(tantivy::TantivyError::InvalidArgument(_))).then_some(
            "Invalid indexed search expression. Try plain words, quote a phrase, or use search_regex for literal symbols.",
        )
    }

    pub(crate) fn is_not_found(&self) -> bool {
        matches!(self, Self::NoteNotFound(_) | Self::DirectoryNotFound(_))
            || matches!(self, Self::Io(err) if err.kind() == std::io::ErrorKind::NotFound)
    }
}

impl From<VaultError> for rmcp::ErrorData {
    fn from(err: VaultError) -> Self {
        if err.is_search_result_limit() {
            return Self::invalid_params(
                "Search result exceeds the snippet count or size limit. Narrow the search, set max_matches_per_file to 1, or reduce context_length or max_results.",
                Some(serde_json::json!({"code": "search_result_limit"})),
            );
        }
        if let VaultError::Authorization(_) = &err {
            return Self::new(
                ErrorCode::INTERNAL_ERROR,
                "Authorization is unavailable; contact the vault owner",
                Some(serde_json::json!({"code": "authorization_unavailable"})),
            );
        }
        if let VaultError::AccessDenied { path, visible } = &err {
            return if *visible {
                Self::new(
                    ErrorCode::INVALID_REQUEST,
                    "Permission denied",
                    Some(serde_json::json!({"code": "permission_denied", "path": path})),
                )
            } else {
                Self::new(
                    ErrorCode::RESOURCE_NOT_FOUND,
                    "Resource not found",
                    None::<serde_json::Value>,
                )
            };
        }
        let code = match &err {
            VaultError::AccessDenied { .. } | VaultError::Authorization(_) => {
                ErrorCode::INTERNAL_ERROR
            }
            VaultError::Storage { kind, .. } => match kind {
                StorageErrorKind::Warming
                | StorageErrorKind::Conflict
                | StorageErrorKind::IdentityChanged
                | StorageErrorKind::Unsupported => ErrorCode::INVALID_REQUEST,
                _ => ErrorCode::INTERNAL_ERROR,
            },
            VaultError::NoteNotFound(_) | VaultError::DirectoryNotFound(_) => {
                ErrorCode::RESOURCE_NOT_FOUND
            }
            VaultError::InvalidPath(_)
            | VaultError::InvalidSourceRange(_)
            | VaultError::EmbeddingInputTooLong { .. }
            | VaultError::OutsideVault(_)
            | VaultError::AlreadyExists(_)
            | VaultError::InvalidFrontmatter { .. }
            | VaultError::PatchTargetNotFound { .. }
            | VaultError::InvalidDateFormat { .. }
            | VaultError::InvalidRegex { .. } => ErrorCode::INVALID_PARAMS,
            VaultError::FrontmatterParse { .. } => ErrorCode::PARSE_ERROR,
            VaultError::Io(_)
            | VaultError::SemanticResourceLimit { .. }
            | VaultError::EmbeddingConfiguration(_)
            | VaultError::EmbeddingCacheIncompatible(_)
            | VaultError::EmbeddingRequest { .. }
            | VaultError::Watcher(_)
            | VaultError::Tantivy(_)
            | VaultError::Embedding(_)
            | VaultError::DaemonIpc(_)
            | VaultError::DaemonProtocol(_)
            | VaultError::DaemonTimeout { .. }
            | VaultError::DaemonBootstrap(_)
            | VaultError::Other(_) => ErrorCode::INTERNAL_ERROR,
            VaultError::DaemonUnavailable(_) | VaultError::SourceChanged { .. } => {
                ErrorCode::INVALID_REQUEST
            }
            VaultError::DaemonRpc { code, .. } => match *code {
                -32700 => ErrorCode::PARSE_ERROR,
                -32602 => ErrorCode::INVALID_PARAMS,
                -32600 | -32601 | -32010 | -32011 | -32020 | -32030 | -32031 | -32040 => {
                    ErrorCode::INVALID_REQUEST
                }
                _ => ErrorCode::INTERNAL_ERROR,
            },
        };
        let data = match &err {
            VaultError::Storage {
                operation,
                path,
                kind,
                outcome,
                ..
            } => Some(serde_json::json!({
                "code": "storage_error", "operation": operation, "path": path,
                "kind": kind, "outcome": outcome,
            })),
            VaultError::DaemonRpc { data, .. } => data.clone(),
            VaultError::SourceChanged {
                path,
                expected_revision,
                current_revision,
            } => Some(serde_json::json!({
                "code": "source_changed",
                "path": path,
                "expected_revision": expected_revision,
                "current_revision": current_revision,
            })),
            VaultError::EmbeddingInputTooLong { tokens, max_tokens } => {
                Some(serde_json::json!({"tokens": tokens, "max_tokens": max_tokens}))
            }
            _ => None,
        };
        rmcp::ErrorData::new(code, err.to_string(), data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_failure_preserves_mutation_uncertainty_at_mcp_boundary() {
        let error: rmcp::ErrorData = VaultError::storage(
            "replace",
            "note.md",
            StorageErrorKind::Unavailable,
            "connection closed before acknowledgment",
        )
        .with_mutation_outcome(MutationOutcome::Unknown)
        .into();
        let data = error.data.unwrap();
        assert_eq!(data["outcome"], "unknown");
        assert_eq!(data["operation"], "replace");
        assert_eq!(data["kind"], "unavailable");
        assert!(
            error
                .message
                .starts_with("Storage replace failed for note.md:")
        );
        assert!(error.message.contains("before acknowledgment"));
    }
}
