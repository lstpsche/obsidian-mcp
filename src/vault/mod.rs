//! Vault layer for a local or remote folder of Markdown notes.
//!
//! Knows nothing about MCP; provides the data model and I/O primitives
//! that tool handlers delegate to.

mod access_source;
#[cfg(has_embeddings)]
mod authenticated_semantic;
pub(crate) mod authorized_index;
mod data;
pub mod exclude;
pub mod frontmatter;
pub mod fs;
pub mod index;
pub mod parser;
pub mod patch;
pub mod path;
pub mod periodic;
pub mod search_utils;
pub mod source;
pub mod storage;
pub mod tantivy_index;
pub mod watcher;
pub mod wikilink;

#[cfg(has_embeddings)]
pub(crate) mod embedding_chunks;
#[cfg(has_embeddings)]
pub(crate) mod embedding_input;
#[cfg(has_embeddings)]
pub mod embedding_runtime;
#[cfg(has_embeddings)]
pub mod embeddings;
#[cfg(has_embeddings)]
pub(crate) mod semantic_results;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use storage::{SourceStatus, Storage, native as source_work};

use futures_util::{FutureExt, StreamExt, stream};
use jiff::{ZonedDateTime, civil::Date};
use notify_debouncer_mini::Debouncer;

use crate::access::ReadScope;
use crate::access::store::AuthorizedClient;
use crate::config::Config;
use crate::error::{VaultError, VaultResult};
use crate::models::{
    DocumentMap, FileStat, NoteMetadata, NotePeriod, PatchRequest, SearchField, SearchResult,
    VaultStats, WikiLink,
};
#[cfg(has_embeddings)]
use crate::models::{SemanticCoverage, SemanticPage};

use self::exclude::ExcludeSet;
use self::index::VaultIndex;
use self::search_utils::{LexicalResult, SnippetBudget, Snippets};
use self::tantivy_index::TantivyIndex;
use self::watcher::ChangeWatcher;

#[cfg(has_embeddings)]
type EmbeddingLoaderFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = VaultResult<Arc<dyn embeddings::Embedder>>>
            + Send
            + 'static,
    >,
>;
#[cfg(not(has_embeddings))]
type EmbeddingLoaderFuture = ();

fn private_read_error(path: &Path, error: VaultError) -> VaultError {
    match error {
        VaultError::NoteNotFound(_)
        | VaultError::DirectoryNotFound(_)
        | VaultError::AccessDenied { .. }
        | VaultError::SemanticResourceLimit { .. } => VaultError::NoteNotFound(path.to_owned()),
        #[cfg(unix)]
        VaultError::Io(ref io) if io.raw_os_error() == Some(libc::ELOOP) => {
            VaultError::NoteNotFound(path.to_owned())
        }
        VaultError::Io(ref io)
            if matches!(
                io.kind(),
                std::io::ErrorKind::InvalidData
                    | std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::NotADirectory
                    | std::io::ErrorKind::IsADirectory
                    | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            VaultError::NoteNotFound(path.to_owned())
        }
        other => other,
    }
}

/// Only skip an indexed native key when it vanished or changed type. A read
/// failure on a selected note would otherwise look like a successful search.
fn skip_changed_search_candidate(path: &Path, error: VaultError) -> VaultResult<()> {
    use crate::error::StorageErrorKind;
    use std::io::ErrorKind;

    if fs::skip_changed_entry(&error) {
        return Ok(());
    }
    let VaultError::Io(source) = error else {
        return Err(error);
    };
    let kind = match source.kind() {
        ErrorKind::InvalidData => StorageErrorKind::InvalidSource,
        ErrorKind::PermissionDenied => StorageErrorKind::PermissionDenied,
        _ => StorageErrorKind::Unavailable,
    };
    // Preserve native diagnostics, but never echo arbitrary decoder text.
    let message = match source.kind() {
        ErrorKind::InvalidData => "note is not valid UTF-8".to_owned(),
        _ if source.raw_os_error().is_some() => source.to_string(),
        kind => kind.to_string(),
    };
    Err(VaultError::storage(
        "read",
        path.to_string_lossy(),
        kind,
        message,
    ))
}

async fn read_search_matches(
    batch: &storage::ObservedBatch<'_>,
    path: &Path,
    max_bytes: Option<usize>,
    regex: regex::Regex,
    mut snippets: SnippetBudget,
    reservation: Option<tokio::sync::OwnedSemaphorePermit>,
) -> VaultResult<Snippets> {
    // Admission may have waited for buffers. Once sent, finish the whole read.
    snippets.check_cancelled()?;
    let read = match max_bytes {
        Some(max_bytes) => batch.read_exact_bounded(path, max_bytes).await,
        None => batch.read_observed(path).await,
    };
    let content = match read {
        Ok(content) => content,
        Err(error) if matches!(batch, storage::ObservedBatch::Local(_)) => {
            skip_changed_search_candidate(path, error)?;
            return Ok(Snippets::default());
        }
        Err(error) if error.is_not_found() => return Ok(Snippets::default()),
        Err(error) => return Err(error),
    };
    source_work(move || {
        let _reservation = reservation;
        snippets.find_matches(&content, &regex)
    })
    .await
}

fn listing_bound_exceeded<T>(read: &VaultResult<T>) -> bool {
    matches!(
        read,
        Err(error @ VaultError::SemanticResourceLimit { limit, .. })
            if *limit < storage::sftp::MAX_READ_BYTES && !error.is_search_result_limit()
    )
}

fn invalid_catalog_document(error: &VaultError) -> bool {
    match error {
        VaultError::Storage {
            kind: crate::error::StorageErrorKind::InvalidSource,
            ..
        }
        | VaultError::SemanticResourceLimit { .. } => true,
        VaultError::Storage {
            kind: crate::error::StorageErrorKind::PermissionDenied,
            operation,
            ..
        } => matches!(
            operation.as_str(),
            "open" | "read" | "stat" | "lstat" | "fstat"
        ),
        _ => false,
    }
}

fn terminal_source_error(error: &VaultError, attached: bool) -> bool {
    use crate::error::StorageErrorKind;
    if matches!(
        error,
        VaultError::Storage {
            kind: StorageErrorKind::IdentityChanged,
            ..
        }
    ) {
        return true;
    }
    !attached
        && !matches!(
            error,
            VaultError::Storage {
                kind: StorageErrorKind::Unavailable
                    | StorageErrorKind::RemoteFailure
                    | StorageErrorKind::ResourceLimit,
                ..
            }
        )
}

async fn validate_source(content: String) -> VaultResult<String> {
    source_work(move || {
        frontmatter::parse_frontmatter(&content)?;
        Ok(content)
    })
    .await
}

/// Internal shared state wrapped in `Arc` for cheap cloning.
struct VaultInner {
    filesystem: Option<fs::VaultRoot>,
    source: OnceLock<Storage>,
    remote: Option<crate::config::source::SftpLocation>,
    reported_root: PathBuf,
    remote_status: RwLock<Option<SourceStatus>>,
    source_ready: tokio::sync::Notify,
    source_terminal: AtomicBool,
    reconcile_needed: Arc<AtomicBool>,
    reconcile_wakeup: Arc<tokio::sync::Notify>,
    catalog_ready: AtomicBool,
    generation: AtomicU64,
    scan_active: AtomicBool,
    changed: Mutex<HashMap<OsString, u64>>,
    source_buffers: Arc<tokio::sync::Semaphore>,
    invalid_sources: Mutex<HashMap<OsString, String>>,
    watch_enabled: bool,
    mcp_home: PathBuf,
    mcp_data: OnceLock<PathBuf>,
    exclude: OnceLock<Arc<ExcludeSet>>,
    initial_exclude: Arc<ExcludeSet>,
    index: Arc<RwLock<VaultIndex>>,
    mutations: tokio::sync::Mutex<()>,
    tantivy: Option<Arc<TantivyIndex>>,
    #[cfg(has_embeddings)]
    embeddings_requested: bool,
    #[cfg(has_embeddings)]
    embedding_runtime: OnceLock<embedding_runtime::EmbeddingRuntime>,
    /// Kept alive to sustain filesystem watching; never accessed after construction.
    /// Wrapped in `Mutex` to guarantee `Sync` (`Debouncer` contains a `mpsc::Sender`
    /// which is `Send` but not `Sync`).
    _watcher: Mutex<Option<Debouncer<ChangeWatcher>>>,
    authenticated_config: Option<Config>,
    authorized_indices: authorized_index::AuthorizedProjectionRegistry,
    #[cfg(has_embeddings)]
    authenticated_semantics: OnceLock<Arc<authenticated_semantic::AuthenticatedSemanticRegistry>>,
}

/// High-level facade over the vault filesystem, index, and watcher.
///
/// `Vault` is `Clone + Send + Sync` — cloning increments an internal `Arc`.
/// Mutations through shared handles are serialized from reading through indexing.
/// Metadata queries acquire a shared index lock. External editors are independent.
#[derive(Clone)]
pub struct Vault {
    inner: Arc<VaultInner>,
    background: Arc<Background>,
    read_scope: Option<Arc<ReadScope>>,
    access: Option<AuthorizedClient>,
    projection: Option<Arc<authorized_index::AuthorizedProjection>>,
}

enum IndexRead<'a> {
    Shared(std::sync::RwLockReadGuard<'a, VaultIndex>),
    Scoped(Box<VaultIndex>),
}

impl std::ops::Deref for IndexRead<'_> {
    type Target = VaultIndex;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Shared(index) => index,
            Self::Scoped(index) => index,
        }
    }
}

struct Background {
    worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
    mutations: Mutex<Vec<tokio::task::AbortHandle>>,
    admission: Arc<tokio::sync::Semaphore>,
    owner: Mutex<std::sync::Weak<VaultInner>>,
}

enum CatalogOutcome {
    Retry(PathBuf),
    Observed {
        path: PathBuf,
        stat: Option<FileStat>,
        missing: bool,
        changed: bool,
    },
}

struct CatalogTurn {
    previous: Option<tokio::sync::oneshot::Receiver<()>>,
    release: Option<tokio::sync::oneshot::Sender<()>>,
}

impl CatalogTurn {
    fn next(previous: &mut Option<tokio::sync::oneshot::Receiver<()>>) -> Self {
        let (release, next) = tokio::sync::oneshot::channel();
        Self {
            previous: previous.replace(next),
            release: Some(release),
        }
    }

    async fn wait(&mut self) {
        if let Some(previous) = self.previous.take() {
            let _ = previous.await;
        }
    }

    fn release(&mut self) {
        self.release.take();
    }
}

impl CatalogOutcome {
    fn record(
        self,
        present: &mut HashSet<OsString>,
        next: &mut HashMap<OsString, FileStat>,
    ) -> (bool, Option<PathBuf>) {
        match self {
            Self::Retry(path) => (false, Some(path)),
            Self::Observed {
                path,
                stat,
                missing,
                changed,
            } => {
                if missing {
                    present.remove(path.as_os_str());
                    next.remove(path.as_os_str());
                } else if let Some(stat) = stat {
                    next.insert(path.into_os_string(), stat);
                }
                (changed, None)
            }
        }
    }
}

struct SourceScan {
    inner: Arc<VaultInner>,
    start: u64,
}

impl Drop for SourceScan {
    fn drop(&mut self) {
        let mut changed = self.inner.changed.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.scan_active.store(false, Ordering::Release);
        changed.clear();
    }
}
impl Default for Background {
    fn default() -> Self {
        Self {
            worker: Mutex::new(None),
            mutations: Mutex::new(Vec::new()),
            admission: Arc::new(tokio::sync::Semaphore::new(16)),
            owner: Mutex::new(std::sync::Weak::new()),
        }
    }
}
impl Drop for Background {
    fn drop(&mut self) {
        #[cfg(has_embeddings)]
        if let Some(owner) = self
            .owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
            && let Some(runtime) = owner.embedding_runtime.get()
        {
            runtime.retire();
        }
        if let Some(worker) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            worker.abort();
        }
        for mutation in self
            .mutations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            mutation.abort();
        }
    }
}
fn cell<T>(value: T) -> OnceLock<T> {
    OnceLock::from(value)
}
#[cfg(has_embeddings)]
fn optional_cell<T>(value: Option<T>) -> OnceLock<T> {
    match value {
        Some(value) => cell(value),
        None => OnceLock::new(),
    }
}

impl Vault {
    /// Check the source settings needed at startup without creating state,
    /// connecting to SFTP, starting inference or building an index.
    /// Call after selecting the source and access profile. Set `authenticated`
    /// when opening with [`Self::open_authenticated`].
    pub fn validate_startup(config: &Config, authenticated: bool) -> VaultResult<()> {
        if config.sftp_location()?.is_some() {
            ExcludeSet::build(config.exclude_patterns.clone())?;
            crate::config::source::SftpSettings::from_env()?;
        } else {
            let root = Self::local_root(config, authenticated)?;
            // Startup creates .obsidian-mcp before resolving machine data. Even a
            // missing alias can become valid then, so check only existing roots.
            let machine = match config.mcp_data_dir.as_deref() {
                Some(path) if path.try_exists()? => Some(path),
                _ => None,
            };
            data::effective_policy(&root, machine, &config.exclude_patterns)?;
        }
        // Authenticated owners prepare embeddings later for each read policy.
        #[cfg(has_embeddings)]
        if config.embeddings && !authenticated {
            crate::config::embedding_batch_size_from_env().map_err(VaultError::Embedding)?;
        }
        Ok(())
    }

    fn local_root(config: &Config, authenticated: bool) -> VaultResult<fs::VaultRoot> {
        let root = fs::VaultRoot::open(&config.vault_path)?;
        Ok(if authenticated {
            root.restricted_content()
        } else {
            root
        })
    }

    /// Open a vault: validate the path, build the index, and optionally start the watcher.
    pub async fn open(config: &Config) -> VaultResult<Self> {
        Self::open_inner(config, None, true, None).await
    }

    /// Open a vault with a dormant local embedding coordinator.
    /// Mutations remain queued until `activate_embeddings` selects local ownership.
    pub async fn open_deferred_embeddings(config: &Config) -> VaultResult<Self> {
        Self::open_inner(config, None, false, None).await
    }

    #[cfg(all(test, has_embeddings))]
    async fn open_with_embedding_loader(
        config: &Config,
        embedding_loader: Option<EmbeddingLoaderFuture>,
    ) -> VaultResult<Self> {
        Self::open_inner(config, embedding_loader, true, None).await
    }

    async fn open_inner(
        config: &Config,
        _embedding_loader: Option<EmbeddingLoaderFuture>,
        _embeddings_active: bool,
        authenticated_config: Option<Config>,
    ) -> VaultResult<Self> {
        if let Some(location) = config.sftp_location()? {
            return Self::open_remote(config, location).await;
        }
        let filesystem = Self::local_root(config, authenticated_config.is_some())?;
        let root = filesystem.path().to_path_buf();
        let (data, exclude) = data::initialize(
            &filesystem,
            config.mcp_data_dir.as_deref(),
            &config.exclude_patterns,
        )?;
        // Apply delegated-file admission to indexing, the watcher and inference
        // as well as direct audience reads.
        let filesystem = if exclude.private_memory() {
            filesystem.restricted_content()
        } else {
            filesystem
        };
        let mcp_home = root.join(".obsidian-mcp");
        let mcp_data = data.path();
        let exclude = Arc::new(exclude);
        if !exclude.is_empty() {
            tracing::info!(rules = exclude.patterns().len(), "path exclusion active");
        }

        let pending_watcher = config
            .watch
            .then(|| watcher::PendingWatcher::register(&root))
            .transpose()?;
        let (vi, tantivy) = if config.tantivy {
            let (vi, tv) =
                VaultIndex::build_ranked(filesystem.clone(), Arc::clone(&exclude)).await?;
            tracing::info!(notes = vi.notes().len(), "tantivy BM25 index built");
            (vi, Some(Arc::new(tv)))
        } else {
            (
                VaultIndex::build_rooted(filesystem.clone(), Arc::clone(&exclude)).await?,
                None,
            )
        };

        let index = Arc::new(RwLock::new(vi));

        #[cfg(has_embeddings)]
        let embedding_runtime = if config.embeddings {
            let batch_size =
                crate::config::embedding_batch_size_from_env().map_err(VaultError::Embedding)?;
            let model_name = config.embeddings_model.clone();
            let provider = config.embedding_provider;
            let relative = data
                .directory
                .join("embeddings/scopes")
                .join(exclude.scope_id(&root))
                .join("embeddings.bin");
            let cache = embeddings::CacheFile::new(data.root, relative);
            let loader = _embedding_loader.unwrap_or_else(|| {
                Box::pin(async move {
                    let model = embeddings::EmbeddingModel::load(&model_name, provider).await?;
                    Ok(Arc::new(model) as Arc<dyn embeddings::Embedder>)
                })
            });
            Some(
                embedding_runtime::EmbeddingRuntime::spawn_with_scoped_cache(
                    filesystem.clone(),
                    Arc::clone(&index),
                    cache,
                    batch_size,
                    _embeddings_active,
                    loader,
                ),
            )
        } else {
            None
        };

        let watcher_handle = pending_watcher.map(|watcher| {
            watcher.start(
                Arc::clone(&index),
                tantivy.clone(),
                #[cfg(has_embeddings)]
                embedding_runtime.clone(),
                Arc::clone(&exclude),
            )
        });

        let vault = Self {
            inner: Arc::new(VaultInner {
                source: cell(Storage::Local(filesystem.clone())),
                reported_root: root.clone(),
                filesystem: Some(filesystem),
                remote: None,
                remote_status: RwLock::new(None),
                source_ready: tokio::sync::Notify::new(),
                source_terminal: AtomicBool::new(false),
                reconcile_needed: Arc::new(AtomicBool::new(false)),
                reconcile_wakeup: Arc::new(tokio::sync::Notify::new()),
                catalog_ready: AtomicBool::new(true),
                generation: AtomicU64::new(0),
                scan_active: AtomicBool::new(false),
                changed: Mutex::new(HashMap::new()),
                source_buffers: Arc::new(tokio::sync::Semaphore::new(64 * 1024)),
                invalid_sources: Mutex::new(HashMap::new()),
                watch_enabled: config.watch,
                mcp_home,
                mcp_data: cell(mcp_data),
                exclude: cell(Arc::clone(&exclude)),
                initial_exclude: exclude,
                index,
                mutations: tokio::sync::Mutex::new(()),
                tantivy,
                #[cfg(has_embeddings)]
                embedding_runtime: optional_cell(embedding_runtime),
                #[cfg(has_embeddings)]
                embeddings_requested: config.embeddings,
                _watcher: Mutex::new(watcher_handle),
                authenticated_config,
                authorized_indices: Default::default(),
                #[cfg(has_embeddings)]
                authenticated_semantics: OnceLock::new(),
            }),
            background: Arc::new(Background::default()),
            read_scope: None,
            access: None,
            projection: None,
        };
        *vault
            .background
            .owner
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&vault.inner);
        Ok(vault)
    }

    async fn run_mutation<T, F, Fut>(&self, operation: F) -> VaultResult<T>
    where
        T: Send + 'static,
        F: FnOnce(Self) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = VaultResult<T>> + Send + 'static,
    {
        let deadline = self
            .is_remote()
            .then(|| {
                crate::config::source::SftpSettings::from_env()
                    .map(|settings| tokio::time::Instant::now() + settings.timeout)
            })
            .transpose()?;
        self.run_mutation_before(deadline, operation).await
    }

    async fn run_mutation_before<T, F, Fut>(
        &self,
        deadline: Option<tokio::time::Instant>,
        operation: F,
    ) -> VaultResult<T>
    where
        T: Send + 'static,
        F: FnOnce(Self) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = VaultResult<T>> + Send + 'static,
    {
        self.check_mutation_scope().await?;
        let admission = Arc::clone(&self.background.admission).acquire_owned();
        let permit = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, admission)
                .await
                .map_err(|_| {
                    self.source_error(
                        crate::error::StorageErrorKind::Unavailable,
                        "mutation deadline expired before admission",
                    )
                })?,
            None => admission.await,
        }
        .map_err(|_| VaultError::Other("mutation service closed".into()))?;
        let vault = self.clone();
        let task = tokio::spawn(async move {
            let _permit = permit;
            let lock = vault.lock_mutations();
            let _mutation = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, lock).await.map_err(|_| {
                    vault.source_error(
                        crate::error::StorageErrorKind::Unavailable,
                        "mutation deadline expired before dispatch",
                    )
                })?,
                None => lock.await,
            }?;
            let mut result =
                storage::with_source_deadline(deadline, operation(vault.clone())).await;
            if let Err(error) = &mut result {
                vault.reconcile_after_mutation_error(error).await;
            }
            result
        });
        {
            let mut retained = self
                .background
                .mutations
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            retained.retain(|task| !task.is_finished());
            retained.push(task.abort_handle());
        }
        task.await
            .map_err(|error| VaultError::Other(format!("mutation task failed: {error}")))?
    }
    fn committed_error(&self, path: &Path, error: VaultError) -> VaultError {
        if self.is_authenticated() {
            return VaultError::storage(
                "index",
                path.to_string_lossy(),
                crate::error::StorageErrorKind::ProjectionFailure,
                format!("source write committed but authorized index publication failed: {error}"),
            )
            .with_mutation_outcome(crate::error::MutationOutcome::Committed);
        }
        let kind = match &error {
            VaultError::Storage { kind, .. } => *kind,
            VaultError::FrontmatterParse { .. }
            | VaultError::InvalidFrontmatter { .. }
            | VaultError::SemanticResourceLimit { .. } => {
                crate::error::StorageErrorKind::InvalidSource
            }
            VaultError::Io(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                crate::error::StorageErrorKind::InvalidSource
            }
            _ => crate::error::StorageErrorKind::ProjectionFailure,
        };
        VaultError::Storage {
            operation: "index publication".into(),
            path: path.display().to_string(),
            kind,
            message: error.to_string(),
            outcome: crate::error::MutationOutcome::Committed,
        }
    }

    async fn reconcile_after_mutation_error(&self, error: &mut VaultError) {
        use crate::error::{MutationOutcome, StorageErrorKind};

        let VaultError::Storage {
            kind,
            outcome,
            path,
            message,
            ..
        } = error
        else {
            return;
        };
        if !self.is_remote() {
            // A native write carries the exact physical key opened for mutation.
            // Refresh it under the same mutex, even when watching is disabled.
            if *outcome == MutationOutcome::Unknown
                && let Err(repair) = self.reindex(Path::new(path)).await
            {
                message.push_str(&format!(" Index refresh failed: {repair}"));
            }
            return;
        }
        if *kind == StorageErrorKind::IdentityChanged
            || !matches!(
                outcome,
                MutationOutcome::Unknown | MutationOutcome::Committed
            )
        {
            return;
        }
        self.inner.reconcile_needed.store(true, Ordering::Release);
        self.update_source_status(|status| {
            self.inner.catalog_ready.store(false, Ordering::Release);
            status.availability = "unavailable".into();
            status.catalog_phase = "degraded".into();
            status.error = Some(error.to_string());
        });
        self.inner.reconcile_wakeup.notify_one();
    }
    fn source_error(
        &self,
        kind: crate::error::StorageErrorKind,
        message: impl Into<String>,
    ) -> VaultError {
        VaultError::Storage {
            operation: "source".into(),
            path: self.source_location(),
            kind,
            message: message.into(),
            outcome: crate::error::MutationOutcome::NotDispatched,
        }
    }

    pub fn is_remote(&self) -> bool {
        self.inner.remote.is_some()
    }
    pub fn source_location(&self) -> String {
        self.inner
            .remote
            .as_ref()
            .map(|v| v.display_uri())
            .unwrap_or_else(|| self.root().display().to_string())
    }
    pub fn source_status(&self) -> Option<SourceStatus> {
        let mut status = self
            .inner
            .remote_status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        if self.inner.reconcile_needed.load(Ordering::Acquire) {
            status.availability = "unavailable".into();
            status.catalog_phase = "degraded".into();
            status
                .error
                .get_or_insert_with(|| "source catalog requires reconciliation".into());
        }
        if let Some(Storage::Sftp(source)) = self.inner.source.get()
            && let Some((_, message)) = source.last_failure()
        {
            status.availability = "unavailable".into();
            status.catalog_phase = "degraded".into();
            status.error = Some(message);
        }
        Some(status)
    }
    pub fn catalog_ready(&self) -> bool {
        self.inner.catalog_ready.load(Ordering::Acquire)
    }
    pub fn resolved_mcp_data(&self) -> Option<&Path> {
        self.inner.mcp_data.get().map(PathBuf::as_path)
    }
    pub async fn storage(&self) -> VaultResult<Storage> {
        if let Some(source) = self.inner.source.get() {
            if self.is_authenticated() {
                self.check_access_current_async().await?;
                return Ok(Storage::Local(self.authenticated_root()?));
            }
            return Ok(source.clone());
        }
        let deadline =
            storage::source_deadline(crate::config::source::SftpSettings::from_env()?.timeout);
        let mut wake_requested = false;
        loop {
            let notified = self.inner.source_ready.notified();
            if let Some(source) = self.inner.source.get() {
                return Ok(source.clone());
            }
            if let Some(status) = self.source_status()
                && status.availability == "unavailable"
            {
                if self.inner.source_terminal.load(Ordering::Acquire) {
                    return Err(self.source_error(
                        crate::error::StorageErrorKind::Unavailable,
                        status
                            .error
                            .unwrap_or_else(|| "remote source unavailable".into()),
                    ));
                }
                if !wake_requested {
                    self.inner.reconcile_wakeup.notify_one();
                    wake_requested = true;
                }
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .map_err(|_| {
                    self.source_error(
                        crate::error::StorageErrorKind::Unavailable,
                        self.source_status()
                            .and_then(|status| status.error)
                            .unwrap_or_else(|| "remote source initialization timed out".into()),
                    )
                })?;
        }
    }
    pub async fn is_file(&self, path: &Path) -> VaultResult<bool> {
        if self.is_authenticated() {
            return self.access_is_file(path).await;
        }
        if self.read_scope.is_some() {
            return match self.read_private(path).await {
                Ok(_) => Ok(true),
                Err(error) if error.is_not_found() => Ok(false),
                Err(error) => Err(error),
            };
        }
        self.storage().await?.is_file(path).await
    }
    fn require_catalog(&self) -> VaultResult<()> {
        self.refresh_authorized_projection()?;
        if let Some(status) = self.source_status()
            && status.availability == "unavailable"
        {
            return Err(self.source_error(
                crate::error::StorageErrorKind::Unavailable,
                status
                    .error
                    .unwrap_or_else(|| "remote source unavailable".into()),
            ));
        }
        if !self.catalog_ready() {
            return Err(self.source_error(
                crate::error::StorageErrorKind::Warming,
                self.source_status()
                    .and_then(|s| s.error)
                    .unwrap_or_else(|| "remote catalog is warming".into()),
            ));
        }
        Ok(())
    }

    /// Run a complete synchronous catalog operation away from async workers
    /// when refreshing the selected authorized corpus can block on source I/O.
    pub(crate) async fn catalog_work<T, F>(&self, work: F) -> VaultResult<T>
    where
        T: Send + 'static,
        F: FnOnce(Vault) -> VaultResult<T> + Send + 'static,
    {
        let vault = self.clone();
        if self.is_scoped() {
            source_work(move || work(vault)).await
        } else {
            work(vault)
        }
    }

    /// Compute one result from a single authorized catalog observation.
    pub(crate) async fn with_catalog_index<T, F>(&self, work: F) -> VaultResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&VaultIndex) -> VaultResult<T> + Send + 'static,
    {
        let vault = self.clone();
        source_work(move || {
            vault.require_catalog()?;
            work(&vault.read_index())
        })
        .await
    }

    async fn require_catalog_async(&self) -> VaultResult<()> {
        self.catalog_work(|vault| vault.require_catalog()).await
    }

    #[cfg(has_embeddings)]
    pub(crate) async fn require_semantic_catalog_async(&self) -> VaultResult<()> {
        self.catalog_work(|vault| vault.require_semantic_catalog())
            .await
    }

    #[cfg(has_embeddings)]
    pub(crate) fn require_semantic_catalog(&self) -> VaultResult<()> {
        self.refresh_authorized_projection()?;
        // A completed catalog can rank retained evidence during a connection
        // outage; context reads still report their own source errors. An uncertain
        // mutation withdraws catalog readiness until a complete repair scan.
        if self.inner.reconcile_needed.load(Ordering::Acquire) {
            return Err(self.source_error(
                crate::error::StorageErrorKind::Unavailable,
                "source catalog requires reconciliation after an uncertain mutation",
            ));
        }
        if !self.catalog_ready() {
            return self.require_catalog();
        }
        if let Some(Storage::Sftp(source)) = self.inner.source.get()
            && let Some((kind, message)) = source.last_failure()
            && matches!(
                kind,
                crate::error::StorageErrorKind::IdentityChanged
                    | crate::error::StorageErrorKind::Protocol
                    | crate::error::StorageErrorKind::Unsupported
            )
        {
            return Err(self.source_error(kind, message));
        }
        Ok(())
    }
    fn update_source_status(&self, update: impl FnOnce(&mut SourceStatus)) {
        if let Some(status) = self
            .inner
            .remote_status
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            update(status)
        }
        self.inner.source_ready.notify_waiters();
    }

    fn begin_reconciliation(&self, notified: bool) -> bool {
        let mut uncertain = false;
        self.update_source_status(|status| {
            uncertain = self.inner.reconcile_needed.swap(false, Ordering::AcqRel);
            if uncertain {
                self.inner.catalog_ready.store(false, Ordering::Release);
                status.availability = "unavailable".into();
                status.catalog_phase = "degraded".into();
                status
                    .error
                    .get_or_insert_with(|| "source catalog requires reconciliation".into());
            } else if notified && self.catalog_ready() {
                status.availability = "available".into();
                status.catalog_phase = "reconciling".into();
                status.error = None;
            }
        });
        uncertain
    }
    async fn open_remote(
        config: &Config,
        location: crate::config::source::SftpLocation,
    ) -> VaultResult<Self> {
        let initial = Arc::new(ExcludeSet::build(config.exclude_patterns.clone())?);
        let source = Self {
            inner: Arc::new(VaultInner {
                filesystem: None,
                source: OnceLock::new(),
                reported_root: PathBuf::from(&location.root),
                remote_status: RwLock::new(Some(SourceStatus {
                    kind: "sftp".into(),
                    location: location.display_uri(),
                    availability: "initializing".into(),
                    catalog_phase: "warming".into(),
                    last_scan: None,
                    last_verification: None,
                    error: None,
                })),
                remote: Some(location),
                source_ready: tokio::sync::Notify::new(),
                source_terminal: AtomicBool::new(false),
                reconcile_needed: Arc::new(AtomicBool::new(false)),
                reconcile_wakeup: Arc::new(tokio::sync::Notify::new()),
                catalog_ready: AtomicBool::new(false),
                generation: AtomicU64::new(0),
                scan_active: AtomicBool::new(false),
                changed: Mutex::new(HashMap::new()),
                source_buffers: Arc::new(tokio::sync::Semaphore::new(64 * 1024)),
                invalid_sources: Mutex::new(HashMap::new()),
                watch_enabled: config.watch,
                mcp_home: PathBuf::new(),
                mcp_data: OnceLock::new(),
                exclude: OnceLock::new(),
                initial_exclude: Arc::clone(&initial),
                index: Arc::new(RwLock::new(VaultIndex::for_source(initial))),
                mutations: tokio::sync::Mutex::new(()),
                tantivy: if config.tantivy {
                    Some(Arc::new(TantivyIndex::empty()?))
                } else {
                    None
                },
                #[cfg(has_embeddings)]
                embedding_runtime: OnceLock::new(),
                #[cfg(has_embeddings)]
                embeddings_requested: config.embeddings,
                _watcher: Mutex::new(None),
                authenticated_config: None,
                authorized_indices: Default::default(),
                #[cfg(has_embeddings)]
                authenticated_semantics: OnceLock::new(),
            }),
            background: Arc::new(Background::default()),
            read_scope: None,
            access: None,
            projection: None,
        };
        *source
            .background
            .owner
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&source.inner);
        let weak = Arc::downgrade(&source.inner);
        let config = config.clone();
        let settings = crate::config::source::SftpSettings::from_env()?;
        let wakeup = Arc::clone(&source.inner.reconcile_wakeup);
        let worker = tokio::spawn(async move {
            let mut initialized = false;
            let mut recovering = false;
            let mut notified = false;
            let mut verified = std::time::Instant::now();
            let mut observations = HashMap::new();
            loop {
                let Some(inner) = weak.upgrade() else { break };
                let service = Self {
                    inner,
                    background: Arc::new(Background::default()),
                    read_scope: None,
                    access: None,
                    projection: None,
                };
                if notified || service.inner.reconcile_needed.load(Ordering::Acquire) {
                    recovering |= service.begin_reconciliation(notified);
                }
                recovering |= notified;
                let full =
                    !initialized || recovering || verified.elapsed() >= settings.verify_interval;
                let result = if !initialized {
                    service.initialize_remote(&config).await
                } else {
                    Ok(())
                };
                let result = match result {
                    Ok(()) => service.reconcile_remote(full, &mut observations).await,
                    Err(e) => Err(e),
                };
                let mut failed_cycle = false;
                match result {
                    Ok(()) => {
                        initialized = true;
                        let invalid = service
                            .inner
                            .invalid_sources
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let catalog_error = invalid.values().next().cloned();
                        let mut complete = false;
                        service.update_source_status(|s| {
                            if service.inner.reconcile_needed.load(Ordering::Acquire) {
                                return;
                            }
                            complete = true;
                            service.inner.catalog_ready.store(true, Ordering::Release);
                            s.availability = "available".into();
                            s.catalog_phase = if catalog_error.is_some() {
                                "degraded"
                            } else {
                                "ready"
                            }
                            .into();
                            s.error = catalog_error;
                            s.last_scan = Some(jiff::Timestamp::now());
                            if full {
                                s.last_verification = s.last_scan
                            }
                        });
                        if complete {
                            recovering = false;
                            if full {
                                verified = std::time::Instant::now()
                            }
                            #[cfg(has_embeddings)]
                            if let Some(runtime) = service.inner.embedding_runtime.get() {
                                runtime.activate();
                            }
                        }
                    }
                    Err(error) => {
                        failed_cycle = true;
                        let message = error.to_string();
                        if service.source_status().and_then(|s| s.error).as_deref()
                            != Some(message.as_str())
                        {
                            tracing::warn!(error=%message,"remote source reconciliation failed");
                        }
                        let terminal =
                            terminal_source_error(&error, service.inner.source.get().is_some());
                        service
                            .inner
                            .source_terminal
                            .store(terminal, Ordering::Release);
                        service.update_source_status(|s| {
                            s.availability = "unavailable".into();
                            s.catalog_phase = "degraded".into();
                            s.error = Some(message)
                        });
                        if terminal {
                            #[cfg(has_embeddings)]
                            if let Some(runtime) = service.inner.embedding_runtime.get() {
                                runtime.retire();
                            }
                            break;
                        }
                        recovering = true;
                    }
                }
                if failed_cycle && service.inner.source.get().is_some() {
                    // This failed scan has settled its source jobs. Its own
                    // reconnect notice must not bypass the recovery cadence.
                    let _ = wakeup.notified().now_or_never();
                }
                drop(service);
                notified = if !config.watch && initialized && !recovering {
                    wakeup.notified().await;
                    true
                } else {
                    let retry_interval = if !initialized || recovering {
                        settings
                            .poll_interval
                            .min(std::time::Duration::from_secs(5))
                    } else {
                        settings.poll_interval
                    };
                    tokio::select! {
                        _ = tokio::time::sleep(retry_interval) => false,
                        _ = wakeup.notified() => true,
                    }
                };
            }
        });
        *source
            .background
            .worker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(worker);
        Ok(source)
    }

    async fn initialize_remote(&self, config: &Config) -> VaultResult<()> {
        if self.inner.source.get().is_some() {
            return Ok(());
        }
        let location = self
            .inner
            .remote
            .as_ref()
            .ok_or_else(|| VaultError::Other("missing remote source".into()))?;
        let remote = Arc::new(storage::sftp::SftpStorage::open(location).await?);
        let portable = match remote
            .read_file_bounded(Path::new(".obsidian-mcp/ignore"), 256 * 1024)
            .await
        {
            Ok(raw) => Some(raw),
            Err(e) if e.is_not_found() => None,
            Err(e) => return Err(e),
        };
        remote.pin_policy_revision(portable.as_ref().map(|raw| source::source_revision(raw)));
        remote.set_reconciliation_owner(Arc::clone(&self.inner.reconcile_wakeup))?;
        let base = config
            .mcp_data_dir
            .clone()
            .map(Ok)
            .unwrap_or_else(crate::daemon::home::resolve_semantic_home)?;
        let relative = PathBuf::from("sources-v1").join(remote.source_id());
        let base_clone = base.clone();
        let data_root = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&base_clone)?;
            fs::VaultRoot::open(&base_clone)
        })
        .await
        .map_err(|e| VaultError::Other(format!("machine data initialization failed: {e}")))??;
        data_root.create_dir_all(&relative)?;
        let mut patterns = config.exclude_patterns.clone();
        if let Some(raw) = portable {
            patterns.extend(exclude::parse_ignore_lines(&raw));
        }
        match data_root.read_file(&relative.join("ignore")) {
            Ok(raw) => patterns.extend(exclude::parse_ignore_lines(&raw)),
            Err(e) if e.is_not_found() => (),
            Err(e) => return Err(e),
        }
        let policy = Arc::new(ExcludeSet::build(patterns)?);
        let policy_key = policy.scope_id(remote.path());
        let cache_relative = relative
            .join("embeddings/scopes")
            .join(policy_key)
            .join("embeddings.bin");
        data_root.create_dir_all(
            cache_relative
                .parent()
                .ok_or_else(|| VaultError::InvalidPath("invalid checkpoint path".into()))?,
        )?;
        let storage = Storage::Sftp(remote);
        *self.write_index() = VaultIndex::for_source(Arc::clone(&policy));
        let _ = self.inner.exclude.set(policy);
        let _ = self.inner.mcp_data.set(base.join(&relative));
        #[cfg(has_embeddings)]
        if config.embeddings {
            let model_name = config.embeddings_model.clone();
            let provider = config.embedding_provider;
            let loader = Box::pin(async move {
                let model = embeddings::EmbeddingModel::load(&model_name, provider).await?;
                Ok(Arc::new(model) as Arc<dyn embeddings::Embedder>)
            });
            let runtime = embedding_runtime::EmbeddingRuntime::spawn_with_source(
                storage.clone(),
                Arc::clone(&self.inner.index),
                embeddings::CacheFile::new(data_root, cache_relative),
                crate::config::embedding_batch_size_from_env().map_err(VaultError::Embedding)?,
                false,
                loader,
            );
            let _ = self.inner.embedding_runtime.set(runtime);
        }
        let _ = self.inner.source.set(storage);
        self.update_source_status(|s| {
            s.availability = "available".into();
            s.catalog_phase = "warming".into();
            s.error = None
        });
        Ok(())
    }

    async fn begin_source_scan(&self) -> SourceScan {
        let _mutation = self.inner.mutations.lock().await;
        let mut changed = self.inner.changed.lock().unwrap_or_else(|e| e.into_inner());
        changed.clear();
        self.inner.scan_active.store(true, Ordering::Release);
        SourceScan {
            inner: Arc::clone(&self.inner),
            start: self.inner.generation.load(Ordering::Acquire),
        }
    }

    async fn reconcile_remote(
        &self,
        full: bool,
        observations: &mut HashMap<OsString, FileStat>,
    ) -> VaultResult<()> {
        let source = self.storage().await?;
        let Storage::Sftp(remote) = &source else {
            return Ok(());
        };
        let scan = self.begin_source_scan().await;
        let start = scan.start;
        let entries = remote.entries(Path::new(""), true).await?;
        let mut present = HashSet::new();
        let mut next = HashMap::new();
        let mut changed = Vec::new();
        let invalid_paths = self
            .inner
            .invalid_sources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect::<HashSet<_>>();
        for entry in entries {
            let path = entry.relative;
            let stat = entry.stat;
            present.insert(path.as_os_str().to_owned());
            next.insert(path.as_os_str().to_owned(), stat.clone());
            let unchanged = observations.get(path.as_os_str()).is_some_and(|old| {
                old.size == stat.size && old.modified.is_some() && old.modified == stat.modified
            });
            if full || !unchanged || invalid_paths.contains(path.as_os_str()) {
                changed.push((path, stat));
            }
        }
        changed.sort_by(|left, right| left.0.as_os_str().cmp(right.0.as_os_str()));
        let note_paths = changed
            .iter()
            .filter(|(path, _)| {
                path::logical_extension(path).is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                    && !self.exclude().is_excluded(path)
            })
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        let batch = source.observe_batch(&note_paths).await?;
        let mut changed_any = false;
        let read_budget = Arc::clone(&self.inner.source_buffers);
        for chunk in changed.chunks(16) {
            let failed = Arc::new(AtomicBool::new(false));
            let mut admission_order = None;
            let mut projection_order = None;
            let reads = stream::iter(chunk.iter().cloned().map(|(path, stat)| {
                let batch = &batch;
                let read_budget = Arc::clone(&read_budget);
                let failed = Arc::clone(&failed);
                let mut admission_turn = CatalogTurn::next(&mut admission_order);
                let mut projection_turn = CatalogTurn::next(&mut projection_order);
                async move {
                    let outcome = async {
                        admission_turn.wait().await;
                        if failed.load(Ordering::Acquire) {
                            return Ok(None);
                        }
                        let note = path::logical_extension(&path)
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                            && !self.exclude().is_excluded(&path);
                        let max_bytes =
                            stat.size.min(storage::sftp::MAX_READ_BYTES as u64) as usize;
                        let reservation = if note {
                            Some(
                                read_budget
                                    .acquire_many_owned(max_bytes.max(1).div_ceil(1024) as u32)
                                    .await
                                    .map_err(|_| {
                                        self.source_error(
                                            crate::error::StorageErrorKind::Unavailable,
                                            "catalog content admission closed",
                                        )
                                    })?,
                            )
                        } else {
                            None
                        };
                        admission_turn.release();
                        if failed.load(Ordering::Acquire) {
                            return Ok(None);
                        }
                        let read = if note {
                            batch
                                .read_with_stat_bounded(&path, max_bytes)
                                .await
                                .map(|(raw, stat)| Some((Some(raw), stat)))
                        } else {
                            Ok(Some((None, stat)))
                        };
                        if matches!(&read, Err(error)
                            if !error.is_not_found() && !invalid_catalog_document(error))
                        {
                            failed.store(true, Ordering::Release);
                        }
                        projection_turn.wait().await;
                        if failed.load(Ordering::Acquire) && read.is_ok() {
                            return Ok(None);
                        }
                        self.project_catalog_read(path, read, start, reservation)
                            .await
                    }
                    .await;
                    if outcome.is_err() {
                        failed.store(true, Ordering::Release);
                    }
                    outcome
                }
            }))
            .buffered(16);
            // Futures retain their content reservations through projection, then
            // yield only small outcomes. Settle all launched readers before an
            // error leaves the catalog owner; no next chunk starts after failure.
            let outcomes = reads.collect::<Vec<_>>().await;
            let mut first_error = None;
            let mut grown = Vec::new();
            for outcome in outcomes {
                match outcome {
                    Ok(Some(outcome)) => {
                        let (changed, retry) = outcome.record(&mut present, &mut next);
                        changed_any |= changed;
                        grown.extend(retry);
                    }
                    Ok(None) => (),
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }
            for path in grown {
                let reservation = Arc::clone(&self.inner.source_buffers)
                    .acquire_many_owned((storage::sftp::MAX_READ_BYTES / 1024) as u32)
                    .await
                    .map_err(|_| {
                        self.source_error(
                            crate::error::StorageErrorKind::Unavailable,
                            "source content admission closed",
                        )
                    })?;
                let read = batch
                    .read_with_stat_bounded(&path, storage::sftp::MAX_READ_BYTES)
                    .await
                    .map(|(raw, stat)| Some((Some(raw), stat)));
                if let Some(outcome) = self
                    .project_catalog_read(path, read, start, Some(reservation))
                    .await?
                {
                    let (changed, retry) = outcome.record(&mut present, &mut next);
                    changed_any |= changed;
                    if retry.is_some() {
                        return Err(self.source_error(
                            crate::error::StorageErrorKind::ResourceLimit,
                            "source content exceeded its admitted maximum",
                        ));
                    }
                }
            }
        }
        let _mutation = self.inner.mutations.lock().await;
        let old = self
            .read_index()
            .tracked_paths()
            .map(Path::to_owned)
            .collect::<Vec<_>>();
        for path in old {
            if !present.contains(path.as_os_str())
                && !self
                    .inner
                    .changed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(path.as_os_str())
                    .is_some_and(|g| *g > start)
            {
                self.apply_source_observation(path.clone(), None, false, None)
                    .await?;
                changed_any = true;
            }
        }
        self.inner
            .invalid_sources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|path, _| present.contains(path));
        if changed_any || full || !self.catalog_ready() {
            let vault = self.clone();
            tokio::task::spawn_blocking(move || vault.publish_source())
                .await
                .map_err(|e| {
                    VaultError::Other(format!("source index publication task failed: {e}"))
                })??;
        }
        *observations = next;
        Ok(())
    }

    async fn project_catalog_read(
        &self,
        path: PathBuf,
        read: VaultResult<Option<(Option<String>, FileStat)>>,
        start: u64,
        reservation: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> VaultResult<Option<CatalogOutcome>> {
        if listing_bound_exceeded(&read) {
            return Ok(Some(CatalogOutcome::Retry(path)));
        }
        let missing =
            matches!(&read, Ok(None)) || matches!(&read, Err(error) if error.is_not_found());
        let stat = read
            .as_ref()
            .ok()
            .and_then(|entry| entry.as_ref())
            .map(|(_, stat)| stat.clone());
        Ok(self
            .apply_catalog_read(path.clone(), read, start, reservation)
            .await?
            .map(|changed| CatalogOutcome::Observed {
                path,
                stat,
                missing,
                changed,
            }))
    }

    async fn apply_catalog_read(
        &self,
        path: PathBuf,
        read: VaultResult<Option<(Option<String>, FileStat)>>,
        start: u64,
        reservation: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> VaultResult<Option<bool>> {
        let _mutation = self.inner.mutations.lock().await;
        if self
            .inner
            .changed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path.as_os_str())
            .is_some_and(|g| *g > start)
        {
            return Ok(None);
        }
        let observation = match read {
            Ok(observation) => observation,
            Err(error) if error.is_not_found() => None,
            Err(error) if invalid_catalog_document(&error) => {
                self.apply_source_observation(path.clone(), None, false, None)
                    .await?;
                self.record_invalid_source(&path, &error);
                return Ok(Some(true));
            }
            Err(error) => return Err(error),
        };
        let changed = match self
            .apply_source_observation(path.clone(), observation, false, reservation)
            .await
        {
            Ok(changed) => {
                self.inner
                    .invalid_sources
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(path.as_os_str());
                changed
            }
            Err(error @ VaultError::FrontmatterParse { .. })
            | Err(
                error @ VaultError::Storage {
                    kind: crate::error::StorageErrorKind::InvalidSource,
                    ..
                },
            ) => {
                self.record_invalid_source(&path, &error);
                true
            }
            Err(error) => return Err(error),
        };
        Ok(Some(changed))
    }

    fn record_invalid_source(&self, path: &Path, error: &VaultError) {
        let message = error.to_string();
        let mut invalid = self
            .inner
            .invalid_sources
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if invalid.get(path.as_os_str()) != Some(&message) {
            tracing::warn!(path=%path.display(),error=%message,"invalid remote note removed from indexes");
        }
        invalid.insert(path.as_os_str().to_owned(), message);
    }

    async fn periodic_config(
        &self,
        period: &NotePeriod,
    ) -> VaultResult<crate::models::PeriodicNoteConfig> {
        let source = self.storage().await?;
        if let Some(root) = source.local_root() {
            let root = root.clone();
            let period = period.clone();
            return source_work(move || periodic::read_config_rooted(&root, &period)).await;
        }
        let plugin = match source
            .read_file(Path::new(".obsidian/plugins/periodic-notes/data.json"))
            .await
        {
            Ok(v) => Some(v),
            Err(e) if e.is_not_found() => None,
            Err(e) => return Err(e),
        };
        if let Some(selected) = periodic::plugin_config(plugin.as_deref(), period)? {
            return Ok(selected);
        }
        let daily = if matches!(period, NotePeriod::Daily) {
            match source
                .read_file(Path::new(".obsidian/daily-notes.json"))
                .await
            {
                Ok(v) => Some(v),
                Err(e) if e.is_not_found() => None,
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        periodic::read_config_strings(None, daily.as_deref(), period)
    }
    async fn expand_template(
        &self,
        template_path: &Path,
        date: &Date,
        title: &str,
    ) -> VaultResult<String> {
        let path = if self.is_remote() && path::logical_extension(template_path).is_none() {
            PathBuf::from(format!(
                "{}.md",
                template_path
                    .to_str()
                    .ok_or_else(|| VaultError::InvalidPath(
                        "remote template paths must be UTF-8".into()
                    ))?
            ))
        } else if !self.is_remote() && template_path.extension().is_none() {
            template_path.with_extension("md")
        } else {
            template_path.to_owned()
        };
        let content = self.read_note(&path).await?;
        let date = *date;
        let title = title.to_owned();
        source_work(move || periodic::expand_template_string(&content, &date, &title)).await
    }
    async fn list_periodic(
        &self,
        config: &crate::models::PeriodicNoteConfig,
        limit: usize,
    ) -> VaultResult<Vec<PathBuf>> {
        if self.is_authenticated() {
            let folder = Path::new(config.folder.as_deref().unwrap_or(""));
            let actual = match self.access_canonical_existing(folder).await {
                Ok(actual) => actual,
                Err(error) if error.is_not_found() => return Ok(Vec::new()),
                Err(error) => return Err(error),
            };
            let files = match self.access_list_files(folder, true, None, true).await {
                Ok(files) => files,
                Err(error) if error.is_not_found() => return Ok(Vec::new()),
                Err(error) => return Err(error),
            };
            let configured_paths = files
                .into_iter()
                .map(|file| {
                    let suffix = file
                        .strip_prefix(&actual)
                        .map_err(|_| VaultError::OutsideVault(file.clone()))?;
                    path::logical_join(folder, suffix)
                })
                .collect::<VaultResult<Vec<_>>>()?;
            return periodic::filter_recent_paths(config, configured_paths, limit);
        }
        let source = self.storage().await?;
        if let Some(root) = source.local_root() {
            let root = root.clone();
            let config = config.clone();
            return source_work(move || periodic::list_rooted(&root, &config, limit)).await;
        }
        let folder = Path::new(config.folder.as_deref().unwrap_or(""));
        let actual = match source.resolve_existing(folder).await {
            Ok(v) => v.relative,
            Err(e) if e.is_not_found() => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let paths = match source
            .list_regular_files(
                Path::new(config.folder.as_deref().unwrap_or("")),
                true,
                None,
            )
            .await
        {
            Ok(v) => v,
            Err(e) if e.is_not_found() => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut filtered = Vec::new();
        for path in paths {
            let path_text = path.to_str().ok_or_else(|| {
                VaultError::InvalidPath("remote vault paths must be UTF-8".into())
            })?;
            let actual_text = actual.to_str().ok_or_else(|| {
                VaultError::InvalidPath("remote vault paths must be UTF-8".into())
            })?;
            let suffix = if actual_text.is_empty() {
                path_text
            } else {
                path_text
                    .strip_prefix(actual_text)
                    .and_then(|suffix| suffix.strip_prefix('/'))
                    .ok_or_else(|| VaultError::OutsideVault(path.clone()))?
            };
            filtered.push(path::logical_join(folder, Path::new(suffix))?);
        }
        periodic::filter_recent_paths(config, filtered, limit)
    }

    /// Activate local embeddings once without replacing the watcher submission handle.
    pub fn activate_embeddings(&self) -> bool {
        if self.is_remote() && !self.catalog_ready() {
            return false;
        }
        #[cfg(has_embeddings)]
        {
            self.inner
                .embedding_runtime
                .get()
                .is_some_and(embedding_runtime::EmbeddingRuntime::activate)
        }
        #[cfg(not(has_embeddings))]
        {
            false
        }
    }

    /// Whether the local coordinator has been activated, independently of readiness.
    pub fn embeddings_active(&self) -> bool {
        #[cfg(has_embeddings)]
        {
            self.inner
                .embedding_runtime
                .get()
                .is_some_and(embedding_runtime::EmbeddingRuntime::is_active)
        }
        #[cfg(not(has_embeddings))]
        {
            false
        }
    }

    /// Retain the same source/index with an immutable, read-only audience policy.
    pub fn with_read_scope(&self, scope: ReadScope) -> VaultResult<Self> {
        if self.is_authenticated() {
            return Err(VaultError::Authorization(
                "authorization backends cannot be combined".into(),
            ));
        }
        scope.validate()?;
        if self.is_remote() {
            return Err(VaultError::Other(
                "private memory scopes require a local vault".into(),
            ));
        }
        Ok(Self {
            inner: Arc::clone(&self.inner),
            background: Arc::clone(&self.background),
            read_scope: Some(Arc::new(scope)),
            access: self.access.clone(),
            projection: self.projection.clone(),
        })
    }

    pub fn is_scoped(&self) -> bool {
        self.read_scope.is_some() || self.is_authenticated()
    }

    pub(crate) async fn check_result_revision(
        &self,
        path: &Path,
        revision: &str,
    ) -> VaultResult<()> {
        if self.is_authenticated() {
            return self.check_access_result(path).await;
        }
        if self.read_scope.is_some() {
            self.read_private_ranked(path, revision).await?;
        }
        Ok(())
    }

    /// A scored key is physical. Check origin and revision on the exact bytes
    /// used for the result, without disclosing a replacement's revision.
    async fn read_private_ranked(
        &self,
        path: &Path,
        revision: &str,
    ) -> VaultResult<source::SourceSnapshot> {
        let vault = self.clone();
        let path = path.to_owned();
        let revision = revision.to_owned();
        source_work(move || {
            let (raw, _) = vault.read_private_observed(&path, Some(source::MAX_SOURCE_BYTES))?;
            let snapshot = source::SourceSnapshot::new(raw);
            if snapshot.source_revision != revision {
                return Err(VaultError::NoteNotFound(path));
            }
            Ok(snapshot)
        })
        .await
    }

    fn read_scoped_native(&self, path: &Path, max_bytes: Option<usize>) -> VaultResult<String> {
        if self.is_authenticated() {
            return self.read_access_native(path, max_bytes);
        }
        self.read_private_native(path, max_bytes)
            .map(|(_, raw, _)| raw)
    }

    fn private_source(&self) -> VaultResult<(&ReadScope, fs::VaultRoot)> {
        let scope = self
            .read_scope
            .as_deref()
            .ok_or_else(|| VaultError::Authorization("private memory scope is missing".into()))?;
        let root = self.inner.filesystem.as_ref().ok_or_else(|| {
            VaultError::Other("private memory scopes require a local vault".into())
        })?;
        Ok((scope, root.restricted_content()))
    }

    /// Check the caller spelling, native entry and physical target. Until the
    /// exact origin is known, conceal alias targets and content diagnostics.
    fn read_private_native(
        &self,
        path: &Path,
        max_bytes: Option<usize>,
    ) -> VaultResult<(PathBuf, String, FileStat)> {
        let (scope, root) = self.private_source()?;
        let hidden = || VaultError::NoteNotFound(path.to_owned());
        if !scope.allows_path(path) {
            return Err(hidden());
        }
        let conceal = |error| private_read_error(path, error);
        let (requested, resolved) = root.resolve_access_existing(path).map_err(conceal)?;
        if !scope.allows_path(&requested) {
            return Err(hidden());
        }
        let actual = resolved.relative;
        let (content, stat) = self
            .read_private_observed(&actual, max_bytes)
            .map_err(conceal)?;
        Ok((actual, content, stat))
    }

    /// Index keys are already physical. Never re-resolve them after a rename
    /// or let a replacement alias borrow the former key's eligibility.
    fn read_private_observed(
        &self,
        path: &Path,
        max_bytes: Option<usize>,
    ) -> VaultResult<(String, FileStat)> {
        let (scope, root) = self.private_source()?;
        let hidden = || VaultError::NoteNotFound(path.to_owned());
        if !scope.allows_path(path) {
            return Err(hidden());
        }
        let (content, stat) = match max_bytes {
            Some(limit) => root.read_exact_bounded_with_stat(path, limit),
            None => root.read_observed_with_stat(path),
        }
        .map_err(|error| private_read_error(path, error))?;
        let metadata = frontmatter::parse_frontmatter(&content).map_err(|_| hidden())?;
        if scope.expires_at <= jiff::Timestamp::now().as_millisecond() as f64 / 1000.0
            || !scope.allows_frontmatter(metadata.as_ref())
        {
            return Err(hidden());
        }
        Ok((content, stat))
    }

    async fn read_private(&self, path: &Path) -> VaultResult<(PathBuf, String, FileStat)> {
        let vault = self.clone();
        let path = path.to_owned();
        source_work(move || vault.read_private_native(&path, None)).await
    }

    /// Vault root path (canonicalized).
    pub fn root(&self) -> &Path {
        &self.inner.reported_root
    }

    pub fn watch_enabled(&self) -> bool {
        self.inner.watch_enabled
    }

    /// Native vault-local configuration directory. Remote sources have no local vault home.
    pub fn mcp_home(&self) -> Option<&Path> {
        self.inner
            .filesystem
            .as_ref()
            .map(|_| self.inner.mcp_home.as_path())
    }

    /// Resolved local machine-data directory, absent until remote initialization completes.
    pub fn mcp_data(&self) -> Option<&Path> {
        self.resolved_mcp_data()
    }

    /// Active path exclusion set.
    pub fn exclude(&self) -> &ExcludeSet {
        self.inner
            .exclude
            .get()
            .unwrap_or(&self.inner.initial_exclude)
    }

    /// Access the Tantivy BM25 index (if enabled via `Config::tantivy`).
    fn selected_tantivy(&self) -> Option<&Arc<TantivyIndex>> {
        if let Some(projection) = &self.projection {
            projection.tantivy.as_ref()
        } else if self.is_authenticated() {
            None
        } else {
            self.inner.tantivy.as_ref()
        }
    }

    /// Private queries build their lexical index from the current audience view.
    /// Never expose the shared source index on these handles.
    pub fn tantivy(&self) -> Option<&TantivyIndex> {
        if self.read_scope.is_some() {
            return None;
        }
        self.selected_tantivy().map(Arc::as_ref)
    }

    // ── fs delegation ──────────────────────────────────────────────────

    pub async fn list_files(
        &self,
        dir: &Path,
        recursive: bool,
        glob: Option<&str>,
    ) -> VaultResult<Vec<PathBuf>> {
        self.list_entries(dir, recursive, glob, false, || Ok(()))
            .await
    }

    /// Join listed paths to their exact indexed keys. For a private audience,
    /// membership and metadata must come from the same authorized observation.
    pub(crate) async fn list_with_metadata<T: Send + 'static>(
        &self,
        dir: &Path,
        recursive: bool,
        glob: Option<&str>,
        entry: impl Fn(PathBuf, Option<&NoteMetadata>) -> Option<T> + Send + 'static,
    ) -> VaultResult<Vec<T>> {
        let collect = move |index: &VaultIndex, paths: Vec<PathBuf>| {
            paths
                .into_iter()
                .filter_map(|path| {
                    let note = index.get_note(&path);
                    entry(path, note)
                })
                .collect()
        };
        if self.read_scope.is_some() {
            let dir = path::normalize_relative(dir)?;
            let matcher = fs::listing_glob(glob)?;
            return self
                .with_catalog_index(move |index| {
                    let paths = index.visible_entries(&dir, recursive, matcher.as_ref(), false)?;
                    Ok(collect(index, paths))
                })
                .await;
        }
        let paths = self.list_files(dir, recursive, glob).await?;
        self.with_catalog_index(move |index| Ok(collect(index, paths)))
            .await
    }

    pub(crate) async fn list_regular_files(
        &self,
        dir: &Path,
        recursive: bool,
        glob: Option<&str>,
        check: impl Fn() -> VaultResult<()> + Send + 'static,
    ) -> VaultResult<Vec<PathBuf>> {
        self.list_entries(dir, recursive, glob, true, check).await
    }

    async fn list_entries(
        &self,
        dir: &Path,
        recursive: bool,
        glob: Option<&str>,
        regular_only: bool,
        check: impl Fn() -> VaultResult<()> + Send + 'static,
    ) -> VaultResult<Vec<PathBuf>> {
        if self.is_authenticated() {
            return self
                .access_list_files(dir, recursive, glob, regular_only)
                .await;
        }
        if self.read_scope.is_some() {
            let dir = path::normalize_relative(dir)?;
            let matcher = fs::listing_glob(glob)?;
            return self
                .catalog_work(move |vault| {
                    vault.require_catalog()?;
                    vault.try_read_index(check)?.visible_entries(
                        &dir,
                        recursive,
                        matcher.as_ref(),
                        regular_only,
                    )
                })
                .await;
        }
        let source = self.storage().await?;
        if regular_only {
            source.list_regular_files(dir, recursive, glob).await
        } else {
            source.list_files(dir, recursive, glob).await
        }
    }

    /// The caller has already listed this directory. Private paths are logical
    /// prefixes of visible notes, not additional files to open or authorize.
    pub(crate) async fn listing_root(&self, dir: &Path) -> VaultResult<PathBuf> {
        if self.read_scope.is_some() || dir.as_os_str().is_empty() {
            path::normalize_relative(dir)
        } else {
            self.canonical_existing_relative_path(dir).await
        }
    }

    pub async fn read_note(&self, path: &Path) -> VaultResult<String> {
        if self.is_scoped() {
            let vault = self.clone();
            let path = path.to_owned();
            return source_work(move || vault.read_scoped_native(&path, None)).await;
        }
        self.storage().await?.read_file(path).await
    }

    pub(crate) async fn read_note_bounded(
        &self,
        path: &Path,
        max_bytes: usize,
    ) -> VaultResult<String> {
        if self.is_scoped() {
            let vault = self.clone();
            let path = path.to_owned();
            return source_work(move || vault.read_scoped_native(&path, Some(max_bytes))).await;
        }
        self.storage()
            .await?
            .read_file_bounded(path, max_bytes)
            .await
    }

    /// Authorize one batch entry and return the exact spelling and bytes
    /// together. A private origin must be proven before exposing a size result.
    pub(crate) async fn read_scoped_batch_note(
        &self,
        path: &Path,
        explicit: bool,
        limit: usize,
    ) -> VaultResult<storage::BatchNote> {
        let vault = self.clone();
        let path = path.to_owned();
        source_work(move || {
            if vault.is_authenticated() {
                return vault.read_access_entry(&path, Some(limit));
            }
            let bound = Some(source::MAX_SOURCE_BYTES);
            let (path, content) = if explicit {
                let (actual, content, _) = vault.read_private_native(&path, bound)?;
                (actual, content)
            } else {
                // Audience listings contain exact source keys, never aliases.
                let (content, _) = vault.read_private_observed(&path, bound)?;
                (path, content)
            };
            let content = fs::check_read_size(&path, content.len() as u64, limit).map(|()| content);
            Ok(storage::BatchNote { path, content })
        })
        .await
    }

    /// Observe one bounded raw note revision for source-bound context reads.
    pub async fn read_source_snapshot(&self, path: &Path) -> VaultResult<source::SourceSnapshot> {
        let raw = self
            .read_note_bounded(path, source::MAX_SOURCE_BYTES)
            .await?;
        tokio::task::spawn_blocking(move || source::SourceSnapshot::new(raw))
            .await
            .map_err(|e| VaultError::Other(format!("source snapshot task failed: {e}")))
    }

    pub async fn file_stat(&self, path: &Path) -> VaultResult<FileStat> {
        if self.is_authenticated() {
            return self.access_file_stat(path).await;
        }
        if self.read_scope.is_some() {
            return self.read_private(path).await.map(|(_, _, stat)| stat);
        }
        self.storage().await?.file_stat(path).await
    }

    pub async fn write_note(&self, path: &Path, content: &str) -> VaultResult<()> {
        let path = path.to_owned();
        let content = content.to_owned();
        self.run_mutation(move |vault| async move { vault.write_note_inner(&path, &content).await })
            .await
    }

    pub async fn write_note_if_revision(
        &self,
        path: &Path,
        content: &str,
        expected_revision: &str,
    ) -> VaultResult<()> {
        let path = path.to_owned();
        let content = content.to_owned();
        let expected = expected_revision.to_owned();
        self.run_mutation(move |vault| async move {
            let content = validate_source(content).await?;
            let actual = vault.replace_source(&path, &content, &expected).await?;
            vault
                .reindex(&actual)
                .await
                .map_err(|error| vault.committed_error(&actual, error))
        })
        .await
    }

    async fn write_note_inner(&self, path: &Path, content: &str) -> VaultResult<()> {
        let content = validate_source(content.to_owned()).await?;
        let actual_path = self.write_source(path, &content).await?;
        self.reindex(&actual_path)
            .await
            .map_err(|error| self.committed_error(&actual_path, error))?;
        Ok(())
    }

    pub async fn append_note(&self, path: &Path, content: &str) -> VaultResult<()> {
        let path = path.to_owned();
        let content = content.to_owned();
        self.run_mutation(
            move |vault| async move { vault.append_note_inner(&path, &content).await },
        )
        .await
    }

    async fn append_note_inner(&self, path: &Path, content: &str) -> VaultResult<()> {
        let actual = if self.is_remote() {
            self.append_remote(path, content).await?
        } else {
            self.append_source(path, content).await?
        };
        self.reindex(&actual)
            .await
            .map_err(|error| self.committed_error(&actual, error))
    }

    async fn append_remote(&self, path: &Path, content: &str) -> VaultResult<PathBuf> {
        let raw = match self.read_note(path).await {
            Ok(raw) => raw,
            Err(VaultError::NoteNotFound(_)) => {
                let content = validate_source(content.to_owned()).await?;
                return self.create_source(path, &content).await;
            }
            Err(error) => return Err(error),
        };
        let append = content.to_owned();
        let (combined, revision) = source_work(move || {
            let revision = source::source_revision(&raw);
            let combined = frontmatter::checked_append(raw, &append)?;
            Ok((combined, revision))
        })
        .await?;
        self.replace_source(path, &combined, &revision).await
    }

    /// Create a new note. Returns `AlreadyExists` if the path is occupied.
    /// Optionally prepends YAML frontmatter before the body content.
    pub async fn create_note(
        &self,
        path: &Path,
        content: &str,
        frontmatter: Option<&serde_json::Value>,
    ) -> VaultResult<()> {
        let path = path.to_owned();
        let content = content.to_owned();
        let frontmatter = frontmatter.cloned();
        self.run_mutation(move |vault| async move {
            vault.create_note_inner(&path, content, frontmatter).await
        })
        .await
    }

    async fn create_note_inner(
        &self,
        path: &Path,
        mut content: String,
        frontmatter: Option<serde_json::Value>,
    ) -> VaultResult<()> {
        if let Some(value) = &frontmatter
            && !value.is_object()
        {
            return Err(VaultError::InvalidFrontmatter {
                path: path.to_path_buf(),
                actual: frontmatter::json_type_name(value),
            });
        }
        let full_content = source_work(move || {
            if let Some(fields) = frontmatter {
                let header = frontmatter::rebuild_content(Some(&fields), "");
                let (bom, _) = frontmatter::split_bom(&content);
                content.insert_str(bom.len(), &header);
            }
            frontmatter::parse_frontmatter(&content)?;
            Ok(content)
        })
        .await?;
        let actual_path = self.create_source(path, &full_content).await?;
        self.reindex(&actual_path)
            .await
            .map_err(|error| self.committed_error(&actual_path, error))?;
        Ok(())
    }

    /// Prepend content after frontmatter (or at the start if none exists).
    pub async fn prepend_note(&self, path: &Path, content: &str) -> VaultResult<()> {
        let content = content.to_owned();
        self.transform_note(path, move |_, mut existing| {
            let start = frontmatter::checked_body_start(&existing, &content)?;
            existing.insert_str(start, &content);
            Ok(existing)
        })
        .await
    }

    /// Publish only if the raw note still matches the revision used to compute the edit.
    async fn transform_note(
        &self,
        path: &Path,
        transform: impl FnOnce(&Path, String) -> VaultResult<String> + Send + 'static,
    ) -> VaultResult<()> {
        let path = path.to_owned();
        self.run_mutation(move |vault| async move {
            let raw = vault.read_for_update(&path).await?;
            let (path, updated, revision) = source_work(move || {
                let snapshot = source::SourceSnapshot::new(raw);
                let updated = transform(&path, snapshot.content)?;
                frontmatter::parse_frontmatter(&updated)?;
                Ok((path, updated, snapshot.source_revision))
            })
            .await?;
            let actual = vault.replace_source(&path, &updated, &revision).await?;
            vault
                .reindex(&actual)
                .await
                .map_err(|error| vault.committed_error(&actual, error))
        })
        .await
    }

    pub async fn delete_note(&self, path: &Path) -> VaultResult<()> {
        let path = path.to_owned();
        self.run_mutation(move |vault| async move { vault.delete_note_inner(&path).await })
            .await
    }

    async fn delete_note_inner(&self, path: &Path) -> VaultResult<()> {
        let actual_path = self.delete_source(path).await?;
        self.reindex(&actual_path)
            .await
            .map_err(|error| self.committed_error(&actual_path, error))
    }

    pub async fn move_note(&self, from: &Path, to: &Path) -> VaultResult<PathBuf> {
        let from = from.to_owned();
        let to = to.to_owned();
        self.run_mutation(move |vault| async move { vault.move_note_inner(&from, &to).await })
            .await
    }

    async fn move_note_inner(&self, from: &Path, to: &Path) -> VaultResult<PathBuf> {
        let move_result = self.move_source(from, to).await?;
        let old_result = self.reindex(&move_result.from).await;
        let new_result = self.reindex(&move_result.to).await;
        old_result
            .and(new_result)
            .map_err(|error| self.committed_error(&move_result.to, error))?;
        Ok(move_result.to)
    }

    // ── patch delegation ───────────────────────────────────────────────

    pub async fn patch_note(&self, path: &Path, request: &PatchRequest) -> VaultResult<()> {
        let request = request.clone();
        self.transform_note(path, move |path, content| {
            patch::apply_patch(&content, &request, path)
        })
        .await
    }

    // ── frontmatter delegation ─────────────────────────────────────────

    pub async fn get_frontmatter(&self, path: &Path) -> VaultResult<Option<serde_json::Value>> {
        let content = self.read_note(path).await?;
        source_work(move || frontmatter::parse_frontmatter(&content)).await
    }

    pub async fn set_frontmatter_field(
        &self,
        path: &Path,
        key: &str,
        value: serde_json::Value,
    ) -> VaultResult<()> {
        let key = key.to_owned();
        self.transform_note(path, move |_, content| {
            frontmatter::set_frontmatter_field(&content, &key, value)
        })
        .await
    }

    pub async fn remove_frontmatter_field(&self, path: &Path, key: &str) -> VaultResult<()> {
        let key = key.to_owned();
        self.transform_note(path, move |_, content| {
            frontmatter::remove_frontmatter_field(&content, &key)
        })
        .await
    }

    // ── index delegation (read-lock) ───────────────────────────────────

    pub(crate) fn indexed_paths(&self) -> Vec<String> {
        self.read_index()
            .notes()
            .keys()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }

    pub async fn get_note_metadata(&self, path: &Path) -> VaultResult<NoteMetadata> {
        self.with_indexed_note(path, |_, note| note.clone()).await
    }

    /// Resolve untrusted caller input once. Use one catalog observation for the
    /// requested note and all the links or counts derived from it.
    pub(crate) async fn with_indexed_note<T, F>(&self, path: &Path, work: F) -> VaultResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&VaultIndex, &NoteMetadata) -> T + Send + 'static,
    {
        self.require_catalog_async().await?;
        let actual = self.canonical_existing_relative_path(path).await?;
        self.with_catalog_index(move |index| {
            let note = index
                .get_note(&actual)
                .ok_or(VaultError::NoteNotFound(actual))?;
            Ok(work(index, note))
        })
        .await
    }

    pub async fn get_document_map(&self, path: &Path) -> VaultResult<DocumentMap> {
        let content = self.read_note(path).await?;
        tokio::task::spawn_blocking(move || parser::build_document_map(&content))
            .await
            .map_err(|e| VaultError::Other(format!("document inspection task failed: {e}")))
    }

    pub async fn search_text(
        &self,
        query: &str,
        context_len: usize,
    ) -> VaultResult<Vec<SearchResult>> {
        let max_results = if self.selected_tantivy().is_some() {
            200
        } else {
            usize::MAX
        };
        self.search_text_with_options(query, context_len, max_results, false, None)
            .await
    }
    pub async fn search_text_with_options(
        &self,
        query: &str,
        context_len: usize,
        max_results: usize,
        fuzzy: bool,
        fields: Option<&[SearchField]>,
    ) -> VaultResult<Vec<SearchResult>> {
        self.search_text_with_limit(
            query,
            SnippetBudget::unbounded(context_len),
            max_results,
            fuzzy,
            fields,
        )
        .await
        .map(search_utils::separate_results)
    }

    pub(crate) async fn search_text_with_limit(
        &self,
        query: &str,
        snippets: SnippetBudget,
        max_results: usize,
        fuzzy: bool,
        fields: Option<&[SearchField]>,
    ) -> VaultResult<Vec<LexicalResult>> {
        self.search_with_reconciliation(|| {
            self.search_text_once(query, snippets.clone(), max_results, fuzzy, fields)
        })
        .await
    }

    async fn search_text_once(
        &self,
        query: &str,
        snippets: SnippetBudget,
        max_results: usize,
        fuzzy: bool,
        fields: Option<&[SearchField]>,
    ) -> VaultResult<Vec<LexicalResult>> {
        snippets.check_cancelled()?;
        self.require_catalog_async().await?;
        if let Some(tv) = self.selected_tantivy() {
            return self
                .tantivy_search_with_context(tv, query, snippets, max_results, fuzzy, fields)
                .await;
        }
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let regex = regex::RegexBuilder::new(&regex::escape(query))
            .case_insensitive(true)
            .size_limit(1 << 20)
            .build()
            .map_err(|source| VaultError::InvalidRegex {
                pattern: query.into(),
                source,
            })?;
        self.scan_compiled_regex(regex, snippets, Some(max_results))
            .await
    }
    pub(crate) async fn search_regex_with_limit(
        &self,
        pattern: &str,
        snippets: SnippetBudget,
        max_results: usize,
    ) -> VaultResult<Vec<LexicalResult>> {
        self.scan_regex(pattern, snippets, Some(max_results)).await
    }
    pub async fn search_regex(
        &self,
        pattern: &str,
        context_len: usize,
    ) -> VaultResult<Vec<SearchResult>> {
        self.scan_regex(pattern, SnippetBudget::unbounded(context_len), None)
            .await
            .map(search_utils::separate_results)
    }
    async fn scan_regex(
        &self,
        pattern: &str,
        snippets: SnippetBudget,
        limit: Option<usize>,
    ) -> VaultResult<Vec<LexicalResult>> {
        self.search_with_reconciliation(|| self.scan_regex_once(pattern, snippets.clone(), limit))
            .await
    }

    async fn scan_regex_once(
        &self,
        pattern: &str,
        snippets: SnippetBudget,
        limit: Option<usize>,
    ) -> VaultResult<Vec<LexicalResult>> {
        snippets.check_cancelled()?;
        self.require_catalog_async().await?;
        if pattern.len() > 1000 {
            return Err(VaultError::InvalidRegex {
                pattern: pattern.into(),
                source: regex::Error::Syntax(
                    "pattern exceeds maximum length of 1000 characters".into(),
                ),
            });
        }
        let regex = regex::RegexBuilder::new(pattern)
            .size_limit(1 << 20)
            .build()
            .map_err(|source| VaultError::InvalidRegex {
                pattern: pattern.into(),
                source,
            })?;
        self.scan_compiled_regex(regex, snippets, limit).await
    }

    async fn scan_compiled_regex(
        &self,
        regex: regex::Regex,
        snippets: SnippetBudget,
        limit: Option<usize>,
    ) -> VaultResult<Vec<LexicalResult>> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        let control = snippets.clone();
        let mut paths = self
            .catalog_work(move |vault| {
                Ok(vault
                    .try_read_index(|| control.check_cancelled())?
                    .notes()
                    .keys()
                    .map(PathBuf::from)
                    .collect::<Vec<_>>())
            })
            .await?;
        paths.sort_by(|left, right| left.as_os_str().cmp(right.as_os_str()));
        let source = self.storage().await?;
        Ok(self
            .search_source_matches(&source, paths, regex, snippets, limit)
            .await?
            .into_iter()
            .filter(|(_, matches)| !matches.windows.is_empty())
            .map(|(path, matches)| LexicalResult {
                path,
                matches,
                score: None,
            })
            .collect())
    }

    /// Semantic search via embedding cosine similarity (Layer 2).
    ///
    /// Embeds the query, then performs brute-force cosine similarity against
    /// the embedding store. Returns `(path, score)` pairs sorted by descending
    /// similarity.
    #[cfg(has_embeddings)]
    pub fn search_semantic(&self, query: &str, top_k: usize) -> VaultResult<Vec<(PathBuf, f32)>> {
        Ok(self
            .search_semantic_ranked(query, top_k)?
            .results
            .into_iter()
            .map(|hit| (hit.path, hit.score))
            .collect())
    }

    #[cfg(has_embeddings)]
    pub(crate) fn search_semantic_ranked(
        &self,
        query: &str,
        top_k: usize,
    ) -> VaultResult<SemanticPage<semantic_results::RankedNote>> {
        self.require_semantic_catalog()?;
        if query.is_empty() || top_k == 0 {
            return Ok(SemanticPage::empty());
        }
        let runtime = self.selected_embedding_runtime(true)?.ok_or_else(|| {
            VaultError::Embedding("embeddings not enabled (OBSIDIAN_EMBEDDINGS=false)".into())
        })?;
        let snapshot = runtime.query_snapshot()?;
        let snapshot = if self.is_authenticated() {
            snapshot.with_authorization(self.authenticated_query_authorization()?)
        } else {
            snapshot
        };
        let (coverage, entries, _) = self.capture_semantic_entries(&snapshot);
        if entries.is_empty() {
            snapshot.validate_query(query)?;
            return self.empty_semantic_page(&runtime, coverage);
        }
        let query_vector = snapshot.embed_query(query)?;
        let ranked = semantic_results::rank_semantic(entries, &query_vector, top_k)?;
        self.require_semantic_catalog()?;
        Ok(coverage.with_results(ranked))
    }

    #[cfg(has_embeddings)]
    fn selected_embedding_runtime(
        &self,
        activate: bool,
    ) -> VaultResult<Option<embedding_runtime::EmbeddingRuntime>> {
        if self.is_authenticated() {
            self.authenticated_semantic_runtime(activate)
        } else {
            Ok(self.inner.embedding_runtime.get().cloned())
        }
    }

    /// Returns whether the local embedding runtime is queryable.
    #[cfg(has_embeddings)]
    pub fn has_embeddings(&self) -> bool {
        self.inner
            .embedding_runtime
            .get()
            .is_some_and(|runtime| runtime.status().queryable)
    }

    #[cfg(has_embeddings)]
    pub(crate) fn embeddings_configured(&self) -> bool {
        if let Some(config) = &self.inner.authenticated_config {
            return config.embeddings;
        }
        self.inner.embedding_runtime.get().is_some()
    }

    #[cfg(has_embeddings)]
    pub(crate) fn embeddings_requested(&self) -> bool {
        if let Some(config) = &self.inner.authenticated_config {
            return config.embeddings;
        }
        self.inner.embeddings_requested
    }

    /// Returns the error message from a failed embedding model load, if any.
    pub fn embedding_load_error(&self) -> Option<&str> {
        #[cfg(has_embeddings)]
        {
            self.inner
                .embedding_runtime
                .get()
                .and_then(embedding_runtime::EmbeddingRuntime::first_load_error)
        }
        #[cfg(not(has_embeddings))]
        {
            None
        }
    }

    /// Current lifecycle status of this vault's local embedding runtime.
    #[cfg(has_embeddings)]
    pub fn embedding_status(&self) -> Option<embedding_runtime::EmbeddingRuntimeStatus> {
        self.inner
            .embedding_runtime
            .get()
            .map(embedding_runtime::EmbeddingRuntime::status)
    }

    /// Inspect the selected authenticated corpus without activating inference.
    #[cfg(has_embeddings)]
    pub(crate) fn authenticated_embedding_status(
        &self,
    ) -> VaultResult<Option<embedding_runtime::EmbeddingRuntimeStatus>> {
        let status = self.authenticated_semantic_runtime(false)?.map(|runtime| {
            let mut status = runtime.status();
            if self
                .projection
                .as_ref()
                .is_some_and(|view| !view.is_ready())
            {
                status.queryable = false;
                status.phase = embedding_runtime::EmbeddingPhase::Degraded;
                status.last_error = Some("authorized corpus is unavailable".into());
            }
            status
        });
        Ok(status)
    }

    /// Hybrid search: BM25 prefetch via Tantivy, then re-rank by combining
    /// normalized BM25 scores with semantic cosine similarity.
    ///
    /// Requires both Tantivy and embeddings to be enabled.
    ///
    /// `alpha` controls the balance: `final = alpha * norm_bm25 + (1-alpha) * cosine_sim`.
    /// Lower alpha = more weight to semantic meaning.
    #[cfg(has_embeddings)]
    pub fn search_hybrid(
        &self,
        query: &str,
        top_k: usize,
        prefetch_count: usize,
        alpha: f32,
    ) -> VaultResult<Vec<(PathBuf, f32)>> {
        Ok(self
            .search_hybrid_ranked(query, top_k, prefetch_count, alpha)?
            .results
            .into_iter()
            .map(|hit| (hit.path, hit.score))
            .collect())
    }

    #[cfg(has_embeddings)]
    pub(crate) fn search_hybrid_ranked(
        &self,
        query: &str,
        top_k: usize,
        prefetch_count: usize,
        alpha: f32,
    ) -> VaultResult<SemanticPage<semantic_results::RankedNote>> {
        self.require_semantic_catalog()?;
        if query.is_empty() || top_k == 0 {
            return Ok(SemanticPage::empty());
        }

        let tv = self.selected_tantivy().ok_or_else(|| {
            VaultError::Other("hybrid search requires Tantivy (set OBSIDIAN_TANTIVY=true)".into())
        })?;
        let runtime = self.selected_embedding_runtime(true)?.ok_or_else(|| {
            VaultError::Embedding("embeddings not enabled (OBSIDIAN_EMBEDDINGS=false)".into())
        })?;
        let snapshot = runtime.query_snapshot()?;
        let snapshot = if self.is_authenticated() {
            snapshot.with_authorization(self.authenticated_query_authorization()?)
        } else {
            snapshot
        };
        snapshot.validate_query(query)?;
        let (coverage, entries, audience) = self.capture_semantic_entries(&snapshot);
        if entries.is_empty() {
            return self.empty_semantic_page(&runtime, coverage);
        }
        let prefetch = prefetch_count.max(top_k);
        let bm25_hits = match audience {
            Some(view) => view.audience_lexical_index(|| Ok(()))?.search_for_paths(
                query,
                prefetch,
                Some(entries.keys()),
            )?,
            None => tv.search_for_paths(query, prefetch, Some(entries.keys()))?,
        };
        if bm25_hits.is_empty() {
            self.require_semantic_catalog()?;
            return Ok(coverage.with_results(Vec::new()));
        }

        let query_vec = snapshot.embed_query(query)?;
        let ranked = semantic_results::rank_hybrid(
            &entries,
            &bm25_hits,
            &query_vec,
            alpha.clamp(0.0, 1.0),
            top_k,
        )?;
        self.require_semantic_catalog()?;
        Ok(coverage.with_results(ranked))
    }

    pub fn search_by_tag(&self, tag: &str) -> VaultResult<Vec<NoteMetadata>> {
        self.require_catalog()?;
        Ok(self
            .read_index()
            .notes_with_tag(tag)
            .into_iter()
            .cloned()
            .collect())
    }

    pub fn search_by_tag_prefix(&self, tag: &str) -> VaultResult<Vec<NoteMetadata>> {
        self.require_catalog()?;
        Ok(self
            .read_index()
            .notes_with_tag_prefix(tag)
            .into_iter()
            .cloned()
            .collect())
    }

    pub fn search_frontmatter(
        &self,
        field: &str,
        value: &serde_json::Value,
    ) -> VaultResult<Vec<NoteMetadata>> {
        self.require_catalog()?;
        Ok(self
            .read_index()
            .search_frontmatter(field, value)
            .into_iter()
            .cloned()
            .collect())
    }

    pub fn search_frontmatter_exists(&self, field: &str) -> VaultResult<Vec<NoteMetadata>> {
        self.require_catalog()?;
        Ok(self
            .read_index()
            .search_frontmatter_exists(field)
            .into_iter()
            .cloned()
            .collect())
    }

    pub fn search_frontmatter_contains(
        &self,
        field: &str,
        value: &serde_json::Value,
    ) -> VaultResult<Vec<NoteMetadata>> {
        self.require_catalog()?;
        Ok(self
            .read_index()
            .search_frontmatter_contains(field, value)
            .into_iter()
            .cloned()
            .collect())
    }

    pub async fn backlinks(&self, path: &Path) -> VaultResult<Vec<NoteMetadata>> {
        self.require_catalog_async().await?;
        let actual_path = self.canonical_existing_relative_path(path).await?;
        // The first reader after a path change builds the reverse graph.
        let vault = self.clone();
        source_work(move || {
            Ok(vault
                .read_index()
                .backlinks_to(&actual_path)
                .into_iter()
                .cloned()
                .collect())
        })
        .await
    }

    pub async fn outgoing_links(&self, path: &Path) -> VaultResult<Vec<WikiLink>> {
        self.require_catalog_async().await?;
        let actual_path = self.canonical_existing_relative_path(path).await?;
        self.catalog_work(move |vault| {
            Ok(vault
                .read_index()
                .outgoing_links(&actual_path)
                .into_iter()
                .cloned()
                .collect())
        })
        .await
    }

    pub fn broken_links(&self) -> VaultResult<Vec<(PathBuf, WikiLink)>> {
        self.require_catalog()?;
        Ok(self.read_index().broken_links())
    }

    pub fn resolve_link(&self, target: &str) -> Option<PathBuf> {
        self.read_index().resolve_link(target)
    }

    pub fn orphan_notes(&self) -> VaultResult<Vec<NoteMetadata>> {
        self.require_catalog()?;
        Ok(self
            .read_index()
            .orphan_notes()
            .into_iter()
            .cloned()
            .collect())
    }

    pub fn vault_stats(&self) -> VaultResult<VaultStats> {
        self.require_catalog()?;
        Ok(self.read_index().stats().clone())
    }

    pub(crate) async fn canonical_existing_relative_path(
        &self,
        path: &Path,
    ) -> VaultResult<PathBuf> {
        if self.is_authenticated() {
            return self.access_canonical_existing(path).await;
        }
        if self.read_scope.is_some() {
            return self.read_private(path).await.map(|(actual, _, _)| actual);
        }
        Ok(self.storage().await?.resolve_existing(path).await?.relative)
    }

    /// Validate that a relative path doesn't escape the vault root.
    /// Scoped views validate caller syntax here; source operations check
    /// authority and physical containment without observing hidden paths first.
    pub async fn validate_path(&self, path: &Path) -> VaultResult<()> {
        if self.is_scoped() {
            let normalized = path::normalize_relative(path)?;
            path::VaultPath::parse(normalized.to_str().ok_or_else(|| {
                VaultError::InvalidPath("vault-relative paths must be UTF-8".into())
            })?)?;
            return Ok(());
        }
        self.storage().await?.resolve_for_write(path).await?;
        Ok(())
    }

    // ── periodic delegation ────────────────────────────────────────────

    pub async fn get_periodic_note(
        &self,
        period: &NotePeriod,
        date: Option<Date>,
    ) -> VaultResult<String> {
        let config = self.periodic_config(period).await?;
        let date = date.unwrap_or_else(|| ZonedDateTime::now().date());
        let path = periodic::periodic_note_path(&config, &date)?;
        self.read_note(&path).await
    }

    pub async fn create_periodic_note(
        &self,
        period: &NotePeriod,
        date: Option<Date>,
        content_override: Option<&str>,
    ) -> VaultResult<PathBuf> {
        let period = period.clone();
        let content = content_override.map(str::to_owned);
        self.run_mutation(move |vault| async move {
            vault
                .create_periodic_note_inner(&period, date, content.as_deref())
                .await
        })
        .await
    }

    async fn create_periodic_note_inner(
        &self,
        period: &NotePeriod,
        date: Option<Date>,
        content_override: Option<&str>,
    ) -> VaultResult<PathBuf> {
        let config = self.periodic_config(period).await?;
        let date = date.unwrap_or_else(|| ZonedDateTime::now().date());
        let path = periodic::periodic_note_path(&config, &date)?;

        let content = if let Some(custom) = content_override {
            custom.to_owned()
        } else {
            match &config.template {
                Some(tmpl) if !tmpl.is_empty() => {
                    let title = path::logical_file_stem(&path).unwrap_or_default();
                    match self.expand_template(Path::new(tmpl), &date, title).await {
                        Ok(c) => c,
                        Err(VaultError::NoteNotFound(_)) => String::new(),
                        Err(e) => return Err(e),
                    }
                }
                _ => String::new(),
            }
        };

        let content = validate_source(content).await?;
        let actual_path = self.create_source(&path, &content).await?;
        self.reindex(&actual_path)
            .await
            .map_err(|error| self.committed_error(&actual_path, error))?;
        Ok(actual_path)
    }

    pub async fn list_recent_periodic_notes(
        &self,
        period: &NotePeriod,
        limit: usize,
    ) -> VaultResult<Vec<PathBuf>> {
        if self.read_scope.is_some() {
            return Err(VaultError::Authorization(
                "private readers cannot list periodic notes".into(),
            ));
        }
        let config = self.periodic_config(period).await?;
        self.list_periodic(&config, limit).await
    }

    // ── private helpers ────────────────────────────────────────────────

    /// Two-phase Tantivy search: BM25 ranking then context extraction.
    ///
    /// 1. Rank: Tantivy returns top-K `(path, score)` via BM25.
    /// 2. Context: For each hit, read the file and locate positive literals with a
    ///    case-insensitive regex to produce `SearchMatch` snippets.
    ///
    /// If the query matched only through stemming (no literal occurrence of
    /// any query word), the `matches` vec will be empty but `score` is populated.
    async fn tantivy_search_with_context(
        &self,
        tv: &Arc<TantivyIndex>,
        query: &str,
        mut snippets: SnippetBudget,
        max_results: usize,
        fuzzy: bool,
        fields: Option<&[SearchField]>,
    ) -> VaultResult<Vec<LexicalResult>> {
        enum ScopedSource {
            Audience(Arc<str>),
            ClientRevision(String),
        }
        let tv = Arc::clone(tv);
        let search_query = query.to_owned();
        let fields = fields.map(<[SearchField]>::to_vec);
        let vault = self.clone();
        let control = snippets.clone();
        let (hits, sources, word_re) = source_work(move || {
            let check = || control.check_cancelled();
            let index = vault
                .is_scoped()
                .then(|| vault.try_read_index(check))
                .transpose()?;
            let audience = match &index {
                Some(IndexRead::Scoped(view)) => Some(view.audience_lexical_index(check)?),
                _ => None,
            };
            check()?;
            let tv = audience.as_ref().unwrap_or(&tv);
            let hits = if fuzzy || fields.is_some() {
                tv.search_with_options(&search_query, max_results, fuzzy, fields.as_deref())
            } else {
                tv.search(&search_query, max_results)
            }?;
            let sources = match index {
                Some(index) => hits
                    .iter()
                    .map(|(path, _)| {
                        let source = match &index {
                            IndexRead::Scoped(view) => {
                                view.audience_content(path).map(ScopedSource::Audience)
                            }
                            IndexRead::Shared(view) => view
                                .source_revision(path)
                                .map(|revision| ScopedSource::ClientRevision(revision.to_owned())),
                        };
                        source
                            .map(|source| (path.as_os_str().to_owned(), source))
                            .ok_or_else(|| VaultError::NoteNotFound(path.clone()))
                    })
                    .collect::<VaultResult<HashMap<_, _>>>()?,
                None => HashMap::new(),
            };
            let word_re = if snippets.context_len > 0 && !hits.is_empty() {
                search_utils::compile_ranked_query_regex(&search_query, fields.as_deref())?
            } else {
                None
            };
            Ok((hits, sources, word_re))
        })
        .await?;

        if self.is_scoped() {
            let vault = self.clone();
            return source_work(move || {
                hits.into_iter()
                    .map(|(path, score)| {
                        snippets.check_cancelled()?;
                        let source = sources
                            .get(path.as_os_str())
                            .ok_or_else(|| VaultError::NoteNotFound(path.clone()))?;
                        let content = match source {
                            ScopedSource::Audience(raw) => std::borrow::Cow::Borrowed(raw.as_ref()),
                            ScopedSource::ClientRevision(revision) => std::borrow::Cow::Owned(
                                vault.read_access_revision_native(&path, revision)?,
                            ),
                        };
                        let matches = match &word_re {
                            Some(regex) => snippets.find_matches(&content, regex)?,
                            None => Snippets::default(),
                        };
                        Ok(LexicalResult {
                            path,
                            matches,
                            score: Some(score as f64),
                        })
                    })
                    .collect()
            })
            .await;
        }
        let matches = if let Some(regex) = word_re {
            let source = self.storage().await?;
            let paths = hits.iter().map(|(path, _)| path.clone()).collect();
            self.search_source_matches(&source, paths, regex, snippets, None)
                .await?
                .into_iter()
                .map(|(_, matches)| matches)
                .collect::<Vec<_>>()
        } else {
            vec![Snippets::default(); hits.len()]
        };
        Ok(hits
            .into_iter()
            .zip(matches)
            .map(|((path, score), matches)| LexicalResult {
                path,
                matches,
                score: Some(score as f64),
            })
            .collect())
    }

    async fn search_source_matches(
        &self,
        source: &Storage,
        paths: Vec<PathBuf>,
        regex: regex::Regex,
        mut snippets: SnippetBudget,
        limit: Option<usize>,
    ) -> VaultResult<Vec<(PathBuf, Snippets)>> {
        if self.is_scoped() {
            let vault = self.clone();
            return source_work(move || {
                let mut results = Vec::new();
                let mut matched = 0usize;
                for path in paths {
                    snippets.check_cancelled()?;
                    let content = match if vault.is_authenticated() {
                        vault.read_access_indexed_native(&path)
                    } else {
                        vault
                            .read_private_observed(&path, None)
                            .map(|(content, _)| content)
                    } {
                        Ok(content) => content,
                        Err(_) if vault.read_scope.is_some() => {
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    let matches = snippets.find_matches(&content, &regex)?;
                    matched += usize::from(!matches.windows.is_empty());
                    results.push((path, matches));
                    if limit.is_some_and(|limit| matched >= limit) {
                        break;
                    }
                }
                Ok(results)
            })
            .await;
        }
        snippets.check_cancelled()?;
        let batch = source.observe_batch(&paths).await?;
        let remote = source.is_remote();
        let candidates = {
            let index = self.read_index();
            paths
                .into_iter()
                .map(|path| {
                    let bytes = index
                        .get_note(&path)
                        .map(|note| {
                            note.stat.size.min(storage::sftp::MAX_READ_BYTES as u64) as usize
                        })
                        .unwrap_or(storage::sftp::MAX_READ_BYTES);
                    (path, bytes)
                })
                .collect::<Vec<_>>()
        };
        let width = if remote { 16 } else { 1 };
        let mut results = Vec::new();
        let mut matched = 0usize;
        // Avoid another batch on a miss if the speculative bodies together
        // fit in one SFTP read chunk. Keep large files out of the first batch
        // once it could already satisfy the requested result count.
        let full = width.min(candidates.len());
        let needed = limit.unwrap_or(full).min(full);
        let extra: usize = candidates[needed..full].iter().map(|(_, size)| size).sum();
        let initial = if extra <= storage::sftp::CHUNK_BYTES as usize {
            full
        } else {
            needed
        };
        let (first, rest) = candidates.split_at(initial);
        for chunk in std::iter::once(first).chain(rest.chunks(width)) {
            snippets.check_cancelled()?;
            let reads = stream::iter(chunk.iter().cloned().map(|(path, bytes)| {
                let budget = Arc::clone(&self.inner.source_buffers);
                let regex = regex.clone();
                let snippets = snippets.clone();
                let batch = &batch;
                async move {
                    let reservation = if remote {
                        Some(
                            budget
                                .acquire_many_owned(bytes.max(1).div_ceil(1024) as u32)
                                .await
                                .map_err(|_| {
                                    self.source_error(
                                        crate::error::StorageErrorKind::Unavailable,
                                        "source content admission closed",
                                    )
                                })?,
                        )
                    } else {
                        None
                    };
                    read_search_matches(
                        batch,
                        &path,
                        remote.then_some(bytes),
                        regex,
                        snippets,
                        reservation,
                    )
                    .await
                }
            }))
            .buffered(width);
            // Drain every launched read even on cancellation or an ordinary limit.
            // Dropping dispatched protocol requests would invalidate the session.
            let reads = reads.collect::<Vec<_>>().await;
            for ((path, _), result) in chunk.iter().zip(reads) {
                snippets.check_cancelled()?;
                let matches = if listing_bound_exceeded(&result) {
                    let reservation = Arc::clone(&self.inner.source_buffers)
                        .acquire_many_owned((storage::sftp::MAX_READ_BYTES / 1024) as u32)
                        .await
                        .map_err(|_| {
                            self.source_error(
                                crate::error::StorageErrorKind::Unavailable,
                                "source content admission closed",
                            )
                        })?;
                    read_search_matches(
                        &batch,
                        path,
                        Some(storage::sftp::MAX_READ_BYTES),
                        regex.clone(),
                        snippets.clone(),
                        Some(reservation),
                    )
                    .await?
                } else {
                    result?
                };
                snippets.include(&matches)?;
                matched += usize::from(!matches.windows.is_empty());
                results.push((path.clone(), matches));
                if limit.is_some_and(|limit| matched >= limit) {
                    return Ok(results);
                }
            }
        }
        Ok(results)
    }

    async fn check_mutation_scope(&self) -> VaultResult<()> {
        self.check_access_current_async().await?;
        if self.read_scope.is_some() {
            return Err(VaultError::Other(
                "private memory scope is read-only".into(),
            ));
        }
        Ok(())
    }

    async fn lock_mutations(&self) -> VaultResult<tokio::sync::MutexGuard<'_, ()>> {
        self.check_mutation_scope().await?;
        let lock = self.inner.mutations.lock().await;
        self.check_mutation_scope().await?;
        Ok(lock)
    }

    fn read_index(&self) -> IndexRead<'_> {
        let Ok(index) = self.try_read_index(|| Ok::<_, std::convert::Infallible>(()));
        index
    }

    fn try_read_index<E>(&self, check: impl Fn() -> Result<(), E>) -> Result<IndexRead<'_>, E> {
        check()?;
        if let Some(projection) = &self.projection {
            return Ok(IndexRead::Shared(
                projection
                    .index
                    .read()
                    .unwrap_or_else(|error| error.into_inner()),
            ));
        }
        let index = self.inner.index.read().unwrap_or_else(|e| e.into_inner());
        if let Some(scope) = &self.read_scope {
            let paths = index
                .notes()
                .iter()
                .filter(|(path, metadata)| {
                    scope.allows_path(Path::new(path))
                        && scope.allows_frontmatter(metadata.frontmatter.as_ref())
                })
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>();
            drop(index);
            // Membership requires positive origin checks on current bytes.
            // Unreadable sources have no authority to enter this audience.
            let observations = paths.into_iter().filter_map(|path| {
                if let Err(error) = check() {
                    return Some(Err(error));
                }
                let observed = self.read_private_observed(Path::new(&path), None);
                let (content, stat) = observed.ok()?;
                Some(Ok((path, content, stat)))
            });
            let view = VaultIndex::read_view(
                self.inner.filesystem.clone(),
                Arc::clone(&self.inner.initial_exclude),
                observations,
            )?;
            check()?;
            Ok(IndexRead::Scoped(Box::new(view)))
        } else {
            Ok(IndexRead::Shared(index))
        }
    }

    #[cfg(has_embeddings)]
    fn empty_semantic_page(
        &self,
        runtime: &embedding_runtime::EmbeddingRuntime,
        coverage: SemanticCoverage,
    ) -> VaultResult<SemanticPage<semantic_results::RankedNote>> {
        self.require_semantic_catalog()?;
        if self.is_authenticated() && coverage.total_notes != 0 {
            let status = runtime.status();
            if status.last_error.is_some()
                || status.phase == embedding_runtime::EmbeddingPhase::Degraded
            {
                return Err(VaultError::storage(
                    "search",
                    "",
                    crate::error::StorageErrorKind::Unavailable,
                    "authorized semantic corpus is unavailable",
                ));
            }
            if status.phase == embedding_runtime::EmbeddingPhase::Warming
                && status.pending_notes > 0
            {
                return Err(VaultError::storage(
                    "search",
                    "",
                    crate::error::StorageErrorKind::Warming,
                    "authorized semantic corpus is warming",
                ));
            }
        }
        Ok(coverage.with_results(Vec::new()))
    }

    #[cfg(has_embeddings)]
    fn capture_semantic_entries(
        &self,
        snapshot: &embedding_runtime::EmbeddingQuerySnapshot,
    ) -> (
        SemanticCoverage,
        semantic_results::CapturedEntries,
        Option<Box<VaultIndex>>,
    ) {
        let index = self.read_index();
        let paths = index.notes().keys().cloned().collect::<Vec<_>>();
        // Release shared metadata before accessing the semantic store. Only a
        // private view owns freshly checked bytes for hybrid lexical ranking.
        let audience = match index {
            IndexRead::Scoped(view) => Some(view),
            IndexRead::Shared(guard) => {
                drop(guard);
                None
            }
        };
        let total_notes = paths.len();
        let mut entries = snapshot.capture_entries(paths);
        if let Some(view) = &audience {
            entries.retain(|path, entry| {
                view.source_revision(Path::new(path)) == Some(entry.source_revision.as_str())
            });
        }
        (
            SemanticCoverage {
                total_notes,
                vector_notes: entries.len(),
            },
            entries,
            audience,
        )
    }

    fn write_index(&self) -> std::sync::RwLockWriteGuard<'_, VaultIndex> {
        self.inner.index.write().unwrap_or_else(|e| e.into_inner())
    }

    async fn reindex(&self, path: &Path) -> VaultResult<()> {
        if self.inner.filesystem.is_some() {
            let vault = self.clone();
            let path = path.to_owned();
            return tokio::task::spawn_blocking(move || vault.reindex_local(&path))
                .await
                .map_err(|e| VaultError::Other(format!("index refresh task failed: {e}")))?;
        }

        let generation = self.inner.generation.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut changed = self.inner.changed.lock().unwrap_or_else(|e| e.into_inner());
            if self.inner.scan_active.load(Ordering::Acquire) {
                changed.insert(path.as_os_str().to_owned(), generation);
            }
        }
        let storage = self.storage().await?;
        let observation = if path::logical_extension(path)
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
            && !self.exclude().is_excluded(path)
        {
            storage
                .read_observed_with_stat(path)
                .await
                .map(|(content, stat)| (Some(content), stat))
        } else {
            storage.file_stat(path).await.map(|stat| (None, stat))
        };
        let observation = match observation {
            Ok(observation) => Some(observation),
            Err(e) if e.is_not_found() => None,
            Err(e) => return Err(e),
        };
        self.apply_source_observation(path.to_owned(), observation, true, None)
            .await
            .map(|_| ())
    }

    fn reindex_local(&self, path: &Path) -> VaultResult<()> {
        self.reindex_source_local(path)?;
        self.refresh_authorized_projection()?;
        #[cfg(has_embeddings)]
        self.notify_authenticated_semantics();
        Ok(())
    }

    fn reindex_source_local(&self, path: &Path) -> VaultResult<()> {
        let filesystem = self
            .inner
            .filesystem
            .as_ref()
            .ok_or_else(|| VaultError::Other("missing local source".into()))?;
        let mut index = self.write_index();
        // Refresh the edited key even if checking its siblings failed.
        let (missing, mut result) = match index.missing_file_spellings(filesystem, path) {
            Ok(keys) => (keys, Ok(())),
            Err(error) => (Vec::new(), Err(error)),
        };
        let mut dirty = false;
        for key in missing.iter().map(PathBuf::as_path).chain([path]) {
            let was_note = index.get_note(key).is_some();
            let update = if key == path {
                index.refresh_file(
                    filesystem,
                    key,
                    self.exclude(),
                    self.inner.tantivy.as_deref(),
                    #[cfg(has_embeddings)]
                    self.inner.embedding_runtime.get().is_some(),
                )
            } else {
                index.remove_projection(key, self.inner.tantivy.as_deref())
            };
            #[cfg(has_embeddings)]
            if !matches!(
                &update,
                Err(VaultError::Storage {
                    kind: crate::error::StorageErrorKind::ResourceLimit,
                    ..
                })
            ) && let Some(runtime) = self.inner.embedding_runtime.get()
                && let Some(change) = index.embedding_change(key, was_note)
            {
                runtime.submit(key, change);
            }
            dirty |= update.as_ref().copied().unwrap_or(was_note);
            result = result.and(update.map(|_| ()));
        }
        drop(index);
        let flush = self
            .inner
            .tantivy
            .as_ref()
            .filter(|_| dirty)
            .map(|tv| tv.publish())
            .transpose();
        #[cfg(has_embeddings)]
        if let Ok(Some(committed)) = &flush
            && let Some(runtime) = self.inner.embedding_runtime.get()
        {
            self.write_index()
                .publish_embedding_upserts(*committed, |path| runtime.submit_upsert(path));
        }
        match (result, flush) {
            (Err(error), Err(flush)) => Err(VaultError::Other(format!(
                "{error}; search flush failed: {flush}"
            ))),
            (Err(error), _) | (_, Err(error)) => Err(error),
            _ => Ok(()),
        }
    }

    fn publish_source(&self) -> VaultResult<()> {
        if let Some(tv) = &self.inner.tantivy {
            let _committed = tv.publish()?;
            #[cfg(has_embeddings)]
            if let Some(runtime) = self.inner.embedding_runtime.get() {
                self.write_index()
                    .publish_embedding_upserts(_committed, |path| runtime.submit_upsert(path));
            }
        }
        Ok(())
    }

    async fn apply_source_observation(
        &self,
        path: PathBuf,
        observation: Option<(Option<String>, FileStat)>,
        publish: bool,
        reservation: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> VaultResult<bool> {
        let vault = self.clone();
        tokio::task::spawn_blocking(move || {
            let _reservation = reservation;
            vault.apply_observation(&path, observation, publish)
        })
        .await
        .map_err(|e| VaultError::Other(format!("source projection task failed: {e}")))?
    }

    fn apply_observation(
        &self,
        path: &Path,
        observation: Option<(Option<String>, FileStat)>,
        publish: bool,
    ) -> VaultResult<bool> {
        let unchanged_revision = if !publish
            && !self
                .inner
                .invalid_sources
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(path.as_os_str())
        {
            observation
                .as_ref()
                .and_then(|(raw, _)| raw.as_ref())
                .map(|raw| index::IndexedRevision::new(raw))
        } else {
            None
        };
        let mut index = self.write_index();
        if let (Some(revision), Some((_, stat))) = (&unchanged_revision, &observation)
            && index.refresh_unchanged_note(path, &revision.hash, stat.clone())?
        {
            #[cfg(has_embeddings)]
            if let Some(runtime) = self.inner.embedding_runtime.get()
                && !runtime.has_current_or_pending(path, revision)
                && let Some(change) = index.embedding_change(path, true)
            {
                runtime.submit(path, change);
            }
            return Ok(false);
        }
        let was_note = index.get_note(path).is_some();
        let embeddings_enabled = {
            #[cfg(has_embeddings)]
            {
                self.inner.embedding_runtime.get().is_some()
            }
            #[cfg(not(has_embeddings))]
            {
                false
            }
        };
        let result = match observation {
            Some((content, stat)) => index.apply_observation(
                path,
                content,
                stat,
                self.inner.tantivy.as_deref(),
                embeddings_enabled,
            ),
            None => index.remove_projection(path, self.inner.tantivy.as_deref()),
        };
        #[cfg(has_embeddings)]
        if !matches!(
            &result,
            Err(VaultError::Storage {
                kind: crate::error::StorageErrorKind::ResourceLimit,
                ..
            })
        ) && let Some(runtime) = self.inner.embedding_runtime.get()
            && let Some(change) = index.embedding_change(path, was_note)
        {
            runtime.submit(path, change);
        }
        drop(index);
        if !publish {
            return result.map(|_| true);
        }
        let dirty = result.as_ref().copied().unwrap_or(was_note);
        let flush = self
            .inner
            .tantivy
            .as_ref()
            .filter(|_| dirty)
            .map(|tv| tv.publish())
            .transpose();
        #[cfg(has_embeddings)]
        if let Ok(Some(committed)) = &flush
            && let Some(runtime) = self.inner.embedding_runtime.get()
        {
            self.write_index()
                .publish_embedding_upserts(*committed, |path| runtime.submit_upsert(path));
        }
        match (result, flush) {
            (Err(error), Err(flush)) => Err(VaultError::Other(format!(
                "{error}; search flush failed: {flush}"
            ))),
            (Err(error), _) | (_, Err(error)) => Err(error),
            _ => Ok(true),
        }
    }

    // ── embedding helpers (feature-gated) ─────────────────────────────
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::models::{PatchOperation, PatchTargetType};
    use crate::test_helpers::{create_test_vault, private_scope, tantivy_config, test_config};
    use unicode_normalization::UnicodeNormalization;

    #[tokio::test]
    async fn private_batch_conceals_an_invalid_replacement_after_listing() {
        let directory = tempfile::tempdir().unwrap();
        let scope_id = "slack-t1-dm-u1";
        let granted = format!("Organize/Work/{scope_id}");
        let file = PathBuf::from(format!("{granted}/approved.md"));
        std::fs::create_dir_all(directory.path().join(&granted)).unwrap();
        let content = "---\nmemory_schema: slack-code/1\nsensitivity: normal\ntenant_id: tenant\n\
                       star_label: star\nworkspace_id: T1\naudience_kind: dm\naudience_id: U1\n---\n# Approved\n";
        std::fs::write(directory.path().join(&file), content).unwrap();
        let vault = Vault::open(&test_config(directory.path())).await.unwrap();
        let scoped = vault
            .with_read_scope(private_scope(scope_id, &granted))
            .unwrap();
        let paths = scoped
            .list_regular_files(Path::new(""), true, None, || Ok(()))
            .await
            .unwrap();
        assert_eq!(paths, std::slice::from_ref(&file));
        assert!(matches!(
            scoped
                .list_recent_periodic_notes(&NotePeriod::Daily, 5)
                .await,
            Err(VaultError::Authorization(_))
        ));
        std::fs::write(directory.path().join(&file), [0xff]).unwrap();
        for bound in [None, Some(0)] {
            assert!(matches!(
                scoped.read_private_observed(&file, bound),
                Err(VaultError::NoteNotFound(path)) if path == file
            ));
        }
        for explicit in [false, true] {
            assert!(matches!(
                scoped.read_scoped_batch_note(&file, explicit, 64).await,
                Err(VaultError::NoteNotFound(path)) if path == file
            ));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scoped_reads_reject_aliases_to_ungranted_native_paths() {
        let directory = tempfile::tempdir().unwrap();
        let scope_id = "slack-t1-dm-u1";
        let granted = format!("Organize/Work/{scope_id}");
        let target = PathBuf::from(format!("Capture/Raw/{scope_id}/private.md"));
        let alias = PathBuf::from(format!("{granted}/alias.md"));
        std::fs::create_dir_all(directory.path().join(target.parent().unwrap())).unwrap();
        std::fs::create_dir_all(directory.path().join(&granted)).unwrap();
        std::fs::write(
            directory.path().join(&target),
            "---\nmemory_schema: slack-code/1\nsensitivity: normal\ntenant_id: tenant\nstar_label: star\nworkspace_id: T1\naudience_kind: dm\naudience_id: U1\n---\n# Private\nSame audience, outside the path grant.\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            directory.path().join(&target),
            directory.path().join(&alias),
        )
        .unwrap();
        let vault = Vault::open(&test_config(directory.path())).await.unwrap();
        assert!(vault.read_note(&alias).await.unwrap().contains("# Private"));
        let scoped = vault
            .with_read_scope(private_scope(scope_id, &granted))
            .unwrap();
        assert!(matches!(
            scoped.read_note(&alias).await,
            Err(VaultError::NoteNotFound(_))
        ));
        assert!(matches!(
            scoped.read_source_snapshot(&alias).await,
            Err(VaultError::NoteNotFound(_))
        ));
        assert!(matches!(
            scoped.read_note_bounded(&alias, 1024).await,
            Err(VaultError::NoteNotFound(_))
        ));
        assert!(scoped.write_note(&alias, "overwrite").await.is_err());
        assert!(
            vault
                .read_note(&target)
                .await
                .unwrap()
                .contains("# Private")
        );
    }

    #[test]
    fn attached_source_protocol_failures_allow_future_reconciliation() {
        use crate::error::StorageErrorKind;

        for kind in [StorageErrorKind::Protocol, StorageErrorKind::Unsupported] {
            let error = VaultError::storage("scan", "note.md", kind, "injected failure");
            assert!(terminal_source_error(&error, false));
            assert!(!terminal_source_error(&error, true));
        }
        let identity = VaultError::storage(
            "reconnect",
            "",
            StorageErrorKind::IdentityChanged,
            "policy changed",
        );
        assert!(terminal_source_error(&identity, false));
        assert!(terminal_source_error(&identity, true));
        let pressure = VaultError::storage(
            "read",
            "note.md",
            StorageErrorKind::ResourceLimit,
            "source memory budget in use",
        );
        assert!(!terminal_source_error(&pressure, false));
    }

    #[tokio::test]
    async fn catalog_projection_turns_preserve_order_after_later_reads_finish_first() {
        let mut previous = None;
        let mut first = CatalogTurn::next(&mut previous);
        let mut second = CatalogTurn::next(&mut previous);
        let intents = Arc::new(Mutex::new(Vec::new()));
        let later_intents = Arc::clone(&intents);
        let (read_complete, later_read) = tokio::sync::oneshot::channel();
        let later = tokio::spawn(async move {
            read_complete.send(()).unwrap();
            second.wait().await;
            later_intents.lock().unwrap().push(("b.md", 2));
        });
        later_read.await.unwrap();
        assert!(intents.lock().unwrap().is_empty());
        first.wait().await;
        intents.lock().unwrap().push(("a.md", 1));
        drop(first);
        later.await.unwrap();
        assert_eq!(*intents.lock().unwrap(), [("a.md", 1), ("b.md", 2)]);
    }

    #[tokio::test]
    async fn reconnect_authentication_errors_preserve_existing_catalog_projections() {
        let directory = tempfile::tempdir().unwrap();
        let path = Path::new("note.md");
        std::fs::write(directory.path().join(path), "retainedneedle").unwrap();
        let vault = Vault::open(&tantivy_config(directory.path()))
            .await
            .unwrap();
        for operation in ["initialize", "connect", "reconnect", "realpath"] {
            let error = VaultError::storage(
                operation,
                "note.md",
                crate::error::StorageErrorKind::PermissionDenied,
                "credentials unavailable",
            );
            assert!(!invalid_catalog_document(&error));
            assert!(matches!(
                vault
                    .apply_catalog_read(path.to_owned(), Err(error), 0, None)
                    .await,
                Err(VaultError::Storage {
                    kind: crate::error::StorageErrorKind::PermissionDenied,
                    ..
                })
            ));
            assert!(vault.read_index().get_note(path).is_some());
            assert_eq!(
                vault.search_text("retainedneedle", 0).await.unwrap().len(),
                1
            );
            assert!(vault.inner.invalid_sources.lock().unwrap().is_empty());
        }
        for operation in ["open", "read", "stat", "lstat", "fstat"] {
            assert!(invalid_catalog_document(&VaultError::storage(
                operation,
                "note.md",
                crate::error::StorageErrorKind::PermissionDenied,
                "note is unreadable",
            )));
        }
    }

    #[tokio::test]
    async fn uncertain_native_write_refreshes_the_changed_key_without_a_watcher() {
        use crate::error::{MutationOutcome, StorageErrorKind};

        let directory = tempfile::tempdir().unwrap();
        let path = Path::new("note.md");
        std::fs::write(directory.path().join(path), "originalword").unwrap();
        let vault = Vault::open(&tantivy_config(directory.path()))
            .await
            .unwrap();
        assert!(!vault.watch_enabled());
        for (partial, valid) in [
            ("partialword".as_bytes(), true),
            (b"partialword \xf0".as_slice(), false),
        ] {
            let file = directory.path().join(path);
            let error = vault
                .run_mutation(move |_| async move {
                    // Model an I/O failure after a prefix reached the destination.
                    std::fs::write(file, partial).unwrap();
                    Err::<(), _>(
                        VaultError::storage(
                            "write",
                            "note.md",
                            StorageErrorKind::Unavailable,
                            "short write",
                        )
                        .with_mutation_outcome(MutationOutcome::Unknown),
                    )
                })
                .await
                .unwrap_err();
            let VaultError::Storage {
                message, outcome, ..
            } = error
            else {
                panic!("missing storage outcome");
            };
            assert_eq!(outcome, MutationOutcome::Unknown);
            assert!(message.contains("short write"));
            assert_eq!(message.contains("Index refresh failed"), !valid);
            assert_eq!(std::fs::read(directory.path().join(path)).unwrap(), partial);
            assert_eq!(vault.read_index().get_note(path).is_some(), valid);
            assert!(
                vault
                    .search_text("originalword", 0)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                vault.search_text("partialword", 0).await.unwrap().len(),
                usize::from(valid)
            );
        }
    }

    #[tokio::test]
    async fn committed_projection_errors_preserve_the_underlying_failure_kind() {
        use crate::error::{MutationOutcome, StorageErrorKind};

        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path());
        config.vault_path = PathBuf::from("sftp://fixture/vault");
        let vault = Vault::open(&config).await.unwrap();
        vault
            .background
            .worker
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .abort();
        for kind in [
            StorageErrorKind::Unavailable,
            StorageErrorKind::PermissionDenied,
            StorageErrorKind::IdentityChanged,
        ] {
            let error = vault.committed_error(
                Path::new("note.md"),
                VaultError::storage("read", "note.md", kind, "original cause"),
            );
            assert!(matches!(error, VaultError::Storage {
                kind: actual,
                outcome: MutationOutcome::Committed,
                ref message,
                ..
            } if actual == kind && message.contains("original cause")));
        }
        for (error, expected) in [
            (
                VaultError::Other("index flush failed".into()),
                StorageErrorKind::ProjectionFailure,
            ),
            (
                VaultError::InvalidFrontmatter {
                    path: "note.md".into(),
                    actual: "array",
                },
                StorageErrorKind::InvalidSource,
            ),
        ] {
            assert!(matches!(
                vault.committed_error(Path::new("note.md"), error),
                VaultError::Storage {
                    kind,
                    outcome: MutationOutcome::Committed,
                    ..
                } if kind == expected
            ));
        }
    }

    #[tokio::test]
    async fn temporary_source_pressure_preserves_complete_projections_without_watching() {
        let directory = tempfile::tempdir().unwrap();
        let path = Path::new("note.md");
        std::fs::write(directory.path().join(path), "#retainedtag\nretainedneedle").unwrap();
        #[cfg(not(has_embeddings))]
        let vault = Vault::open(&tantivy_config(directory.path()))
            .await
            .unwrap();
        #[cfg(has_embeddings)]
        let vault = {
            let model = Arc::new(TestEmbedder::new());
            let loader: EmbeddingLoaderFuture =
                Box::pin(async move { Ok(model as Arc<dyn embeddings::Embedder>) });
            let mut config = embedding_config(directory.path());
            config.tantivy = true;
            let vault = Vault::open_with_embedding_loader(&config, Some(loader))
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !vault
                    .embedding_status()
                    .is_some_and(|status| status.phase == embedding_runtime::EmbeddingPhase::Ready)
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            vault
        };
        assert!(!vault.watch_enabled());
        let before = vault.read_index().get_note(path).unwrap().clone();
        let mut verified_stat = before.stat.clone();
        verified_stat.modified = Some(jiff::Timestamp::now() + std::time::Duration::from_secs(5));
        let raw = vault.read_note(path).await.unwrap();
        assert_eq!(
            vault
                .apply_catalog_read(
                    path.to_owned(),
                    Ok(Some((Some(raw), verified_stat.clone()))),
                    0,
                    None,
                )
                .await
                .unwrap(),
            Some(false)
        );
        assert_eq!(
            vault.read_index().get_note(path).unwrap().stat.modified,
            verified_stat.modified
        );
        #[cfg(has_embeddings)]
        assert_eq!(
            vault
                .inner
                .embedding_runtime
                .get()
                .unwrap()
                .pending_kind(path),
            None
        );

        #[cfg(has_embeddings)]
        let capture = || {
            vault
                .inner
                .embedding_runtime
                .get()
                .unwrap()
                .query_snapshot()
                .unwrap()
                .capture_entries(vec![path.as_os_str().to_owned()])
                .remove(path.as_os_str())
                .unwrap()
        };
        #[cfg(has_embeddings)]
        let embedding_before = capture();
        let error = VaultError::storage(
            "read",
            "note.md",
            crate::error::StorageErrorKind::ResourceLimit,
            "source memory budget in use",
        );
        assert!(matches!(
            vault
                .apply_catalog_read(path.to_owned(), Err(error), 0, None)
                .await,
            Err(VaultError::Storage {
                kind: crate::error::StorageErrorKind::ResourceLimit,
                ..
            })
        ));
        let after = vault.read_index().get_note(path).unwrap().clone();
        assert_eq!(after.tags, before.tags);
        assert_eq!(after.stat.size, before.stat.size);
        assert_eq!(
            vault.search_text("retainedneedle", 0).await.unwrap().len(),
            1
        );
        assert!(vault.inner.invalid_sources.lock().unwrap().is_empty());
        #[cfg(has_embeddings)]
        assert!(Arc::ptr_eq(&embedding_before, &capture()));
    }

    #[tokio::test]
    async fn mutation_deadline_bounds_admission_and_serialization_before_dispatch() {
        let directory = tempfile::tempdir().unwrap();
        let vault = Vault::open(&test_config(directory.path())).await.unwrap();
        let held = vault.background.admission.acquire_many(16).await.unwrap();
        let dispatched = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&dispatched);
        let result = vault
            .run_mutation_before(
                Some(tokio::time::Instant::now() + std::time::Duration::from_millis(20)),
                move |_| async move {
                    observed.store(true, Ordering::Release);
                    Ok(())
                },
            )
            .await;
        assert!(matches!(
            result,
            Err(VaultError::Storage {
                outcome: crate::error::MutationOutcome::NotDispatched,
                ..
            })
        ));
        assert!(!dispatched.load(Ordering::Acquire));
        drop(held);
        let serialized = vault.inner.mutations.lock().await;
        let observed = Arc::clone(&dispatched);
        let result = vault
            .run_mutation_before(
                Some(tokio::time::Instant::now() + std::time::Duration::from_millis(20)),
                move |_| async move {
                    observed.store(true, Ordering::Release);
                    Ok(())
                },
            )
            .await;
        assert!(matches!(
            result,
            Err(VaultError::Storage {
                outcome: crate::error::MutationOutcome::NotDispatched,
                ..
            })
        ));
        assert!(!dispatched.load(Ordering::Acquire));
        drop(serialized);
        assert_eq!(vault.background.admission.available_permits(), 16);
    }

    #[tokio::test]
    async fn cancelled_mutation_caller_retains_owner_through_index_publication() {
        let directory = tempfile::tempdir().unwrap();
        let vault = Vault::open(&tantivy_config(directory.path()))
            .await
            .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let released = Arc::new(tokio::sync::Notify::new());
        let ready = entered.notified();
        let owner = vault.clone();
        let started = Arc::clone(&entered);
        let gate = Arc::clone(&released);
        let caller = tokio::spawn(async move {
            owner
                .run_mutation(move |vault| async move {
                    started.notify_one();
                    gate.notified().await;
                    vault
                        .write_note_inner(Path::new("retained.md"), "needle retained")
                        .await
                })
                .await
        });
        ready.await;
        caller.abort();
        let next_owner = vault.clone();
        let next = tokio::spawn(async move {
            next_owner
                .append_note(Path::new("retained.md"), " and next")
                .await
        });
        tokio::task::yield_now().await;
        assert!(
            !next.is_finished(),
            "next mutation must wait for the retained owner"
        );
        released.notify_one();
        next.await.unwrap().unwrap();
        assert_eq!(
            vault.read_note(Path::new("retained.md")).await.unwrap(),
            "needle retained and next"
        );
        let hits = vault.search_text("retained", 0).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, Path::new("retained.md"));
    }

    #[tokio::test]
    async fn admitted_mutation_keeps_one_deadline_across_source_operations() {
        let directory = tempfile::tempdir().unwrap();
        let vault = Vault::open(&test_config(directory.path())).await.unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(100);
        vault
            .run_mutation_before(Some(deadline), move |_| async move {
                let configured = std::time::Duration::from_secs(30);
                assert_eq!(storage::source_deadline(configured), deadline);
                tokio::time::sleep_until(deadline).await;
                assert_eq!(storage::source_deadline(configured), deadline);
                assert!(
                    tokio::time::timeout_at(
                        storage::source_deadline(configured),
                        std::future::pending::<()>(),
                    )
                    .await
                    .is_err()
                );
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn legal_growth_after_listing_is_admitted_without_another_scan() {
        let directory = tempfile::tempdir().unwrap();
        let path = Path::new("growing.md");
        std::fs::write(directory.path().join(path), "#old").unwrap();
        let vault = Vault::open(&test_config(directory.path())).await.unwrap();
        let storage = vault.storage().await.unwrap();
        let batch = storage.observe_batch(&[path.to_owned()]).await.unwrap();
        let listed = storage.file_stat(path).await.unwrap();
        let grown = "#grown\nA complete note that grew after the directory listing.\n";
        std::fs::write(directory.path().join(path), grown).unwrap();
        let initial = batch
            .read_with_stat_bounded(path, listed.size as usize)
            .await;
        assert!(listing_bound_exceeded(&initial));
        assert_eq!(
            vault.read_index().get_note(path).unwrap().stat.size,
            listed.size
        );

        let (raw, stat) = batch
            .read_with_stat_bounded(path, storage::sftp::MAX_READ_BYTES)
            .await
            .unwrap();
        let mut present = HashSet::from([path.as_os_str().to_owned()]);
        let mut next = HashMap::from([(path.as_os_str().to_owned(), listed)]);
        let outcome = vault
            .project_catalog_read(path.to_owned(), Ok(Some((Some(raw), stat))), 0, None)
            .await
            .unwrap()
            .unwrap();
        let (_, retry) = outcome.record(&mut present, &mut next);
        assert!(retry.is_none());
        assert_eq!(next[path.as_os_str()].size, grown.len() as u64);
        assert_eq!(vault.read_index().get_note(path).unwrap().tags, ["grown"]);
        assert!(vault.inner.invalid_sources.lock().unwrap().is_empty());

        let oversized = std::fs::OpenOptions::new()
            .write(true)
            .open(directory.path().join(path))
            .unwrap();
        oversized
            .set_len(storage::sftp::MAX_READ_BYTES as u64 + 1)
            .unwrap();
        let rejected = batch
            .read_with_stat_bounded(path, storage::sftp::MAX_READ_BYTES)
            .await;
        assert!(rejected.is_err());
        assert!(!listing_bound_exceeded(&rejected));
    }

    #[tokio::test]
    async fn maximum_search_context_retains_native_matches_and_complete_source() {
        let source = "# Context\n\npréface needle tail\n";
        for ranked in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("note.md"), source).unwrap();
            let mut config = test_config(directory.path());
            config.tantivy = ranked;
            let vault = Vault::open(&config).await.unwrap();
            for hits in [
                vault.search_regex("needle", usize::MAX).await.unwrap(),
                vault.search_text("needle", usize::MAX).await.unwrap(),
            ] {
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].path, Path::new("note.md"));
                assert_eq!(hits[0].matches.len(), 1);
                let matched = &hits[0].matches[0];
                assert_eq!(matched.context, source);
                let start = source[..source.find("needle").unwrap()].chars().count();
                assert_eq!(matched.match_start, start);
                assert_eq!(matched.match_end, start + "needle".len());
            }
        }
    }

    #[tokio::test]
    async fn zero_width_matches_count_against_tool_limits_only() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("note.md"), "x".repeat(16_384)).unwrap();
        let vault = Vault::open(&test_config(directory.path())).await.unwrap();
        let budget = SnippetBudget::bounded(0, None);
        let limited = vault.search_regex_with_limit("", budget, 1).await;
        assert!(!listing_bound_exceeded(&limited));
        assert!(limited.unwrap_err().is_search_result_limit());
        let exact = SnippetBudget::bounded(0, Some(16_384));
        let hits = vault.search_regex_with_limit("", exact, 1).await.unwrap();
        assert_eq!(hits[0].matches.windows.len(), 16_384);
        assert_eq!(
            vault.search_regex("", 0).await.unwrap()[0].matches.len(),
            16_385
        );
        let index = vault.read_index();
        let all = index.search_regex(directory.path(), "", 0, 0).unwrap();
        assert_eq!(all[0].matches.len(), 16_385);
    }

    #[test]
    fn native_search_errors_report_the_cause_without_custom_io_payloads() {
        use crate::error::StorageErrorKind;
        use std::io::ErrorKind;

        for (cause, expected) in [
            (ErrorKind::InvalidData, StorageErrorKind::InvalidSource),
            (
                ErrorKind::PermissionDenied,
                StorageErrorKind::PermissionDenied,
            ),
            (ErrorKind::Other, StorageErrorKind::Unavailable),
        ] {
            let error = std::io::Error::new(cause, "sensitive input");
            let failure =
                skip_changed_search_candidate(Path::new("note.md"), error.into()).unwrap_err();
            assert!(!failure.to_string().contains("sensitive input"));
            assert!(matches!(failure, VaultError::Storage { kind, .. } if kind == expected));
        }
    }

    #[tokio::test]
    async fn native_search_fails_when_a_selected_note_is_no_longer_utf8() {
        for ranked in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            std::fs::write(root.join("a.md"), "needle healthy").unwrap();
            let path = root.join("z.md");
            std::fs::write(&path, "needle damaged").unwrap();
            let mut config = test_config(root);
            config.watch = false;
            config.tantivy = ranked;
            let vault = Vault::open(&config).await.unwrap();
            std::fs::write(&path, [0xff]).unwrap();

            let assert_invalid = |result: VaultResult<Vec<SearchResult>>| {
                assert!(matches!(
                    result.unwrap_err(),
                    VaultError::Storage {
                        operation,
                        path,
                        kind: crate::error::StorageErrorKind::InvalidSource,
                        ..
                    } if operation == "read" && path == "z.md"
                ));
            };
            assert_invalid(vault.search_regex("needle", 0).await);
            assert_invalid(vault.search_text("needle", 20).await);
            assert_invalid(vault.read_index().search_regex(root, "needle", 0, 0));
            assert_invalid(vault.read_index().search_text(root, "needle", 0));

            // A satisfied scan limit and a score-only ranked query require
            // no source bytes from the damaged note.
            let first = vault
                .search_text_with_options("healthy", 20, 1, false, None)
                .await
                .unwrap();
            assert_eq!(first[0].path, Path::new("a.md"));
            if ranked {
                let hits = vault.search_text("damaged", 0).await.unwrap();
                assert_eq!(hits[0].path, Path::new("z.md"));
                assert!(hits[0].matches.is_empty());
            }
            std::fs::write(&path, "needle repaired").unwrap();
            assert_eq!(vault.search_regex("needle", 0).await.unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn ordinary_search_skips_missing_or_nonregular_candidates() {
        for ranked in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("a.md"), "needle vanished").unwrap();
            std::fs::write(directory.path().join("z.md"), "needle retained").unwrap();
            let mut config = test_config(directory.path());
            config.watch = false;
            config.tantivy = ranked;
            let vault = Vault::open(&config).await.unwrap();
            assert!(!vault.is_scoped());
            std::fs::remove_file(directory.path().join("a.md")).unwrap();

            let assert_skipped = async || {
                for hits in [
                    vault.search_regex("needle", 40).await.unwrap(),
                    vault
                        .search_regex_with_limit("needle", SnippetBudget::bounded(40, None), 1)
                        .await
                        .map(search_utils::separate_results)
                        .unwrap(),
                ] {
                    assert_eq!(hits.len(), 1);
                    assert_eq!(hits[0].path, Path::new("z.md"));
                }
                if ranked {
                    let hits = vault.search_text("vanished", 40).await.unwrap();
                    assert_eq!(hits[0].path, Path::new("a.md"));
                    assert!(hits[0].score.is_some());
                    assert!(hits[0].matches.is_empty());
                } else {
                    let hits = vault.search_text("needle", 40).await.unwrap();
                    assert_eq!(hits.len(), 1);
                    assert_eq!(hits[0].path, Path::new("z.md"));
                }
                let index = vault.read_index();
                assert!(index.get_note(Path::new("a.md")).is_some());
                let hits = index.search_text(directory.path(), "needle", 40).unwrap();
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].path, Path::new("z.md"));
            };
            assert_skipped().await;
            #[cfg(unix)]
            {
                let _socket =
                    std::os::unix::net::UnixListener::bind(directory.path().join("a.md")).unwrap();
                assert_skipped().await;
            }
        }
    }

    #[tokio::test]
    async fn literal_text_search_does_not_inherit_the_regexp_pattern_length_cap() {
        let directory = tempfile::tempdir().unwrap();
        let literal = ".+[]?*".repeat(180);
        std::fs::write(directory.path().join("literal.md"), &literal).unwrap();
        let vault = Vault::open(&test_config(directory.path())).await.unwrap();
        let hits = vault.search_text(&literal, 0).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, Path::new("literal.md"));
        assert_eq!(hits[0].matches[0].context, literal);
        assert!(matches!(
            vault.search_regex(&literal, 0).await,
            Err(VaultError::InvalidRegex { .. })
        ));
        assert!(matches!(
            vault.search_regex(&"a".repeat(1001), 0).await,
            Err(VaultError::InvalidRegex { .. })
        ));
    }

    #[tokio::test]
    async fn remote_data_locations_are_explicitly_unresolved_before_initialization() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path());
        config.vault_path = PathBuf::from("sftp://fixture/vault");
        let vault = Vault::open(&config).await.unwrap();
        vault
            .background
            .worker
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .abort();
        assert_eq!(vault.mcp_data(), None);
        assert_eq!(vault.resolved_mcp_data(), None);
        assert_eq!(vault.mcp_home(), None);
    }

    #[tokio::test]
    async fn watch_disabled_scan_cannot_revert_later_mutations_and_releases_tracking() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path());
        config.vault_path = PathBuf::from("sftp://fixture/vault");
        config.watch = false;
        config.tantivy = true;
        let vault = Vault::open(&config).await.unwrap();
        // Use the native source adapter to control observations without a network
        // clock; the vault still executes the remote reconciliation path.
        vault
            .background
            .worker
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .abort();
        assert!(
            vault
                .inner
                .source
                .set(Storage::Local(
                    fs::VaultRoot::open(directory.path()).unwrap()
                ))
                .is_ok()
        );
        vault.inner.catalog_ready.store(true, Ordering::Release);
        vault.update_source_status(|status| {
            status.availability = "available".into();
            status.catalog_phase = "ready".into();
        });
        let existing = Path::new("existing.md");
        let created = Path::new("created.md");
        vault.write_note(existing, "old source").await.unwrap();
        assert!(vault.inner.changed.lock().unwrap().is_empty());
        let scan = vault.begin_source_scan().await;
        let old = vault
            .storage()
            .await
            .unwrap()
            .read_observed_with_stat(existing)
            .await
            .unwrap();
        vault.write_note(existing, "updated source").await.unwrap();
        vault
            .create_note(created, "created source", None)
            .await
            .unwrap();
        assert!(
            vault
                .apply_catalog_read(
                    existing.to_owned(),
                    Ok(Some((Some(old.0), old.1))),
                    scan.start,
                    None,
                )
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            vault
                .apply_catalog_read(created.to_owned(), Ok(None), scan.start, None,)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(vault.search_text("updated", 0).await.unwrap().len(), 1);
        assert_eq!(vault.search_text("created", 0).await.unwrap().len(), 1);
        drop(scan);
        assert!(!vault.inner.scan_active.load(Ordering::Acquire));
        assert!(vault.inner.changed.lock().unwrap().is_empty());
        vault.write_note(existing, "idle source").await.unwrap();
        assert!(vault.inner.changed.lock().unwrap().is_empty());

        let entered = Arc::new(tokio::sync::Notify::new());
        let ready = entered.notified();
        let owner = vault.clone();
        let started = Arc::clone(&entered);
        let scanner = tokio::spawn(async move {
            let _scan = owner.begin_source_scan().await;
            started.notify_one();
            std::future::pending::<()>().await;
        });
        ready.await;
        vault
            .write_note(existing, "after cancellation")
            .await
            .unwrap();
        assert!(!vault.inner.changed.lock().unwrap().is_empty());
        scanner.abort();
        assert!(scanner.await.unwrap_err().is_cancelled());
        assert!(!vault.inner.scan_active.load(Ordering::Acquire));
        assert!(vault.inner.changed.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn regular_listing_keeps_file_aliases_and_rejects_selected_escapes() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("note.md"), "inside").unwrap();
        std::fs::create_dir(directory.path().join("folder")).unwrap();
        std::fs::write(directory.path().join("folder/nested.md"), "nested").unwrap();
        symlink("note.md", directory.path().join("alias.md")).unwrap();
        symlink("folder", directory.path().join("directory-alias")).unwrap();
        let vault = Vault::open(&test_config(directory.path())).await.unwrap();
        let files = vault
            .list_regular_files(Path::new(""), true, None, || Ok(()))
            .await
            .unwrap();
        assert_eq!(
            files,
            ["alias.md", "folder/nested.md", "note.md"].map(PathBuf::from)
        );
        assert!(
            vault
                .list_files(Path::new(""), false, None)
                .await
                .unwrap()
                .contains(&PathBuf::from("directory-alias"))
        );
        std::fs::write(outside.path().join("secret.md"), "outside").unwrap();
        symlink(
            outside.path().join("secret.md"),
            directory.path().join("escape.md"),
        )
        .unwrap();
        assert!(matches!(
            vault
                .list_regular_files(Path::new(""), false, None, || Ok(()))
                .await,
            Err(VaultError::OutsideVault(_))
        ));
        assert_eq!(
            vault
                .list_regular_files(Path::new(""), false, Some("alias.md"), || Ok(()))
                .await
                .unwrap(),
            [PathBuf::from("alias.md")]
        );
    }

    #[tokio::test]
    async fn uncertain_mutation_withdraws_catalog_and_wakes_repair_without_watching() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path());
        config.vault_path = PathBuf::from("sftp://fixture/vault");
        config.watch = false;
        let vault = Vault::open(&config).await.unwrap();
        vault.inner.catalog_ready.store(true, Ordering::Release);
        vault.update_source_status(|status| {
            status.availability = "unavailable".into();
            status.catalog_phase = "degraded".into();
        });
        vault
            .write_index()
            .apply_observation(
                Path::new("cached.md"),
                Some("#cached".into()),
                FileStat {
                    size: 7,
                    created: None,
                    modified: None,
                },
                None,
                false,
            )
            .unwrap();
        #[cfg(has_embeddings)]
        assert!(vault.require_semantic_catalog().is_ok());
        assert!(!vault.begin_reconciliation(true));
        assert!(vault.catalog_ready());
        assert_eq!(vault.source_status().unwrap().catalog_phase, "reconciling");
        assert_eq!(vault.search_by_tag("cached").unwrap().len(), 1);
        let mut error = VaultError::storage(
            "replace",
            "note.md",
            crate::error::StorageErrorKind::Unavailable,
            "publication acknowledgment was lost",
        )
        .with_mutation_outcome(crate::error::MutationOutcome::Unknown);
        vault.reconcile_after_mutation_error(&mut error).await;
        assert!(vault.inner.reconcile_needed.load(Ordering::Acquire));
        #[cfg(has_embeddings)]
        assert!(vault.require_semantic_catalog().is_err());
        vault.inner.reconcile_wakeup.notified().await;
        assert!(matches!(
            vault.require_catalog(),
            Err(VaultError::Storage {
                kind: crate::error::StorageErrorKind::Unavailable,
                ..
            })
        ));
        // Consuming a repair request does not make the previous projection valid.
        vault.inner.reconcile_needed.store(false, Ordering::Release);
        assert!(vault.require_catalog().is_err());
        let mut identity_error = VaultError::storage(
            "replace",
            "note.md",
            crate::error::StorageErrorKind::IdentityChanged,
            "reopen required",
        )
        .with_mutation_outcome(crate::error::MutationOutcome::Unknown);
        vault
            .reconcile_after_mutation_error(&mut identity_error)
            .await;
        assert!(!vault.inner.reconcile_needed.load(Ordering::Acquire));
        // The background owner has not been polled; dropping the vault cancels
        // initialization without launching a connection to the fixture hostname.
        drop(vault);
    }

    const PERIODIC_PERIODS: [NotePeriod; 5] = [
        NotePeriod::Daily,
        NotePeriod::Weekly,
        NotePeriod::Monthly,
        NotePeriod::Quarterly,
        NotePeriod::Yearly,
    ];

    fn configure_periodic_template(root: &Path, period: &NotePeriod, template: &Path) {
        let key = match period {
            NotePeriod::Daily => "daily",
            NotePeriod::Weekly => "weekly",
            NotePeriod::Monthly => "monthly",
            NotePeriod::Quarterly => "quarterly",
            NotePeriod::Yearly => "yearly",
        };
        let entry = serde_json::json!({
            "enabled": true,
            "format": "YYYY-MM-DD",
            "folder": "Periodic",
            "template": template,
        });
        let (config_path, config) = match period {
            NotePeriod::Daily => (root.join(".obsidian/daily-notes.json"), entry),
            _ => (
                root.join(".obsidian/plugins/periodic-notes/data.json"),
                serde_json::json!({(key): entry}),
            ),
        };
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    }

    fn periodic_template_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("vault");
        create_test_vault(&root);
        let canary = directory.path().join("canary.md");
        std::fs::write(&canary, "outside template canary").unwrap();
        (directory, root, canary)
    }

    async fn assert_periodic_template_rejected(
        root: &Path,
        canary: &Path,
        period: &NotePeriod,
        template: &Path,
    ) {
        configure_periodic_template(root, period, template);
        let vault = Vault::open(&test_config(root)).await.unwrap();
        let date = Date::new(2026, 1, 2).unwrap();

        let result = vault.create_periodic_note(period, Some(date), None).await;

        assert!(
            matches!(
                result,
                Err(VaultError::OutsideVault(_) | VaultError::InvalidPath(_))
            ),
            "{period:?}: {result:?}"
        );
        assert!(!root.join("Periodic").exists());
        assert_eq!(
            std::fs::read_to_string(canary).unwrap(),
            "outside template canary"
        );
    }

    #[tokio::test]
    async fn periodic_templates_reject_parent_directory_escape() {
        for period in PERIODIC_PERIODS {
            let (_directory, root, canary) = periodic_template_fixture();
            assert_periodic_template_rejected(&root, &canary, &period, Path::new("../canary"))
                .await;
        }
    }

    #[tokio::test]
    async fn periodic_templates_reject_absolute_paths() {
        for period in PERIODIC_PERIODS {
            let (_directory, root, canary) = periodic_template_fixture();
            assert_periodic_template_rejected(&root, &canary, &period, &canary).await;
        }
    }

    #[tokio::test]
    async fn periodic_templates_allow_missing_vault_relative_templates() {
        for period in PERIODIC_PERIODS {
            let (_directory, root, _canary) = periodic_template_fixture();
            configure_periodic_template(&root, &period, Path::new("Templates/missing"));
            let vault = Vault::open(&test_config(&root)).await.unwrap();
            let date = Date::new(2026, 1, 2).unwrap();

            let note = vault
                .create_periodic_note(&period, Some(date), None)
                .await
                .unwrap();

            assert!(vault.read_note(&note).await.unwrap().is_empty());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn periodic_templates_reject_symlinks_outside_the_vault() {
        for period in PERIODIC_PERIODS {
            let (_directory, root, canary) = periodic_template_fixture();
            std::fs::create_dir(root.join("Templates")).unwrap();
            std::os::unix::fs::symlink(&canary, root.join("Templates/linked.md")).unwrap();
            assert_periodic_template_rejected(
                &root,
                &canary,
                &period,
                Path::new("Templates/linked"),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn periodic_templates_resolve_vault_relative_unicode_paths_with_optional_extension() {
        for period in PERIODIC_PERIODS {
            for template in [
                "Templates/Élan",
                "Templates/Élan.md",
                "Templates/E\u{301}lan",
            ] {
                let (_directory, root, _canary) = periodic_template_fixture();
                std::fs::create_dir(root.join("Templates")).unwrap();
                std::fs::write(
                    root.join("Templates/E\u{301}lan.md"),
                    "Created {{date:YYYY-MM-DD}} {{title}}",
                )
                .unwrap();
                configure_periodic_template(&root, &period, Path::new(template));
                let vault = Vault::open(&test_config(&root)).await.unwrap();
                let date = Date::new(2026, 1, 2).unwrap();

                let note = vault
                    .create_periodic_note(&period, Some(date), None)
                    .await
                    .unwrap();

                assert_eq!(note, Path::new("Periodic/2026-01-02.md"));
                assert_eq!(
                    vault.read_note(&note).await.unwrap(),
                    "Created 2026-01-02 2026-01-02"
                );
            }
        }
    }

    #[tokio::test]
    async fn periodic_templates_follow_native_case_matching() {
        for period in PERIODIC_PERIODS {
            for template in ["templates/daily", "templates/daily.md"] {
                let (_directory, root, _canary) = periodic_template_fixture();
                std::fs::create_dir(root.join("Templates")).unwrap();
                std::fs::write(root.join("Templates/Daily.md"), "Created {{title}}").unwrap();
                let native_match = root.join("templates/daily.md").is_file();
                configure_periodic_template(&root, &period, Path::new(template));
                let vault = Vault::open(&test_config(&root)).await.unwrap();
                let date = Date::new(2026, 1, 2).unwrap();

                let note = vault
                    .create_periodic_note(&period, Some(date), None)
                    .await
                    .unwrap();

                assert_eq!(
                    vault.read_note(&note).await.unwrap(),
                    if native_match {
                        "Created 2026-01-02"
                    } else {
                        ""
                    }
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn periodic_templates_reject_native_case_matched_symlinks_outside_the_vault() {
        for period in PERIODIC_PERIODS {
            let (_directory, root, canary) = periodic_template_fixture();
            std::fs::create_dir(root.join("Templates")).unwrap();
            std::os::unix::fs::symlink(&canary, root.join("Templates/Linked.md")).unwrap();
            if !root.join("templates/linked.md").is_file() {
                continue;
            }

            assert_periodic_template_rejected(
                &root,
                &canary,
                &period,
                Path::new("templates/linked"),
            )
            .await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn periodic_templates_allow_symlinks_to_templates_inside_the_vault() {
        for period in PERIODIC_PERIODS {
            let (_directory, root, _canary) = periodic_template_fixture();
            std::fs::create_dir(root.join("Templates")).unwrap();
            std::fs::write(root.join("Templates/inside.md"), "Inside {{title}}").unwrap();
            std::os::unix::fs::symlink("inside.md", root.join("Templates/linked.md")).unwrap();
            configure_periodic_template(&root, &period, Path::new("Templates/linked"));
            let vault = Vault::open(&test_config(&root)).await.unwrap();
            let date = Date::new(2026, 1, 2).unwrap();

            let note = vault
                .create_periodic_note(&period, Some(date), None)
                .await
                .unwrap();

            assert_eq!(vault.read_note(&note).await.unwrap(), "Inside 2026-01-02");
        }
    }

    #[cfg(has_embeddings)]
    struct TestEmbedder {
        identity: embeddings::EmbeddingSpaceIdentity,
        inputs: Mutex<Vec<String>>,
    }

    #[cfg(has_embeddings)]
    impl TestEmbedder {
        fn new() -> Self {
            Self {
                identity: embeddings::EmbeddingSpaceIdentity {
                    backend: embeddings::EmbeddingBackendKind::Local,
                    model: "vault-test".into(),
                    endpoint_fingerprint: None,
                    dimension: 2,
                    input_version: embeddings::EMBEDDING_INPUT_VERSION,
                    tokenizer_fingerprint: [1; 32],
                    max_input_tokens: 8192,
                    chunking_version: crate::vault::embedding_input::CHUNKING_VERSION,
                },
                inputs: Mutex::new(Vec::new()),
            }
        }
    }

    #[cfg(has_embeddings)]
    impl embeddings::Embedder for TestEmbedder {
        fn input_policy(&self) -> &crate::vault::embedding_input::EmbeddingInputPolicy {
            &crate::vault::embedding_input::EmbeddingInputPolicy {
                max_input_tokens: 8192,
                tokenizer_fingerprint: [1; 32],
            }
        }

        fn count_tokens(&self, text: &str) -> VaultResult<usize> {
            Ok(text.chars().count())
        }

        fn request_limits(&self) -> crate::vault::embedding_input::EmbeddingRequestLimits {
            crate::vault::embedding_input::EmbeddingRequestLimits {
                max_inputs: 64,
                max_total_tokens: 8192 * 64,
                max_request_bytes: 16 * 1024 * 1024,
            }
        }

        fn dimension(&self) -> usize {
            self.identity.dimension
        }

        fn space_identity(&self) -> &embeddings::EmbeddingSpaceIdentity {
            &self.identity
        }

        fn embed_batch(&self, texts: &[&str]) -> VaultResult<Vec<Vec<f32>>> {
            self.inputs
                .lock()
                .unwrap()
                .extend(texts.iter().map(|text| (*text).to_string()));
            Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
        }
    }

    #[cfg(has_embeddings)]
    fn blocked_embedding_loader() -> EmbeddingLoaderFuture {
        Box::pin(std::future::pending())
    }

    #[cfg(has_embeddings)]
    fn embedding_config(vault_root: &Path) -> Config {
        let mut config = test_config(vault_root);
        config.embeddings = true;
        config
    }

    #[tokio::test]
    async fn vault_open_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let config = test_config(dir.path());

        let vault = Vault::open(&config).await;
        assert!(vault.is_ok());
    }

    #[tokio::test]
    async fn vault_open_without_obsidian_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());

        let vault = Vault::open(&config).await;
        assert!(vault.is_ok(), "should succeed even without .obsidian/");
    }

    #[tokio::test]
    async fn vault_open_nonexistent_path() {
        let config = Config {
            vault_path: PathBuf::from("/nonexistent/path/that/does/not/exist"),
            watch: false,
            log_level: "error".into(),
            transport: crate::config::Transport::Stdio,
            http_host: crate::config::DEFAULT_HTTP_HOST,
            http_port: crate::config::DEFAULT_HTTP_PORT,
            tantivy: false,
            embeddings: false,
            embeddings_model: String::new(),
            hybrid_alpha: 0.25,
            embedding_provider: None,
            tool_filter: crate::config::ToolFilter::Full,
            mcp_data_dir: None,
            exclude_patterns: vec![],
        };

        let result = Vault::open(&config).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn vault_read_write_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());

        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("hello.md"), "# Hello\nWorld")
            .await
            .unwrap();
        let content = vault.read_note(Path::new("hello.md")).await.unwrap();
        assert_eq!(content, "# Hello\nWorld");
    }

    #[tokio::test]
    async fn vault_append_note() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("log.md"), "line one\n")
            .await
            .unwrap();
        vault
            .append_note(Path::new("log.md"), "line two\n")
            .await
            .unwrap();

        let content = vault.read_note(Path::new("log.md")).await.unwrap();
        assert_eq!(content, "line one\nline two\n");
    }

    #[tokio::test]
    async fn inserts_keep_a_terminal_frontmatter_delimiter_on_its_own_line() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();
        let path = Path::new("log.md");
        for newline in ["\n", "\r\n"] {
            let note = format!("---{newline}status: ready{newline}---");
            vault.write_note(path, &note).await.unwrap();
            for text in ["entry\n", " \n"] {
                for result in [
                    vault.prepend_note(path, text).await,
                    vault.append_note(path, text).await,
                ] {
                    assert!(matches!(result, Err(VaultError::InvalidSourceRange(_))));
                }
            }
            vault.prepend_note(path, "").await.unwrap();
            vault.append_note(path, "").await.unwrap();
            assert_eq!(vault.read_note(path).await.unwrap(), note);

            let text = format!("{newline}記録");
            vault.prepend_note(path, &text).await.unwrap();
            assert_eq!(
                vault.read_note(path).await.unwrap(),
                format!("{note}{text}")
            );
            vault.write_note(path, &note).await.unwrap();
            vault.append_note(path, &text).await.unwrap();
            assert_eq!(
                vault.read_note(path).await.unwrap(),
                format!("{note}{text}")
            );
        }

        for note in [
            "",
            "---",
            "body\n---",
            "---\nx: 1\n---\n",
            "---\nx: 1\n---\nbody\n---",
        ] {
            vault.write_note(path, note).await.unwrap();
            vault.append_note(path, "raw").await.unwrap();
            assert_eq!(vault.read_note(path).await.unwrap(), format!("{note}raw"));
        }
    }

    #[tokio::test]
    async fn append_validates_the_whole_note_before_creation_or_update() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();
        let path = Path::new("new/draft.md");
        let destination = dir.path().join(path);

        assert!(vault.append_note(path, "---\nDraft\n---\n").await.is_err());
        assert!(!destination.exists());
        vault.append_note(path, "---\n").await.unwrap();

        #[cfg(unix)]
        {
            let other = std::fs::OpenOptions::new()
                .write(true)
                .open(&destination)
                .unwrap();
            fs2::FileExt::try_lock_exclusive(&other).unwrap();
            assert!(matches!(
                vault.append_note(path, "Draft\n").await,
                Err(VaultError::Storage {
                    kind: crate::error::StorageErrorKind::Conflict,
                    outcome: crate::error::MutationOutcome::NotDispatched,
                    ..
                })
            ));
            assert_eq!(std::fs::read_to_string(&destination).unwrap(), "---\n");
        }

        vault.append_note(path, "Draft\n").await.unwrap();
        // Closing the frontmatter now would turn plain text into a scalar.
        assert!(vault.append_note(path, "---\n").await.is_err());
        assert_eq!(
            std::fs::read_to_string(destination).unwrap(),
            "---\nDraft\n"
        );
    }

    #[tokio::test]
    async fn vault_delete_removes_from_index() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("ephemeral.md"), "# Gone soon")
            .await
            .unwrap();
        assert!(
            vault
                .get_note_metadata(Path::new("ephemeral.md"))
                .await
                .is_ok()
        );

        vault.delete_note(Path::new("ephemeral.md")).await.unwrap();
        assert!(
            vault
                .get_note_metadata(Path::new("ephemeral.md"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn vault_move_updates_index() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("old.md"), "# Moved")
            .await
            .unwrap();
        assert!(vault.get_note_metadata(Path::new("old.md")).await.is_ok());

        let new_path = vault
            .move_note(Path::new("old.md"), Path::new("subdir/new.md"))
            .await
            .unwrap();
        assert_eq!(new_path, PathBuf::from("subdir/new.md"));

        assert!(vault.get_note_metadata(Path::new("old.md")).await.is_err());
        assert!(
            vault
                .get_note_metadata(Path::new("subdir/new.md"))
                .await
                .is_ok()
        );

        let content = vault.read_note(Path::new("subdir/new.md")).await.unwrap();
        assert_eq!(content, "# Moved");
    }

    #[tokio::test]
    async fn vault_metadata_accepts_canonically_equivalent_unicode_path() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let composed = "02_База-знаний/Сущности/lic1c.md";
        let decomposed: String = composed.nfd().collect();
        let disk_path = PathBuf::from(&decomposed);
        std::fs::create_dir_all(dir.path().join(disk_path.parent().unwrap())).unwrap();
        std::fs::write(dir.path().join(&disk_path), "# License\n").unwrap();

        let vault = Vault::open(&test_config(dir.path())).await.unwrap();
        let meta = vault.get_note_metadata(Path::new(composed)).await.unwrap();

        assert_eq!(meta.path, disk_path);
    }

    #[tokio::test]
    async fn vault_batch_metadata_uses_exact_index_paths_without_resolution() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let composed = "Knowledge/é.md";
        let decomposed: String = composed.nfd().collect();
        let disk_path = PathBuf::from(&decomposed);
        std::fs::create_dir_all(dir.path().join(disk_path.parent().unwrap())).unwrap();
        std::fs::write(dir.path().join(&disk_path), "# Unicode\n").unwrap();

        let vault = Vault::open(&test_config(dir.path())).await.unwrap();
        let indexed = vault
            .list_with_metadata(Path::new("Knowledge"), false, None, |path, metadata| {
                Some((path, metadata.map(|note| note.title.clone())))
            })
            .await
            .unwrap();
        assert_eq!(indexed, vec![(disk_path, Some("e\u{301}".into()))]);

        let index = vault.read_index();
        assert!(index.get_note(Path::new("missing.md")).is_none());
        assert!(index.get_note(Path::new(composed)).is_none());
    }

    #[tokio::test]
    async fn append_after_external_rename_retires_the_prior_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let old = Path::new("Café.md");
        let actual = Path::new("Cafe\u{301}.md");
        std::fs::write(root.join(old), "#handover coffeebean").unwrap();
        std::fs::write(root.join("Reference.md"), "[[Café]]").unwrap();
        let vault = Vault::open(&tantivy_config(root)).await.unwrap();
        assert_eq!(vault.read_index().backlinks_to(old).len(), 1);

        std::fs::rename(root.join(old), root.join(actual)).unwrap();
        vault.append_note(actual, " confirmed").await.unwrap();

        let index = vault.read_index();
        assert_eq!(index.stats().total_notes, 2);
        assert!(!index.tracks(old));
        assert_eq!(index.source_revision(old), None);
        assert_eq!(index.notes_with_tag("handover").len(), 1);
        assert_eq!(index.backlinks_to(actual).len(), 1);
        let hits = vault.tantivy().unwrap().search("coffeebean", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, actual);
    }

    #[tokio::test]
    async fn delete_after_external_rename_retires_the_prior_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let old = Path::new("Café.md");
        let actual = Path::new("Cafe\u{301}.md");
        std::fs::write(root.join(old), "coffeebean").unwrap();
        let vault = Vault::open(&tantivy_config(root)).await.unwrap();
        std::fs::rename(root.join(old), root.join(actual)).unwrap();

        vault.delete_note(actual).await.unwrap();

        assert!(vault.read_index().notes().is_empty());
        let lexical = vault.tantivy().unwrap();
        assert!(lexical.search("coffeebean", 5).unwrap().is_empty());
    }

    #[tokio::test]
    async fn refresh_retires_the_prior_spelling_if_the_parent_is_already_gone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let old = Path::new("Menu/Café.md");
        let actual = Path::new("Menu/café.md");
        std::fs::create_dir(root.join("Menu")).unwrap();
        std::fs::write(root.join(old), "coffeebean").unwrap();
        let vault = Vault::open(&tantivy_config(root)).await.unwrap();
        assert!(vault.read_index().tracks(old));
        std::fs::rename(root.join(old), root.join(actual)).unwrap();
        std::fs::remove_file(root.join(actual)).unwrap();
        std::fs::remove_dir(root.join("Menu")).unwrap();

        vault.reindex_source_local(actual).unwrap();
        assert!(vault.read_index().notes().is_empty());
        let lexical = vault.tantivy().unwrap();
        assert!(lexical.search("coffeebean", 5).unwrap().is_empty());
    }

    #[tokio::test]
    async fn append_preserves_distinct_native_spellings() {
        for (original, other) in [
            ("Café.md", "Cafe\u{301}.md"),
            ("Café.md", "café.md"),
            ("Izmir.md", "ızmir.md"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            std::fs::write(root.join(original), "#first").unwrap();
            if root.join(other).exists() {
                continue; // This volume treats the two spellings as one entry.
            }
            let vault = Vault::open(&test_config(root)).await.unwrap();
            std::fs::write(root.join(other), "#second").unwrap();
            vault
                .append_note(Path::new(other), " updated")
                .await
                .unwrap();
            let index = vault.read_index();
            assert_eq!(index.get_note(Path::new(original)).unwrap().tags, ["first"]);
            assert_eq!(index.get_note(Path::new(other)).unwrap().tags, ["second"]);
        }
    }

    #[tokio::test]
    async fn renamed_note_retires_all_missing_spellings_but_keeps_live_siblings() {
        for keep_sibling in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let old = Path::new("Menu/Café.md");
            let sibling = Path::new("Menu/Cafe\u{301}.md");
            let actual = Path::new("Menu/café.md");
            std::fs::create_dir(root.join("Menu")).unwrap();
            std::fs::write(root.join(old), "coffeebean").unwrap();
            if root.join(sibling).exists() || root.join(actual).exists() {
                return; // This volume cannot distinguish all three names.
            }
            std::fs::write(root.join(sibling), "tealeaf").unwrap();
            let vault = Vault::open(&tantivy_config(root)).await.unwrap();
            assert_eq!(vault.read_index().notes().len(), 2);
            std::fs::rename(root.join(old), root.join(actual)).unwrap();
            if !keep_sibling {
                std::fs::remove_file(root.join(sibling)).unwrap();
            }

            vault.append_note(actual, " confirmed").await.unwrap();
            let index = vault.read_index();
            assert!(!index.tracks(old));
            assert_eq!(index.source_revision(old), None);
            assert!(index.tracks(actual));
            assert_eq!(index.tracks(sibling), keep_sibling);
            assert_eq!(index.notes().len(), 1 + usize::from(keep_sibling));
            let lexical = vault.tantivy().unwrap();
            let hits = lexical.search("coffeebean", 5).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].0, actual);
            let tea = lexical.search("tealeaf", 5).unwrap();
            assert_eq!(tea.len(), usize::from(keep_sibling));
            if keep_sibling {
                assert_eq!(tea[0].0, sibling);
            }
        }
    }

    #[tokio::test]
    async fn recreation_and_rename_respect_the_current_spelling_exclusion() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let public = Path::new("Café.md");
        let excluded = Path::new("Cafe\u{301}.md");
        let mut config = tantivy_config(root);
        config.exclude_patterns = vec![excluded.to_str().unwrap().into()];
        std::fs::write(root.join(public), "coffeebean").unwrap();
        let vault = Vault::open(&config).await.unwrap();
        let lexical = vault.tantivy().unwrap();

        std::fs::remove_file(root.join(public)).unwrap();
        vault
            .create_note(excluded, "replacement", None)
            .await
            .unwrap();
        assert_eq!(vault.vault_stats().unwrap().excluded_notes, 1);
        assert!(vault.read_index().notes().is_empty());
        assert!(lexical.search("coffeebean", 5).unwrap().is_empty());

        std::fs::rename(root.join(excluded), root.join(public)).unwrap();
        vault.append_note(public, " edited").await.unwrap();
        assert_eq!(vault.vault_stats().unwrap().excluded_notes, 0);
        assert_eq!(lexical.search("replacement", 5).unwrap().len(), 1);
        assert!(lexical.search("coffeebean", 5).unwrap().is_empty());
    }

    #[tokio::test]
    async fn vault_write_delete_and_move_use_unicode_canonical_index_key() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let composed = "02_База-знаний/Сущности/lic1c.md";
        let decomposed: String = composed.nfd().collect();
        let disk_path = PathBuf::from(&decomposed);
        std::fs::create_dir_all(dir.path().join(disk_path.parent().unwrap())).unwrap();
        std::fs::write(dir.path().join(&disk_path), "# Old\n").unwrap();

        let vault = Vault::open(&test_config(dir.path())).await.unwrap();
        let before = vault.vault_stats().unwrap().total_notes;

        vault
            .write_note(Path::new(composed), "# New\nunique-unicode-write\n")
            .await
            .unwrap();
        assert_eq!(vault.vault_stats().unwrap().total_notes, before);
        assert_eq!(
            vault
                .search_text("unique-unicode-write", 40)
                .await
                .unwrap()
                .first()
                .map(|result| result.path.clone()),
            Some(disk_path.clone())
        );

        let moved = vault
            .move_note(Path::new(composed), Path::new("Moved/lic1c.md"))
            .await
            .unwrap();
        assert_eq!(moved, PathBuf::from("Moved/lic1c.md"));
        assert!(vault.get_note_metadata(Path::new(composed)).await.is_err());
        assert!(vault.get_note_metadata(&moved).await.is_ok());

        vault.delete_note(&moved).await.unwrap();
        assert!(vault.get_note_metadata(&moved).await.is_err());
    }

    #[tokio::test]
    async fn vault_patch_note() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(
                Path::new("patched.md"),
                "# Section\nOriginal content\n# Other\nKeep this\n",
            )
            .await
            .unwrap();

        let request = PatchRequest {
            operation: PatchOperation::Replace,
            target_type: PatchTargetType::Heading,
            target: "Section".into(),
            content: "Replaced content\n".into(),
        };
        vault
            .patch_note(Path::new("patched.md"), &request)
            .await
            .unwrap();

        let content = vault.read_note(Path::new("patched.md")).await.unwrap();
        assert!(content.contains("Replaced content"));
        assert!(content.contains("# Other"));
        assert!(content.contains("Keep this"));
    }

    #[tokio::test]
    async fn vault_frontmatter_operations() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("meta.md"), "# Note\nBody text\n")
            .await
            .unwrap();

        vault
            .set_frontmatter_field(
                Path::new("meta.md"),
                "status",
                serde_json::Value::String("draft".into()),
            )
            .await
            .unwrap();
        vault
            .set_frontmatter_field(
                Path::new("meta.md"),
                "priority",
                serde_json::Value::Number(1.into()),
            )
            .await
            .unwrap();

        let fm = vault.get_frontmatter(Path::new("meta.md")).await.unwrap();
        assert!(fm.is_some());
        let obj = fm.unwrap();
        assert_eq!(obj["status"], "draft");
        assert_eq!(obj["priority"], 1);

        vault
            .remove_frontmatter_field(Path::new("meta.md"), "status")
            .await
            .unwrap();

        let fm = vault.get_frontmatter(Path::new("meta.md")).await.unwrap();
        let obj = fm.unwrap();
        assert!(obj.get("status").is_none());
        assert_eq!(obj["priority"], 1);
    }

    #[tokio::test]
    async fn vault_search_text() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(
                Path::new("searchable.md"),
                "# Rust\nRust is a systems language.\n",
            )
            .await
            .unwrap();
        vault
            .write_note(Path::new("other.md"), "# Python\nPython is dynamic.\n")
            .await
            .unwrap();

        let results = vault.search_text("Rust", 40).await.unwrap();
        assert!(!results.is_empty());
        assert!(results.iter().any(|r| r.path == Path::new("searchable.md")));
        assert!(!results.iter().any(|r| r.path == Path::new("other.md")));
    }

    #[tokio::test]
    async fn vault_document_map() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(
                Path::new("mapped.md"),
                "---\ntags: [rust]\n---\n# Heading\n## Sub\nText ^block1\n",
            )
            .await
            .unwrap();

        let map = vault
            .get_document_map(Path::new("mapped.md"))
            .await
            .unwrap();
        assert!(map.headings.iter().any(|h| h.contains("Heading")));
        assert!(map.headings.iter().any(|h| h.contains("Sub")));
        assert!(map.block_refs.contains(&"block1".to_string()));
        assert!(map.frontmatter_fields.contains(&"tags".to_string()));
    }

    #[tokio::test]
    async fn vault_tags_and_backlinks() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("a.md"), "---\ntags: [project]\n---\n# A\n[[b]]\n")
            .await
            .unwrap();
        vault
            .write_note(Path::new("b.md"), "---\ntags: [project]\n---\n# B\n")
            .await
            .unwrap();

        let tagged = vault.search_by_tag("project").unwrap();
        assert_eq!(tagged.len(), 2);

        let links = vault.outgoing_links(Path::new("a.md")).await.unwrap();
        assert!(links.iter().any(|l| l.target == "b"));

        let bl = vault.backlinks(Path::new("b.md")).await.unwrap();
        assert!(bl.iter().any(|m| m.path == Path::new("a.md")));
    }

    #[tokio::test]
    async fn vault_stats() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("one.md"), "# One")
            .await
            .unwrap();
        vault
            .write_note(Path::new("two.md"), "# Two")
            .await
            .unwrap();

        let stats = vault.vault_stats().unwrap();
        assert_eq!(stats.total_notes, 2);
    }

    #[tokio::test]
    async fn vault_create_note_basic() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .create_note(Path::new("new.md"), "# New\n", None)
            .await
            .unwrap();
        let content = vault.read_note(Path::new("new.md")).await.unwrap();
        assert_eq!(content, "# New\n");
    }

    #[tokio::test]
    async fn vault_create_note_with_frontmatter() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let fm = serde_json::json!({"tags": ["test"], "draft": true});
        vault
            .create_note(Path::new("fm.md"), "Body\n", Some(&fm))
            .await
            .unwrap();
        let content = vault.read_note(Path::new("fm.md")).await.unwrap();
        assert!(content.starts_with("---\n"));
        assert!(content.contains("Body\n"));
    }

    #[tokio::test]
    async fn vault_create_note_inserts_properties_after_one_leading_signature() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();
        let fields = serde_json::json!({"key": "val"});
        let empty = serde_json::json!({});
        let text = "\u{feff}# Title\n";
        for (name, input, data, expected) in [
            (
                "signed.md",
                text,
                Some(&fields),
                "\u{feff}---\nkey: val\n---\n# Title\n",
            ),
            ("empty.md", text, Some(&empty), text),
            ("raw.md", text, None, text),
            (
                "double.md",
                "\u{feff}\u{feff}text",
                Some(&fields),
                "\u{feff}---\nkey: val\n---\n\u{feff}text",
            ),
        ] {
            let path = Path::new(name);
            vault.create_note(path, input, data).await.unwrap();
            assert_eq!(vault.read_note(path).await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn vault_create_note_rejects_non_object_frontmatter_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        for (path, frontmatter, actual) in [
            ("array.md", serde_json::json!(["rust", "mcp"]), "array"),
            ("string.md", serde_json::json!("{\"draft\":true}"), "string"),
            ("null.md", serde_json::Value::Null, "null"),
        ] {
            let err = vault
                .create_note(Path::new(path), "body", Some(&frontmatter))
                .await
                .unwrap_err();
            assert!(
                matches!(
                    &err,
                    VaultError::InvalidFrontmatter {
                        path: error_path,
                        actual: error_actual
                    } if error_path == Path::new(path) && *error_actual == actual
                ),
                "unexpected error for '{path}': {err:?}"
            );
            assert!(!dir.path().join(path).exists());

            let error_data: rmcp::ErrorData = err.into();
            assert_eq!(error_data.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        }
    }

    #[tokio::test]
    async fn vault_create_note_fails_if_exists() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .create_note(Path::new("dup.md"), "", None)
            .await
            .unwrap();
        let err = vault
            .create_note(Path::new("dup.md"), "new", None)
            .await
            .unwrap_err();
        assert!(matches!(err, VaultError::AlreadyExists(_)));
    }

    #[tokio::test]
    async fn vault_prepend_after_frontmatter() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("pre.md"), "---\ntags: [a]\n---\nExisting body\n")
            .await
            .unwrap();
        vault
            .prepend_note(Path::new("pre.md"), "Prepended\n")
            .await
            .unwrap();
        let content = vault.read_note(Path::new("pre.md")).await.unwrap();

        assert!(content.starts_with("---\n"));
        let prepended_pos = content.find("Prepended\n").unwrap();
        let existing_pos = content.find("Existing body\n").unwrap();
        assert!(prepended_pos < existing_pos);
    }

    #[tokio::test]
    async fn vault_prepend_no_frontmatter() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("nofm.md"), "Existing\n")
            .await
            .unwrap();
        vault
            .prepend_note(Path::new("nofm.md"), "Prepended\n")
            .await
            .unwrap();
        let content = vault.read_note(Path::new("nofm.md")).await.unwrap();
        assert_eq!(content, "Prepended\nExisting\n");
    }

    #[test]
    fn vault_is_send_sync_clone() {
        fn assert_send_sync_clone<T: Send + Sync + Clone>() {}
        assert_send_sync_clone::<Vault>();
    }

    #[tokio::test]
    async fn vault_open_with_tantivy() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());

        std::fs::write(
            dir.path().join("note.md"),
            "# Rust\nRust is a systems language.\n",
        )
        .unwrap();

        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();
        assert!(vault.tantivy().is_some());
    }

    #[tokio::test]
    async fn vault_tantivy_syncs_on_write() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();

        vault
            .write_note(
                Path::new("alpha.md"),
                "# Alpha\nUnique content about zebras.\n",
            )
            .await
            .unwrap();

        let tv = vault.tantivy().unwrap();
        let results = tv.search("zebras", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, PathBuf::from("alpha.md"));
    }

    #[tokio::test]
    async fn vault_tantivy_syncs_on_delete() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("del.md"), "# Deletable\nEphemeral content.\n")
            .await
            .unwrap();
        assert_eq!(
            vault
                .tantivy()
                .unwrap()
                .search("ephemeral", 10)
                .unwrap()
                .len(),
            1
        );

        vault.delete_note(Path::new("del.md")).await.unwrap();
        assert!(
            vault
                .tantivy()
                .unwrap()
                .search("ephemeral", 10)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn vault_tantivy_syncs_on_move() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("src.md"), "# Source\nMovable content.\n")
            .await
            .unwrap();
        vault
            .move_note(Path::new("src.md"), Path::new("dest.md"))
            .await
            .unwrap();

        let tv = vault.tantivy().unwrap();
        let results = tv.search("movable", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, PathBuf::from("dest.md"));
    }

    #[tokio::test]
    async fn vault_tantivy_syncs_on_create() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();

        let fm = serde_json::json!({"tags": ["science"]});
        vault
            .create_note(
                Path::new("created.md"),
                "# Created\nBioluminescence in deep sea creatures.\n",
                Some(&fm),
            )
            .await
            .unwrap();

        let tv = vault.tantivy().unwrap();
        let results = tv.search("bioluminescence", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, PathBuf::from("created.md"));
    }

    #[tokio::test]
    async fn vault_search_text_tantivy_returns_scores() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();

        vault
            .write_note(
                Path::new("a.md"),
                "# Quantum\nQuantum computing is fascinating.\n",
            )
            .await
            .unwrap();
        vault
            .write_note(Path::new("b.md"), "# Other\nNothing related.\n")
            .await
            .unwrap();

        let results = vault.search_text("quantum", 40).await.unwrap();
        assert!(!results.is_empty());
        assert!(results[0].score.is_some());
        assert!(results[0].score.unwrap() > 0.0);
        assert_eq!(results[0].path, PathBuf::from("a.md"));
    }

    #[tokio::test]
    async fn vault_search_text_with_options_fuzzy() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();

        vault
            .write_note(Path::new("target.md"), "# Algorithm\nSorting algorithms.\n")
            .await
            .unwrap();

        // "algorihm" is a typo for "algorithm"
        let results = vault
            .search_text_with_options("algorihm", 40, 10, true, None)
            .await
            .unwrap();
        assert!(
            results.iter().any(|r| r.path == Path::new("target.md")),
            "fuzzy search should find 'algorithm' from typo 'algorihm'"
        );
    }

    #[tokio::test]
    async fn vault_search_text_with_options_field_filter() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();

        vault
            .write_note(
                Path::new("headingmatch.md"),
                "# Something Else\n## Cryptography Section\nBasic text.\n",
            )
            .await
            .unwrap();

        let heading_only = vault
            .search_text_with_options(
                "cryptography",
                40,
                10,
                false,
                Some(&[SearchField::Headings]),
            )
            .await
            .unwrap();
        assert!(
            heading_only
                .iter()
                .any(|r| r.path == Path::new("headingmatch.md"))
        );
    }

    #[tokio::test]
    async fn vault_search_text_tantivy_zero_context() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();

        vault
            .write_note(
                Path::new("ctx.md"),
                "# Context Test\nSearchable unique phrase here.\n",
            )
            .await
            .unwrap();

        let results = vault.search_text("searchable", 0).await.unwrap();
        assert!(!results.is_empty());
        assert!(results[0].score.is_some());
        assert!(
            results[0].matches.is_empty(),
            "context_length=0 should produce no match snippets"
        );
    }

    #[tokio::test]
    async fn vault_search_text_with_options_fallback_without_tantivy() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        vault
            .write_note(
                Path::new("fallback.md"),
                "# Fallback\nFallback search content.\n",
            )
            .await
            .unwrap();

        let results = vault
            .search_text_with_options("fallback", 40, 10, true, None)
            .await
            .unwrap();
        assert!(
            results.iter().any(|r| r.path == Path::new("fallback.md")),
            "should still find results via regex fallback when tantivy is disabled"
        );
        assert!(
            results[0].score.is_none(),
            "regex fallback should not populate BM25 scores"
        );
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn deferred_embeddings_reconcile_final_mutations_and_watcher_events() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".obsidian")).unwrap();
        std::fs::write(dir.path().join("edit.md"), "OUTDATED_MARKER").unwrap();
        std::fs::write(dir.path().join("delete.md"), "DELETED_MARKER").unwrap();
        let mut config = embedding_config(dir.path());
        config.watch = true;
        config.exclude_patterns = vec!["Hidden/".into()];
        let model = Arc::new(TestEmbedder::new());
        let loader_model = Arc::clone(&model);
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let loader_polls = Arc::clone(&polls);
        let loader: EmbeddingLoaderFuture = Box::pin(async move {
            loader_polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(loader_model as Arc<dyn embeddings::Embedder>)
        });
        let vault = Vault::open_inner(&config, Some(loader), false, None)
            .await
            .unwrap();
        let submitter = vault.inner.embedding_runtime.get().unwrap().downgrade();
        vault
            .write_note(Path::new("edit.md"), "FINAL_EDIT_MARKER")
            .await
            .unwrap();
        vault.delete_note(Path::new("delete.md")).await.unwrap();
        vault
            .create_note(Path::new("created.md"), "FINAL_MOVED_MARKER", None)
            .await
            .unwrap();
        vault
            .move_note(Path::new("created.md"), Path::new("moved.md"))
            .await
            .unwrap();
        vault
            .write_note(Path::new("Hidden/secret.md"), "EXCLUDED_MARKER")
            .await
            .unwrap();
        std::fs::write(dir.path().join("external.md"), "FINAL_EXTERNAL_MARKER").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while vault
                .get_note_metadata(Path::new("external.md"))
                .await
                .is_err()
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!vault.embeddings_active());
        assert!(model.inputs.lock().unwrap().is_empty());
        assert!(vault.clone().activate_embeddings());
        assert!(!vault.activate_embeddings());
        // A previously captured watcher handle still reaches the activated coordinator.
        submitter.submit_upsert(Path::new("edit.md"));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !vault
                .embedding_status()
                .is_some_and(|status| status.phase == embedding_runtime::EmbeddingPhase::Ready)
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(vault.embeddings_active());
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let inputs = model.inputs.lock().unwrap();
        assert_eq!(
            inputs.len(),
            3,
            "only final visible notes require embedding: {inputs:?}"
        );
        for marker in [
            "FINAL_EDIT_MARKER",
            "FINAL_MOVED_MARKER",
            "FINAL_EXTERNAL_MARKER",
        ] {
            assert!(
                inputs.iter().any(|text| text.contains(marker)),
                "missing {marker}: {inputs:?}"
            );
        }
        for marker in ["OUTDATED_MARKER", "DELETED_MARKER", "EXCLUDED_MARKER"] {
            assert!(
                !inputs.iter().any(|text| text.contains(marker)),
                "unexpected {marker}: {inputs:?}"
            );
        }
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn vault_open_and_core_search_return_while_embedding_loader_is_blocked() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let config = embedding_config(dir.path());

        let vault = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            Vault::open_with_embedding_loader(&config, Some(blocked_embedding_loader())),
        )
        .await
        .expect("Vault::open must not wait for the embedding loader")
        .unwrap();

        assert!(vault.search_text("anything", 20).await.unwrap().is_empty());
        let error = vault.search_semantic("anything", 5).unwrap_err();
        assert!(
            matches!(error, VaultError::Embedding(ref message) if message.contains("not ready") && message.contains("warming up")),
            "semantic search should report a warming runtime: {error}"
        );
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn vault_mutations_submit_only_the_latest_embedding_intent() {
        use embedding_runtime::PendingKind;

        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let mut config = embedding_config(dir.path());
        config.exclude_patterns = vec!["Excluded/".into()];
        let vault = Vault::open_with_embedding_loader(&config, Some(blocked_embedding_loader()))
            .await
            .unwrap();
        let runtime = vault.inner.embedding_runtime.get().unwrap();
        let path = Path::new("intent.md");

        vault
            .create_note(path, "# Intent\nBody\n", None)
            .await
            .unwrap();
        assert_eq!(runtime.pending_kind(path), Some(PendingKind::Upsert));

        vault.append_note(path, "Appended\n").await.unwrap();
        assert_eq!(runtime.pending_kind(path), Some(PendingKind::Upsert));

        vault.prepend_note(path, "Prepended\n").await.unwrap();
        assert_eq!(runtime.pending_kind(path), Some(PendingKind::Upsert));

        vault
            .write_note(path, "# Intent\nReplacement\n")
            .await
            .unwrap();
        assert_eq!(runtime.pending_kind(path), Some(PendingKind::Upsert));

        vault
            .set_frontmatter_field(path, "state", serde_json::json!("active"))
            .await
            .unwrap();
        assert_eq!(runtime.pending_kind(path), Some(PendingKind::Upsert));

        vault.remove_frontmatter_field(path, "state").await.unwrap();
        assert_eq!(runtime.pending_kind(path), Some(PendingKind::Upsert));

        vault
            .patch_note(
                path,
                &PatchRequest {
                    operation: PatchOperation::Replace,
                    target_type: PatchTargetType::Heading,
                    target: "Intent".into(),
                    content: "Patched\n".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(runtime.pending_kind(path), Some(PendingKind::Upsert));

        vault.delete_note(path).await.unwrap();
        assert_eq!(runtime.pending_kind(path), Some(PendingKind::Remove));

        let excluded_path = Path::new("Excluded/hidden.md");
        vault.write_note(excluded_path, "# Hidden\n").await.unwrap();
        assert_eq!(runtime.pending_kind(excluded_path), None);
        let attachment = Path::new("plain.txt");
        vault.write_note(attachment, "attachment").await.unwrap();
        assert_eq!(runtime.pending_kind(attachment), None);

        let old_path = Path::new("old.md");
        let new_path = Path::new("nested/new.md");
        vault.write_note(old_path, "# Move\n").await.unwrap();
        vault.move_note(old_path, new_path).await.unwrap();
        assert_eq!(runtime.pending_kind(old_path), Some(PendingKind::Remove));
        assert_eq!(runtime.pending_kind(new_path), Some(PendingKind::Upsert));

        let now_excluded = Path::new("Excluded/moved.md");
        vault.move_note(new_path, now_excluded).await.unwrap();
        assert_eq!(runtime.pending_kind(new_path), Some(PendingKind::Remove));
        assert_eq!(runtime.pending_kind(now_excluded), None);

        let composed = Path::new("Café.md");
        let renamed = Path::new("Cafe\u{301}.md");
        vault.write_note(composed, "# Update\n").await.unwrap();
        std::fs::rename(dir.path().join(composed), dir.path().join(renamed)).unwrap();
        vault.append_note(renamed, "edited").await.unwrap();
        assert_eq!(runtime.pending_kind(composed), Some(PendingKind::Remove));
        assert_eq!(runtime.pending_kind(renamed), Some(PendingKind::Upsert));
    }

    #[cfg(has_embeddings)]
    async fn private_search_vault(
        root: &Path,
        notes: &[(&str, &str)],
        extra_hidden: usize,
    ) -> (Vault, Vault) {
        let allowed = "slack-t1-dm-zzz";
        let denied = "slack-t1-dm-aaa";
        let write = |scope: &str, user: &str, name: &str, body: &str| {
            let folder = root.join(format!("Organize/Work/{scope}"));
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                folder.join(name),
                format!("---\nmemory_schema: slack-code/1\nsensitivity: normal\ntenant_id: tenant\nstar_label: star\nworkspace_id: T1\naudience_kind: dm\naudience_id: {user}\n---\n{body}\n"),
            )
            .unwrap();
        };
        for &(name, body) in notes {
            write(allowed, "U1", name, body);
        }
        write(denied, "U2", "decision.md", "# Launch\nlaunch schedule");
        for n in 0..extra_hidden {
            write(
                denied,
                "U2",
                &format!("other-{n}.md"),
                &"violet ".repeat(120),
            );
        }
        let model = Arc::new(TestEmbedder::new());
        let loader: EmbeddingLoaderFuture =
            Box::pin(async move { Ok(model as Arc<dyn embeddings::Embedder>) });
        let mut config = embedding_config(root);
        config.tantivy = true;
        let vault = Vault::open_with_embedding_loader(&config, Some(loader))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !vault
                .embedding_status()
                .is_some_and(|status| status.queryable && status.pending_notes == 0)
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let scoped = vault
            .with_read_scope(private_scope(allowed, &format!("Organize/Work/{allowed}")))
            .unwrap();
        (vault, scoped)
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn private_hybrid_scores_ignore_other_audiences() {
        let notes = [
            ("first.md", "violet"),
            ("second.md", "violet violet"),
            ("third.md", "violet violet violet"),
        ];
        let base = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let (_, baseline) = private_search_vault(base.path(), &notes, 0).await;
        let (_, expanded) = private_search_vault(other.path(), &notes, 12).await;
        let scores = baseline.search_hybrid("violet", 3, 3, 0.5).unwrap();
        assert_eq!(scores.len(), 3);
        // The middle match is sensitive to corpus statistics after min-max scaling.
        assert!(scores[0].1 > scores[1].1 && scores[1].1 > scores[2].1);
        assert_eq!(expanded.search_hybrid("violet", 3, 3, 0.5).unwrap(), scores);
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn audience_scope_filters_semantic_and_hybrid_candidates_before_top_k() {
        let directory = tempfile::tempdir().unwrap();
        let (vault, scoped) = private_search_vault(
            directory.path(),
            &[("decision.md", "# Launch\nlaunch schedule")],
            0,
        )
        .await;
        let expected = PathBuf::from("Organize/Work/slack-t1-dm-zzz/decision.md");
        assert_eq!(
            vault.search_semantic("launch", 1).unwrap()[0].0,
            PathBuf::from("Organize/Work/slack-t1-dm-aaa/decision.md")
        );
        assert_eq!(scoped.search_semantic("launch", 1).unwrap()[0].0, expected);
        assert_eq!(
            scoped.search_hybrid("launch", 1, 1, 0.25).unwrap()[0].0,
            expected
        );
        assert!(scoped.write_note(&expected, "overwrite").await.is_err());
        let assert_coverage = |vectors| {
            let expected = Some(crate::models::SemanticCoverage {
                total_notes: 1,
                vector_notes: vectors,
            });
            assert_eq!(
                scoped.search_semantic_ranked("launch", 1).unwrap().coverage,
                expected
            );
            assert_eq!(
                scoped
                    .search_hybrid_ranked("launch", 1, 1, 0.25)
                    .unwrap()
                    .coverage,
                expected
            );
        };
        assert_coverage(1);

        // A cached vector must not become evidence for a replacement source revision.
        let replacement = scoped
            .read_note(&expected)
            .await
            .unwrap()
            .replace("schedule", "replacement");
        std::fs::write(directory.path().join(&expected), replacement).unwrap();
        assert_coverage(0);
        assert!(scoped.search_semantic("launch", 1).unwrap().is_empty());
        assert!(
            scoped
                .search_hybrid("launch", 1, 1, 0.25)
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn private_ranked_context_requires_the_admitted_file_and_revision() {
        let directory = tempfile::tempdir().unwrap();
        let (_vault, scoped) = private_search_vault(
            directory.path(),
            &[("decision.md", "# Launch\nlaunch schedule")],
            0,
        )
        .await;
        let expected = PathBuf::from("Organize/Work/slack-t1-dm-zzz/decision.md");
        let raw = scoped.read_note(&expected).await.unwrap();
        let native = directory.path().join(&expected);
        let revision = source::source_revision(&raw);
        let hits = scoped.search_semantic_ranked("launch", 1).unwrap().results;
        // Change just the observation obtained for rendering. Checks outside
        // that window see the original admitted source both times.
        for replacement in [
            raw.replace("audience_id: U1", "audience_id: U2"),
            raw.replace("schedule", "updated"),
        ] {
            scoped
                .check_result_revision(&expected, &revision)
                .await
                .unwrap();
            std::fs::write(&native, replacement).unwrap();
            for full in [false, true] {
                assert!(matches!(
                    semantic_results::render_many_authorized(&scoped, hits.clone(), "launch", full).await,
                    Err(VaultError::NoteNotFound(path)) if path == expected
                ));
            }
            std::fs::write(&native, &raw).unwrap();
            scoped
                .check_result_revision(&expected, &revision)
                .await
                .unwrap();
        }
        let current =
            semantic_results::render_many_authorized(&scoped, hits.clone(), "launch", true)
                .await
                .unwrap();
        assert_eq!(current[0].content.as_deref(), Some(raw.as_str()));
        #[cfg(unix)]
        {
            let moved = native.with_file_name("moved.md");
            std::fs::rename(&native, &moved).unwrap();
            std::os::unix::fs::symlink(&moved, &native).unwrap();
            assert_eq!(scoped.read_note(&expected).await.unwrap(), raw);
            assert!(
                scoped
                    .check_result_revision(&expected, &revision)
                    .await
                    .is_err()
            );
            assert!(
                semantic_results::render_many_authorized(&scoped, hits, "launch", false)
                    .await
                    .is_err()
            );
            std::fs::remove_file(&native).unwrap();
            std::fs::rename(moved, &native).unwrap();
        }
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn local_semantic_search_filters_paths_removed_from_primary_index() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let path = PathBuf::from("stale.md");
        std::fs::write(dir.path().join(&path), "# Stale\nBody\n").unwrap();

        let model = Arc::new(TestEmbedder::new());
        let mut store = embeddings::EmbeddingStore::new_with_identity(model.identity.clone());
        store
            .insert_hashed(path.clone(), [7; 32], vec![1.0, 0.0])
            .unwrap();
        store.set_first_pass_complete(true);
        let cache_path = dir
            .path()
            .join(".obsidian-mcp")
            .join("embeddings/scopes")
            .join(ExcludeSet::default().scope_id(&dir.path().canonicalize().unwrap()))
            .join("embeddings.bin");
        std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        store.save(&cache_path).unwrap();

        let loader: EmbeddingLoaderFuture =
            Box::pin(async move { Ok(model as Arc<dyn embeddings::Embedder>) });
        let config = embedding_config(dir.path());
        let vault = Vault::open_with_embedding_loader(&config, Some(loader))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !vault.has_embeddings() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("compatible cache should become queryable");

        vault.write_index().remove_file(&path);

        assert!(vault.search_semantic("stale", 5).unwrap().is_empty());
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn semantic_facade_keeps_captured_revision_while_query_inference_blocks() {
        use std::sync::mpsc;
        use std::time::Duration;

        struct BlockingQueryEmbedder {
            inner: TestEmbedder,
            entered: mpsc::SyncSender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }

        impl embeddings::Embedder for BlockingQueryEmbedder {
            fn input_policy(&self) -> &embedding_input::EmbeddingInputPolicy {
                embeddings::Embedder::input_policy(&self.inner)
            }

            fn count_tokens(&self, text: &str) -> VaultResult<usize> {
                embeddings::Embedder::count_tokens(&self.inner, text)
            }

            fn request_limits(&self) -> embedding_input::EmbeddingRequestLimits {
                embeddings::Embedder::request_limits(&self.inner)
            }

            fn dimension(&self) -> usize {
                embeddings::Embedder::dimension(&self.inner)
            }

            fn space_identity(&self) -> &embeddings::EmbeddingSpaceIdentity {
                embeddings::Embedder::space_identity(&self.inner)
            }

            fn embed_batch(&self, texts: &[&str]) -> VaultResult<Vec<Vec<f32>>> {
                if texts.len() == 1 && texts[0] == "REVISION_BOUND_QUERY" {
                    self.entered.send(()).unwrap();
                    self.release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
                embeddings::Embedder::embed_batch(&self.inner, texts)
            }
        }

        struct ReleaseOnDrop(Option<mpsc::Sender<()>>);

        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                if let Some(sender) = self.0.take() {
                    let _ = sender.send(());
                }
            }
        }

        async fn wait_for_revision(vault: &Vault, expected: &str) {
            let runtime = vault.inner.embedding_runtime.get().unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Ok(snapshot) = runtime.query_snapshot()
                        && snapshot
                            .capture_entries(vec!["policy.md".into()])
                            .get(Path::new("policy.md").as_os_str())
                            .is_some_and(|entry| entry.source_revision == expected)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("complete note generation should commit while query inference is held");
        }

        let directory = tempfile::tempdir().unwrap();
        create_test_vault(directory.path());
        let old_source = "# Policy\nRetain the original source.\n";
        let new_source =
            "---\ntags: [updated]\n---\n# Replacement\nDifferent source and offsets.\n";
        let old_revision = source::source_revision(old_source);
        let new_revision = source::source_revision(new_source);
        std::fs::write(directory.path().join("policy.md"), old_source).unwrap();
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::channel();
        let release_guard = ReleaseOnDrop(Some(release_tx));
        let model = Arc::new(BlockingQueryEmbedder {
            inner: TestEmbedder::new(),
            entered: entered_tx,
            release: Mutex::new(release_rx),
        });
        let loader: EmbeddingLoaderFuture =
            Box::pin(async move { Ok(model as Arc<dyn embeddings::Embedder>) });
        let vault =
            Vault::open_with_embedding_loader(&embedding_config(directory.path()), Some(loader))
                .await
                .unwrap();
        wait_for_revision(&vault, &old_revision).await;

        let searching_vault = vault.clone();
        let query = tokio::task::spawn_blocking(move || {
            searching_vault.search_semantic_ranked("REVISION_BOUND_QUERY", 1)
        });
        tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(3)))
            .await
            .unwrap()
            .expect("query should reach the held provider after capturing source entries");

        vault
            .write_note(Path::new("policy.md"), new_source)
            .await
            .unwrap();
        wait_for_revision(&vault, &new_revision).await;
        vault
            .write_note(Path::new("new.md"), "A second note")
            .await
            .unwrap();
        drop(release_guard);
        let page = query.await.unwrap().unwrap();
        assert_eq!(
            page.coverage,
            Some(crate::models::SemanticCoverage {
                total_notes: 1,
                vector_notes: 1
            })
        );
        let mut hits = page.results;
        assert_eq!(hits.len(), 1);
        let hit = hits.remove(0);
        assert_eq!(hit.source_revision(), old_revision);
        let evidence = hit.evidence();
        assert_eq!(evidence.scope, crate::models::EvidenceScope::Note);
        assert_eq!(
            evidence.range,
            crate::models::SourceRange {
                start_byte: 0,
                end_byte: old_source.len(),
            }
        );

        let rendered = semantic_results::render(vault.root(), hit, "REVISION_BOUND_QUERY", false);
        assert_eq!(rendered.source_revision, old_revision);
        assert_eq!(rendered.source_status, crate::models::SourceStatus::Changed);
        let error = rendered.context_error.unwrap();
        assert_eq!(error.code, "source_changed");
        assert_eq!(
            error.current_revision.as_deref(),
            Some(new_revision.as_str())
        );
        assert!(rendered.snippet.is_none());
        assert!(rendered.content.is_none());
        assert!(rendered.preview.is_none());
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn graceful_degradation_captures_embedding_load_error() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());

        let config = Config {
            vault_path: dir.path().to_path_buf(),
            watch: false,
            log_level: "error".into(),
            transport: crate::config::Transport::Stdio,
            http_host: crate::config::DEFAULT_HTTP_HOST,
            http_port: crate::config::DEFAULT_HTTP_PORT,
            tantivy: false,
            embeddings: true,
            embeddings_model: "nonexistent-model-that-will-fail".into(),
            hybrid_alpha: 0.25,
            embedding_provider: Some(crate::config::EmbeddingProvider::Local),
            tool_filter: crate::config::ToolFilter::Full,
            mcp_data_dir: None,
            exclude_patterns: vec![],
        };

        let vault = Vault::open(&config)
            .await
            .expect("vault should open despite embedding failure");
        assert!(
            !vault.has_embeddings(),
            "embeddings should not be available after load failure"
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while vault.embedding_load_error().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background model load should report its failure");
        let err = vault.embedding_load_error().unwrap();
        assert!(!err.is_empty(), "error message should be descriptive");
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn disabled_embeddings_do_not_relocate_legacy_cache() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());

        let legacy_dir = dir.path().join(".obsidian").join("obsidian-mcp");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_path = legacy_dir.join("embeddings.bin");
        let test_bytes: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF, 1, 2, 3, 4];
        std::fs::write(&legacy_path, &test_bytes).unwrap();

        let _vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let new_path = dir
            .path()
            .join(".obsidian-mcp")
            .join("embeddings")
            .join("embeddings.bin");
        assert!(
            !new_path.exists(),
            "disabled embeddings must not move caches"
        );
        assert!(
            legacy_path.exists(),
            "disabled embeddings must leave the legacy file untouched"
        );
        assert_eq!(std::fs::read(legacy_path).unwrap(), test_bytes);
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn legacy_embedding_cache_relocation_waits_for_background_loader() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());

        let legacy_dir = dir.path().join(".obsidian").join("obsidian-mcp");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(legacy_dir.join("embeddings.bin"), b"old-legacy-data").unwrap();

        let config = embedding_config(dir.path());
        let vault = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            Vault::open_with_embedding_loader(&config, Some(blocked_embedding_loader())),
        )
        .await
        .expect("vault open must not wait for cache relocation")
        .unwrap();

        assert!(
            !dir.path()
                .join(".obsidian-mcp")
                .join("embeddings")
                .join("embeddings.bin")
                .exists(),
            "cache relocation must stay behind the blocked background loader"
        );
        drop(vault);
    }

    #[cfg(has_embeddings)]
    #[tokio::test]
    async fn no_legacy_cache_no_migration_error() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());

        let vault = Vault::open(&test_config(dir.path())).await;
        assert!(vault.is_ok(), "vault should open without legacy cache");

        let new_cache = dir
            .path()
            .join(".obsidian-mcp")
            .join("embeddings")
            .join("embeddings.bin");
        assert!(
            !new_cache.exists(),
            "no cache file should be created when no legacy exists"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replacement_at_an_unlinked_source_survives_direct_reconciliation() {
        let directory = tempfile::tempdir().unwrap();
        let vault = Vault::open(&crate::test_helpers::tantivy_config(directory.path()))
            .await
            .unwrap();
        let source = Path::new("source.md");
        let on_disk = directory.path().join(source);
        for moving in [false, true] {
            vault.write_note(source, "departed").await.unwrap();
            // Hold the metadata lock until the filesystem operation has finished.
            // A watcher can then observe the replacement before the tool gets the lock.
            let operation = {
                let mut index = vault.write_index();
                let writer = vault.clone();
                let handle = tokio::runtime::Handle::current();
                let operation = std::thread::spawn(move || {
                    handle.block_on(async move {
                        if moving {
                            writer
                                .move_note(source, Path::new("moved.md"))
                                .await
                                .map(|_| ())
                        } else {
                            writer.delete_note(source).await
                        }
                    })
                });
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while on_disk.exists() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "source was never unlinked"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                std::fs::write(&on_disk, "#replacement presentagain").unwrap();
                assert!(
                    index
                        .refresh_file(
                            vault.inner.filesystem.as_ref().unwrap(),
                            source,
                            vault.exclude(),
                            vault.inner.tantivy.as_deref(),
                            #[cfg(has_embeddings)]
                            false,
                        )
                        .unwrap()
                );
                operation
            };
            operation.join().unwrap().unwrap();

            assert_eq!(
                vault.get_note_metadata(source).await.unwrap().tags,
                ["replacement"]
            );
            let hits = vault.search_text("presentagain", 0).await.unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].path, source);
            if moving {
                assert_eq!(
                    std::fs::read_to_string(directory.path().join("moved.md")).unwrap(),
                    "departed"
                );
            }
        }
    }

    #[tokio::test]
    async fn note_and_attachment_mutations_match_a_cold_vault() {
        async fn assert_matches_disk(live: &Vault, config: &Config) {
            let cold = Vault::open(config).await.unwrap();
            assert_eq!(
                serde_json::to_value(live.vault_stats().unwrap()).unwrap(),
                serde_json::to_value(cold.vault_stats().unwrap()).unwrap()
            );
            async fn projection(
                vault: &Vault,
            ) -> (
                Vec<(PathBuf, Vec<String>, Vec<PathBuf>)>,
                Vec<PathBuf>,
                Vec<PathBuf>,
            ) {
                let notes = {
                    let index = vault.read_index();
                    let mut notes: Vec<_> = index
                        .notes()
                        .iter()
                        .map(|(path, note)| {
                            let mut backlinks: Vec<_> = index
                                .backlinks_to(Path::new(path))
                                .iter()
                                .map(|n| n.path.clone())
                                .collect();
                            backlinks.sort();
                            (PathBuf::from(path), note.tags.clone(), backlinks)
                        })
                        .collect();
                    notes.sort();
                    notes
                };
                let mut lexical: Vec<_> = vault
                    .search_text("needle", 20)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|hit| hit.path)
                    .collect();
                lexical.sort();
                let mut literal: Vec<_> = vault
                    .search_regex("need.e", 20)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|hit| hit.path)
                    .collect();
                literal.sort();
                (notes, lexical, literal)
            }
            assert_eq!(projection(live).await, projection(&cold).await);
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut config = crate::test_helpers::tantivy_config(root);
        config.exclude_patterns = vec!["Archive/**".into()];
        std::fs::write(root.join("existing.bin"), [0xff, 0, 0x80]).unwrap();
        let live = Vault::open(&config).await.unwrap();
        live.create_note(Path::new("folder/anchor.md"), "#anchor needle", None)
            .await
            .unwrap();
        assert!(
            live.move_note(Path::new("folder"), Path::new("unused/subdir"))
                .await
                .is_err()
        );
        assert!(root.join("folder/anchor.md").is_file());
        assert!(!root.join("unused").exists());
        live.write_note(Path::new("item.txt"), "needle #tag [[anchor]]")
            .await
            .unwrap();
        assert!(live.get_note_metadata(Path::new("item.txt")).await.is_err());
        assert_matches_disk(&live, &config).await;
        live.append_note(Path::new("item.txt"), " more")
            .await
            .unwrap();
        assert_matches_disk(&live, &config).await;
        for (from, to) in [
            ("item.txt", "item.MD"),
            ("item.MD", "Archive/hidden.md"),
            ("Archive/hidden.md", "visible.md"),
            ("visible.md", "last.txt"),
            ("last.txt", ".private/last.txt"),
            (".private/last.txt", "last.txt"),
        ] {
            live.move_note(Path::new(from), Path::new(to))
                .await
                .unwrap();
            assert_matches_disk(&live, &config).await;
        }
        live.delete_note(Path::new("last.txt")).await.unwrap();
        live.delete_note(Path::new("existing.bin")).await.unwrap();
        assert_matches_disk(&live, &config).await;
    }

    fn test_config_with_exclusions(vault_root: &Path, patterns: Vec<String>) -> Config {
        Config {
            exclude_patterns: patterns,
            ..test_config(vault_root)
        }
    }

    #[tokio::test]
    async fn move_into_excluded_dir() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let config = test_config_with_exclusions(dir.path(), vec!["Archive/**".into()]);
        let vault = Vault::open(&config).await.unwrap();

        vault
            .write_note(Path::new("active.md"), "# Active")
            .await
            .unwrap();
        assert!(
            vault
                .get_note_metadata(Path::new("active.md"))
                .await
                .is_ok()
        );

        let new_path = vault
            .move_note(Path::new("active.md"), Path::new("Archive/archived.md"))
            .await
            .unwrap();
        assert_eq!(new_path, PathBuf::from("Archive/archived.md"));

        assert!(
            vault
                .get_note_metadata(Path::new("active.md"))
                .await
                .is_err()
        );
        assert!(
            vault
                .get_note_metadata(Path::new("Archive/archived.md"))
                .await
                .is_err()
        );
        assert_eq!(vault.vault_stats().unwrap().excluded_notes, 1);

        let content = vault
            .read_note(Path::new("Archive/archived.md"))
            .await
            .unwrap();
        assert_eq!(content, "# Active");
    }

    #[tokio::test]
    async fn move_out_of_excluded_dir() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        std::fs::create_dir_all(dir.path().join("Archive")).unwrap();
        std::fs::write(dir.path().join("Archive/hidden.md"), "# Hidden").unwrap();

        let config = test_config_with_exclusions(dir.path(), vec!["Archive/**".into()]);
        let vault = Vault::open(&config).await.unwrap();

        assert!(
            vault
                .get_note_metadata(Path::new("Archive/hidden.md"))
                .await
                .is_err()
        );

        let new_path = vault
            .move_note(Path::new("Archive/hidden.md"), Path::new("visible.md"))
            .await
            .unwrap();
        assert_eq!(new_path, PathBuf::from("visible.md"));

        assert!(
            vault
                .get_note_metadata(Path::new("visible.md"))
                .await
                .is_ok()
        );
        assert!(
            vault
                .get_note_metadata(Path::new("Archive/hidden.md"))
                .await
                .is_err()
        );
        assert_eq!(vault.vault_stats().unwrap().excluded_notes, 0);
    }

    #[tokio::test]
    async fn move_between_excluded_dirs() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        std::fs::create_dir_all(dir.path().join("Archive")).unwrap();
        std::fs::write(dir.path().join("Archive/old.md"), "# Old").unwrap();

        let config =
            test_config_with_exclusions(dir.path(), vec!["Archive/**".into(), "Trash/**".into()]);
        let vault = Vault::open(&config).await.unwrap();

        assert!(
            vault
                .get_note_metadata(Path::new("Archive/old.md"))
                .await
                .is_err()
        );

        let new_path = vault
            .move_note(Path::new("Archive/old.md"), Path::new("Trash/old.md"))
            .await
            .unwrap();
        assert_eq!(new_path, PathBuf::from("Trash/old.md"));

        assert!(
            vault
                .get_note_metadata(Path::new("Archive/old.md"))
                .await
                .is_err()
        );
        assert!(
            vault
                .get_note_metadata(Path::new("Trash/old.md"))
                .await
                .is_err()
        );

        let content = vault.read_note(Path::new("Trash/old.md")).await.unwrap();
        assert_eq!(content, "# Old");
    }

    #[tokio::test]
    async fn move_into_excluded_dir_with_tantivy() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let config = Config {
            tantivy: true,
            exclude_patterns: vec!["Archive/**".into()],
            ..test_config(dir.path())
        };
        let vault = Vault::open(&config).await.unwrap();

        vault
            .write_note(Path::new("indexed.md"), "# Indexed note with content")
            .await
            .unwrap();
        assert!(
            vault
                .get_note_metadata(Path::new("indexed.md"))
                .await
                .is_ok()
        );

        vault
            .move_note(Path::new("indexed.md"), Path::new("Archive/gone.md"))
            .await
            .unwrap();

        assert!(
            vault
                .get_note_metadata(Path::new("indexed.md"))
                .await
                .is_err()
        );
        assert!(
            vault
                .get_note_metadata(Path::new("Archive/gone.md"))
                .await
                .is_err()
        );

        let results = vault.search_text("Indexed note", 100).await.unwrap();
        assert!(
            results.is_empty(),
            "moved-to-excluded note should not appear in search"
        );
    }

    #[tokio::test]
    async fn write_note_to_excluded_path_does_not_index() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let config = test_config_with_exclusions(dir.path(), vec!["Archive/**".into()]);
        let vault = Vault::open(&config).await.unwrap();

        vault
            .write_note(Path::new("Archive/direct.md"), "# Direct excluded")
            .await
            .unwrap();

        assert!(
            vault
                .get_note_metadata(Path::new("Archive/direct.md"))
                .await
                .is_err()
        );
        assert_eq!(vault.vault_stats().unwrap().excluded_notes, 1);
        assert_eq!(
            vault
                .read_note(Path::new("Archive/direct.md"))
                .await
                .unwrap(),
            "# Direct excluded"
        );

        vault
            .delete_note(Path::new("Archive/direct.md"))
            .await
            .unwrap();
        assert_eq!(vault.vault_stats().unwrap().excluded_notes, 0);
    }

    #[tokio::test]
    async fn mcp_data_equal_to_mcp_home_uses_default_location() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let mcp_home = dir.path().join(".obsidian-mcp");
        let config = Config {
            mcp_data_dir: Some(mcp_home.clone()),
            ..test_config(dir.path())
        };

        let vault = Vault::open(&config).await.unwrap();

        assert_eq!(
            vault.mcp_home(),
            Some(vault.root().join(".obsidian-mcp").as_path())
        );
        assert_eq!(vault.mcp_data(), vault.mcp_home());
        assert!(
            !vault.mcp_home().unwrap().join("vaults").exists(),
            "default mcp home must not be namespaced under itself"
        );
    }

    #[tokio::test]
    async fn concurrent_transformations_preserve_every_successful_edit() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();
        vault
            .write_note(Path::new("shared.md"), &"body\n".repeat(20000))
            .await
            .unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|id| {
                let vault = vault.clone();
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    barrier.wait().await;
                    vault
                        .prepend_note(Path::new("shared.md"), &format!("marker-{id}\n"))
                        .await
                        .unwrap();
                    vault
                        .set_frontmatter_field(
                            Path::new("shared.md"),
                            &format!("key-{id}"),
                            id.into(),
                        )
                        .await
                        .unwrap();
                })
            })
            .collect();
        for worker in workers {
            worker.await.unwrap();
        }
        let content = vault.read_note(Path::new("shared.md")).await.unwrap();
        let fm = vault
            .get_frontmatter(Path::new("shared.md"))
            .await
            .unwrap()
            .unwrap();
        for id in 0..8 {
            assert!(content.contains(&format!("marker-{id}\n")));
            assert_eq!(fm[format!("key-{id}")], id);
        }
    }

    #[tokio::test]
    async fn invalid_yaml_write_preserves_file_and_all_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();
        let content = "---\ntags: [Work]\n---\nquokka\n";
        vault
            .write_note(Path::new("note.md"), content)
            .await
            .unwrap();
        let stats = vault.vault_stats().unwrap();
        assert!(
            vault
                .write_note(Path::new("note.md"), "---\ntags: [unclosed\n---\nchanged")
                .await
                .is_err()
        );
        assert_eq!(
            vault.read_note(Path::new("note.md")).await.unwrap(),
            content
        );
        assert_eq!(
            vault
                .get_note_metadata(Path::new("note.md"))
                .await
                .unwrap()
                .tags,
            vec!["Work"]
        );
        assert_eq!(vault.search_text("quokka", 0).await.unwrap().len(), 1);
        assert_eq!(vault.vault_stats().unwrap().total_notes, stats.total_notes);
    }

    #[tokio::test]
    async fn hidden_writes_and_moves_remain_outside_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();
        vault
            .write_note(Path::new(".secret/hidden.md"), "quokka")
            .await
            .unwrap();
        assert!(
            vault
                .get_note_metadata(Path::new(".secret/hidden.md"))
                .await
                .is_err()
        );
        vault
            .write_note(Path::new("visible.md"), "quokka")
            .await
            .unwrap();
        vault
            .move_note(Path::new("visible.md"), Path::new("notes/.hidden.md"))
            .await
            .unwrap();
        assert!(vault.search_text("quokka", 0).await.unwrap().is_empty());
        assert_eq!(vault.vault_stats().unwrap().total_notes, 0);
    }

    #[tokio::test]
    async fn tag_identity_is_case_insensitive_across_updates_and_search_fields() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(&tantivy_config(dir.path())).await.unwrap();
        vault
            .write_note(Path::new("a.md"), "---\ntags: [Work]\n---\n#WORK/Inbox")
            .await
            .unwrap();
        assert_eq!(vault.search_by_tag("work").unwrap().len(), 1);
        assert_eq!(vault.search_by_tag_prefix("wOrK").unwrap().len(), 1);
        assert_eq!(
            vault
                .search_text_with_options("WORK", 0, 10, false, Some(&[SearchField::Tags]))
                .await
                .unwrap()
                .len(),
            1
        );
        vault.write_note(Path::new("a.md"), "#work").await.unwrap();
        assert_eq!(vault.search_by_tag("WORK").unwrap().len(), 1);
        assert!(vault.search_by_tag("work/inbox").unwrap().is_empty());
        vault.delete_note(Path::new("a.md")).await.unwrap();
        assert!(vault.search_by_tag("work").unwrap().is_empty());
    }
}
