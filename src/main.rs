mod access_cli;
mod access_http;
mod access_startup;
mod http_process;
mod memory_http;

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use rmcp::ServiceExt;
use rmcp::transport::StreamableHttpServerConfig;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

use obsidian_mcp::client::semantic_daemon::{DaemonConnectPolicy, SemanticDaemonClient};
use obsidian_mcp::config::{
    Config, SemanticMode, SemanticRuntimeConfig, ToolFilter, Transport, parse_cli_args,
};
use obsidian_mcp::daemon::bootstrap::{BootstrapAttempt, BootstrapConfig, begin_daemon_bootstrap};
use obsidian_mcp::daemon::server::IpcEndpoint;
use obsidian_mcp::error::VaultError;
use obsidian_mcp::tools::{ObsidianMcp, PendingDaemonBootstrap, SemanticRuntime};
use obsidian_mcp::upgrade::BuildIdentity;
use obsidian_mcp::upgrade::orchestrator::{self, UpgradeOptions, UpgradeRunOutcome};
use obsidian_mcp::vault::Vault;

#[cfg(all(test, unix))]
mod test_daemon_rpc;

tokio::task_local! {
    static REQUEST_DISABLED_TOOLS: HashSet<String>;
}

const AUTO_WATCH_DISABLED: &str =
    "automatic semantic daemon startup is disabled when OBSIDIAN_WATCH is false";

struct Startup {
    config: Config,
    semantic_runtime_config: SemanticRuntimeConfig,
    access: Option<access_startup::ConfiguredAccess>,
    memory_authorizer: Option<memory_http::Authorizer>,
    http: Option<StreamableHttpServerConfig>,
}

/// Launchers and foreground servers validate the same settings before
/// replacing a listener or initializing any source indexes or inference.
fn load_startup(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> Result<Startup, Box<dyn std::error::Error>> {
    let (args, access_options) = access_startup::AccessOptions::parse(args)?;
    let cli = parse_cli_args(args.into_iter())?;
    let mut semantic_runtime_config = SemanticRuntimeConfig::load_from_env();
    let mut config = Config::load_for_mode(&cli, semantic_runtime_config.mode)?;
    let private_memory = std::env::var_os("OBSIDIAN_MEMORY_AUTHORIZER_URL").is_some()
        || std::env::var_os("OBSIDIAN_MEMORY_KEY_FILE").is_some();
    if private_memory && matches!(config.transport, Transport::Stdio) {
        return Err("private memory authorization requires HTTP transport".into());
    }
    if private_memory && config.sftp_location()?.is_some() {
        return Err("private memory authorization requires a local vault source".into());
    }
    let access = access_options.configure(&mut config, &mut semantic_runtime_config)?;
    if private_memory && semantic_runtime_config.mode != SemanticMode::Local {
        return Err("private memory authorization requires OBSIDIAN_SEMANTIC_MODE=local".into());
    }
    select_source_semantic_mode(&config, &mut semantic_runtime_config)?;
    // Managed startup passes a string to the child, so check the original
    // setting before it can be replaced by the passive configuration default.
    if semantic_runtime_config.daemon_endpoint_override.is_none()
        && (semantic_runtime_config.mode == SemanticMode::Daemon
            || (semantic_runtime_config.mode == SemanticMode::Auto && config.watch))
    {
        obsidian_mcp::config::daemon_model_from_env()?;
    }
    let memory_authorizer = memory_http::Authorizer::from_env()?;
    if memory_authorizer.is_some() && !config.http_host.is_loopback() {
        return Err("private memory HTTP reader must bind to loopback".into());
    }
    let http = match config.transport {
        Transport::Stdio => None,
        Transport::Http => Some(http_server_config(access.is_some())?),
    };
    Ok(Startup {
        config,
        semantic_runtime_config,
        access,
        memory_authorizer,
        http,
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Some(code) = handle_cli_flags().await {
        std::process::exit(code);
    }

    let Startup {
        config,
        semantic_runtime_config,
        access,
        memory_authorizer,
        http,
    } = load_startup(std::env::args_os().skip(1))?;

    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(&config.log_level))
        .with_writer(std::io::stderr)
        .finish();
    if access.is_some() {
        // Transport dependencies trace complete protocol messages and headers.
        // Even an explicit trace filter must not log delegated note contents.
        subscriber
            .with(tracing_subscriber::filter::filter_fn(|metadata| {
                let target = metadata.target();
                // RMCP also logs complete notifications at INFO, including
                // caller-provided cancellation reasons. Our boundaries report
                // finite protocol/operation diagnostics instead.
                if target == "rmcp" || target.starts_with("rmcp::") {
                    return false;
                }
                target.starts_with("obsidian_mcp") || *metadata.level() <= tracing::Level::INFO
            }))
            .init();
    } else {
        subscriber.init();
    }

    tracing::info!(
        vault = %config.vault_path.display(),
        transport = ?config.transport,
        "starting obsidian-mcp"
    );

    let semantic_runtime = init_semantic_runtime(&config, &semantic_runtime_config).await;
    tracing::info!(
        semantic_mode = semantic_runtime.mode.as_str(),
        daemon_client_configured = semantic_runtime.daemon_client.is_some(),
        "semantic runtime configured"
    );

    let vault = if access.is_some() {
        Vault::open_authenticated(&config).await?
    } else if semantic_runtime.uses_local_backend() {
        Vault::open(&config).await?
    } else {
        Vault::open_deferred_embeddings(&config).await?
    };
    let disabled_tools = config.tool_filter.disabled_tools();

    match http {
        None => {
            let vault = match access.as_ref().and_then(|access| access.client.clone()) {
                Some(client) => {
                    tokio::task::spawn_blocking(move || vault.with_access(client)).await??
                }
                None => vault,
            };
            let server =
                ObsidianMcp::new(vault, config.hybrid_alpha, semantic_runtime, disabled_tools)
                    .serve(rmcp::transport::io::stdio())
                    .await?;
            server.waiting().await?;
        }
        Some(mcp_config) => {
            serve_http(
                vault,
                mcp_config,
                semantic_runtime,
                disabled_tools,
                &config,
                access.map(|access| access.store),
                memory_authorizer,
            )
            .await?;
        }
    }

    Ok(())
}

fn http_server_config(enforce_origin: bool) -> Result<StreamableHttpServerConfig, String> {
    use axum::http::uri::Authority;

    let mut config = StreamableHttpServerConfig::default();
    config.legacy_session_mode = true;
    config.json_response = true;

    const ALLOWED_HOSTS_ENV: &str = "OBSIDIAN_HTTP_ALLOWED_HOSTS";
    let has_extra_hosts = match std::env::var(ALLOWED_HOSTS_ENV) {
        Ok(value) if !value.trim().is_empty() => {
            for (index, entry) in value.split(',').map(str::trim).enumerate() {
                let valid_authority = entry.parse::<Authority>().is_ok_and(|authority| {
                    !entry.contains(['@', '*'])
                        && !authority.host().is_empty()
                        && (entry == authority.host() || authority.port_u16().is_some())
                });
                if !valid_authority {
                    return Err(format!(
                        "invalid {ALLOWED_HOSTS_ENV} entry {}: expected a host or host:port",
                        index + 1
                    ));
                }
                config.allowed_hosts.push(entry.to_owned());
            }
            true
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => false,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(format!("invalid {ALLOWED_HOSTS_ENV}: expected Unicode"));
        }
    };

    if enforce_origin || has_extra_hosts {
        config = config.enforce_origin_validation();
    }
    Ok(config)
}

async fn serve_http(
    vault: Vault,
    mcp_config: StreamableHttpServerConfig,
    semantic_runtime: SemanticRuntime,
    server_disabled: HashSet<String>,
    config: &Config,
    access_store: Option<obsidian_mcp::access::store::AccessStore>,
    memory_authorizer: Option<memory_http::Authorizer>,
) -> Result<(), Box<dyn std::error::Error>> {
    use axum::{Router, middleware, routing::get};
    use rmcp::transport::streamable_http_server::{
        session::local::LocalSessionManager, tower::StreamableHttpService,
    };

    let hybrid_alpha = config.hybrid_alpha;
    let memory_required = memory_authorizer.is_some();
    let health_vault = vault.clone();
    let access_required = access_store.is_some();
    let sessions = Arc::new(LocalSessionManager::default());
    let mcp_service: StreamableHttpService<ObsidianMcp, LocalSessionManager> =
        StreamableHttpService::new(
            move || {
                let mut disabled = server_disabled.clone();
                REQUEST_DISABLED_TOOLS
                    .try_with(|extra| {
                        disabled.extend(extra.iter().cloned());
                    })
                    .map_err(|error| {
                        std::io::Error::other(format!(
                            "HTTP tool filter context unavailable: {error}"
                        ))
                    })?;
                let vault = match memory_http::REQUEST_READ_SCOPE.try_with(Clone::clone) {
                    Ok(scope) => {
                        disabled.extend(
                            ToolFilter::parse("read")
                                .map_err(std::io::Error::other)?
                                .disabled_tools(),
                        );
                        vault
                            .with_read_scope(scope)
                            .map_err(std::io::Error::other)?
                    }
                    Err(_) if memory_required => {
                        return Err(std::io::Error::other(
                            "private memory authorization context unavailable",
                        ));
                    }
                    Err(_) => vault.clone(),
                };
                Ok(ObsidianMcp::new(
                    vault,
                    hybrid_alpha,
                    semantic_runtime.clone(),
                    disabled,
                ))
            },
            Arc::clone(&sessions),
            mcp_config,
        );

    // Close long-lived GET streams on shutdown without cancelling in-flight POSTs.
    let close_events = mcp_service.config.cancellation_token.child_token();
    let mut events = mcp_service.clone();
    events.config.cancellation_token = close_events.clone();
    let mcp_service = axum::routing::any_service::<_, ()>(mcp_service).get_service(events);

    let mcp_router =
        Router::new()
            .nest_service("/mcp", mcp_service)
            .layer(middleware::from_fn_with_state(
                access_required || memory_required,
                tool_filter_middleware,
            ));
    let mcp_router = if let Some(authorizer) = memory_authorizer {
        mcp_router.layer(middleware::from_fn_with_state(
            (authorizer, Arc::clone(&sessions)),
            memory_http::middleware,
        ))
    } else {
        mcp_router
    };
    let authorizer = access_store.map(|store| access_http::Authorizer::new(store, sessions));
    let _session_reaper = authorizer
        .as_ref()
        .map(access_http::Authorizer::start_reaper);
    let mcp_router = if let Some(authorizer) = authorizer {
        mcp_router.layer(middleware::from_fn_with_state(
            authorizer,
            access_http::middleware,
        ))
    } else {
        mcp_router
    };

    let app = Router::new()
        .route(
            "/health",
            get(move || {
                let vault = health_vault.clone();
                async move {
                    if access_required {
                        axum::Json(serde_json::json!({
                            "status": "ok",
                            "server": env!("CARGO_PKG_NAME"),
                            "version": env!("CARGO_PKG_VERSION"),
                            "authorization_required": true,
                        }))
                    } else {
                        health_handler(vault, memory_required).await
                    }
                }
            }),
        )
        .merge(mcp_router);

    let addr = std::net::SocketAddr::new(config.http_host, config.http_port);
    let listener = if access_required {
        http_process::bind_available_tcp(addr)?.listen(128)?
    } else {
        tokio::net::TcpListener::bind(addr).await?
    };
    let addr = listener.local_addr()?;
    tracing::info!(%addr, "HTTP MCP server listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            close_events.cancel();
        })
        .await?;

    Ok(())
}

async fn tool_filter_middleware(
    axum::extract::State(authenticated): axum::extract::State<bool>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let disabled = match ToolFilter::from_headers(request.headers(), authenticated) {
        Ok(filter) => filter.disabled_tools(),
        Err(_) if authenticated => {
            tracing::warn!(
                category = "invalid_tools_filter",
                "rejected client tool filter"
            );
            return (
                axum::http::StatusCode::BAD_REQUEST,
                "Invalid X-Obsidian-Tools filter",
            )
                .into_response();
        }
        Err(error) => {
            tracing::warn!(%error, "rejected invalid X-Obsidian-Tools header");
            return (axum::http::StatusCode::BAD_REQUEST, error).into_response();
        }
    };

    REQUEST_DISABLED_TOOLS
        .scope(disabled, next.run(request))
        .await
}

async fn health_handler(vault: Vault, memory_required: bool) -> axum::Json<serde_json::Value> {
    let stats = vault.vault_stats().ok();
    let note_count = stats.as_ref().map(|s| s.total_notes);

    #[allow(unused_mut)]
    let mut resp = serde_json::json!({
        "status": "ok",
        "server": env!("CARGO_PKG_NAME"),
        "version": env!("CARGO_PKG_VERSION"),
        "notes": note_count,
        "memory_scope_v1": true,
        "memory_authorization_required": memory_required,
    });

    #[cfg(has_embeddings)]
    {
        let status = vault.embedding_status();
        resp["embeddings_ready"] =
            serde_json::json!(status.as_ref().is_some_and(|status| status.queryable));
        if let Some(status) = &status {
            resp["embeddings_phase"] = serde_json::json!(status.phase);
            resp["embeddings_indexed_notes"] = serde_json::json!(status.indexed_notes);
            resp["embeddings_total_notes"] = serde_json::json!(status.total_notes);
            resp["embeddings_pending_notes"] = serde_json::json!(status.pending_notes);
        }
        if let Some(err) = status
            .as_ref()
            .and_then(|status| status.last_error.as_deref())
            .or_else(|| vault.embedding_load_error())
        {
            resp["embeddings_error"] = serde_json::json!(err);
        }
    }

    axum::Json(resp)
}

async fn shutdown_signal() {
    let ctrl_c = async { tokio::signal::ctrl_c().await.ok() };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .ok()?
            .recv()
            .await
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<Option<()>>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("received Ctrl+C, shutting down"),
        _ = terminate => tracing::info!("received SIGTERM, shutting down"),
    }
}

enum InitializedDaemonClient {
    Resolved {
        client: SemanticDaemonClient,
        health_pending: bool,
    },
    BootstrapPending {
        bootstrap: Arc<PendingDaemonBootstrap>,
        reason: String,
    },
}

fn select_source_semantic_mode(
    config: &Config,
    runtime: &mut SemanticRuntimeConfig,
) -> Result<(), VaultError> {
    if config.sftp_location()?.is_some() {
        if config.embeddings && runtime.mode == SemanticMode::Daemon {
            return Err(VaultError::InvalidPath(
                "SFTP vaults use the MCP-local semantic owner; explicit daemon mode is unsupported"
                    .into(),
            ));
        }
        runtime.mode = SemanticMode::Local;
    }
    Ok(())
}

async fn init_semantic_runtime(
    config: &Config,
    runtime_cfg: &SemanticRuntimeConfig,
) -> SemanticRuntime {
    let mut runtime = SemanticRuntime {
        mode: runtime_cfg.mode,
        pending_daemon_bootstrap: None,
        daemon_client: None,
        daemon_unavailable_reason: None,
        prefetch_count: runtime_cfg.prefetch_count,
        attachments: Default::default(),
        local_fallback_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        daemon_health_pending: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };

    if runtime_cfg.mode == SemanticMode::Local {
        return runtime;
    }
    if !config.watch && runtime_cfg.mode == SemanticMode::Auto {
        runtime.daemon_unavailable_reason = Some(AUTO_WATCH_DISABLED.into());
        if cfg!(has_embeddings) && config.embeddings {
            runtime.activate_local_fallback(&VaultError::DaemonUnavailable(
                AUTO_WATCH_DISABLED.into(),
            ));
        }
        return runtime;
    }

    match initialize_daemon_client(runtime_cfg).await {
        Ok(InitializedDaemonClient::Resolved {
            client,
            health_pending,
        }) => {
            if !health_pending && let Err(error) = client.require_semantic_capabilities().await {
                // Retain the inspected client so a later semantic call preserves
                // this contract error rather than classifying it as an outage.
                runtime.daemon_unavailable_reason = Some(error.to_string());
                tracing::warn!(error = %error, "semantic daemon contract is unsupported");
            }
            runtime
                .daemon_health_pending
                .store(health_pending, std::sync::atomic::Ordering::Release);
            runtime.daemon_client = Some(client);
        }
        Ok(InitializedDaemonClient::BootstrapPending { bootstrap, reason }) => {
            tracing::warn!(error = %reason, "semantic daemon bootstrap timed out; semantic search will resume startup");
            runtime.pending_daemon_bootstrap = Some(bootstrap);
            runtime.daemon_unavailable_reason = Some(reason);
        }
        Err(err) => {
            let reason = err.to_string();
            runtime.daemon_unavailable_reason = Some(reason.clone());
            // Classify before retaining the display reason. Later tool calls must
            // not reinterpret a startup timeout as proof of a daemon outage.
            let local_selected =
                cfg!(has_embeddings) && config.embeddings && runtime.activate_local_fallback(&err);
            match runtime_cfg.mode {
                SemanticMode::Daemon => {
                    tracing::error!(
                        error = %reason,
                        "semantic daemon mode requested but daemon is unavailable"
                    );
                }
                SemanticMode::Auto if !local_selected => {
                    tracing::warn!(
                        error = %reason,
                        "semantic daemon initialization failed; local indexing remains dormant"
                    );
                }
                SemanticMode::Auto | SemanticMode::Local => {}
            }
        }
    }

    runtime
}

async fn initialize_daemon_client(
    runtime_cfg: &SemanticRuntimeConfig,
) -> Result<InitializedDaemonClient, VaultError> {
    let policy = DaemonConnectPolicy::from_runtime_config(runtime_cfg);
    let (client, finalized_health) = if let Some(raw_endpoint) =
        runtime_cfg.daemon_endpoint_override.as_deref()
    {
        (
            SemanticDaemonClient::new(endpoint_from_override(raw_endpoint), policy),
            None,
        )
    } else {
        match begin_daemon_bootstrap(&BootstrapConfig {
            semantic_home_override: runtime_cfg.semantic_home_override.clone(),
            daemon_path_override: runtime_cfg.daemon_path_override.clone(),
            model_name: runtime_cfg.model_name.clone(),
            download_url_override: runtime_cfg.daemon_download_url.clone(),
            bootstrap_client_name: "obsidian-mcp".to_string(),
            bootstrap_client_version: env!("CARGO_PKG_VERSION").to_string(),
        })
        .await?
        {
            BootstrapAttempt::Ready(initialized) => {
                let health = initialized.health;
                (
                    SemanticDaemonClient::with_health(initialized.endpoint, policy, health.clone()),
                    Some(health),
                )
            }
            BootstrapAttempt::Pending(pending) => {
                let reason = pending.timeout_error().to_string();
                return Ok(InitializedDaemonClient::BootstrapPending {
                    bootstrap: Arc::new(PendingDaemonBootstrap::new(pending, policy)),
                    reason,
                });
            }
        }
    };
    let health_result = match finalized_health {
        Some(health) => Ok(health),
        None => {
            client
                .health("obsidian-mcp", env!("CARGO_PKG_VERSION"))
                .await
        }
    };
    let health = match health_result {
        Ok(health) => health,
        Err(error @ VaultError::DaemonTimeout { .. }) => {
            tracing::warn!(error = %error, "daemon health probe timed out; later calls will retry the handshake");
            return Ok(InitializedDaemonClient::Resolved {
                client,
                health_pending: true,
            });
        }
        Err(error) => return Err(error),
    };
    tracing::info!(
        daemon_version = %health.daemon_version,
        daemon_api_version = health.daemon_api_version,
        daemon_status = %health.status,
        daemon_semantic_home = %health.semantic_home,
        "semantic daemon connection established"
    );
    Ok(InitializedDaemonClient::Resolved {
        client,
        health_pending: false,
    })
}

async fn handle_cli_flags() -> Option<i32> {
    let first = std::env::args_os().nth(1)?;
    let arg = first.to_str()?;
    match arg {
        "--__build-info" => {
            match BuildIdentity::embedded().to_json() {
                Ok(identity) => println!("{identity}"),
                Err(err) => {
                    eprintln!("error: {err}");
                    return Some(1);
                }
            }
            Some(0)
        }
        "--version" | "-v" => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            Some(0)
        }
        "--help" | "-h" | "help" => {
            print_help();
            Some(0)
        }
        "upgrade" => Some(run_upgrade_command().await),
        "access" => Some(access_cli::run(std::env::args_os().skip(2).collect()).await),
        #[cfg(windows)]
        "__apply-upgrade" => Some(run_windows_upgrade_helper().await),
        "serve" | "stop" | "restart" => {
            if subcommand_wants_help() {
                print_help();
                return Some(0);
            }
            let result = match arg {
                "stop" => stop_server(),
                _ => daemonize(),
            };
            match result {
                Ok(()) => Some(0),
                Err(e) => {
                    eprintln!("error: {e}");
                    Some(1)
                }
            }
        }
        _ => None,
    }
}

fn subcommand_wants_help() -> bool {
    std::env::args_os().any(|a| a == "--help" || a == "-h")
}

fn print_help() {
    println!(
        "{name} {version} — {description}\n\
         \n\
         USAGE:\n    \
             {name} [OPTIONS] [VAULT_PATH]          Run with stdio transport (default)\n    \
             {name} --http [OPTIONS] [VAULT_PATH]   Run with Streamable HTTP transport\n    \
             {name} serve [OPTIONS] [VAULT_PATH]    Start or replace HTTP server in background\n    \
             {name} stop [--host ADDR] [--port PORT]              Stop a running HTTP server\n    \
             {name} restart [OPTIONS] [VAULT_PATH]  Same as serve\n    \
             {name} upgrade [--dry-run]             Safely upgrade Cargo-installed binaries\n    \
             {name} access setup VAULT_PATH         Set up optional authenticated clients\n\
         \n\
         'serve' and 'restart' replace this installation's server at the selected address,\n\
         even for a different vault. Use a separate port for each vault. Log files:\n    \
             macOS:   ~/Library/Logs/obsidian-mcp.log\n    \
             Linux:   $XDG_STATE_HOME/obsidian-mcp/obsidian-mcp.log\n    \
             Windows: %LOCALAPPDATA%/obsidian-mcp/obsidian-mcp.log\n\
         \n\
         ARGUMENTS:\n    \
             VAULT_PATH    Local vault path or sftp://[user@]host[:port]/absolute/root\n    \
                           (or set OBSIDIAN_VAULT_PATH)\n\
         \n\
         OPTIONS:\n    \
             -h, --help           Print this help message\n    \
             -v, --version        Print version\n    \
             --http               Use Streamable HTTP transport instead of stdio\n    \
             --port <PORT>        HTTP listen port                  [default: 37842]\n    \
             --host <ADDR>        HTTP bind address                 [default: 127.0.0.1]\n    \
             --access-file <PATH> Explicitly enable authenticated client access\n    \
             --access-token-file <PATH> Protected credential for restricted stdio\n\
         \n\
         ENVIRONMENT VARIABLES:\n    \
             OBSIDIAN_VAULT_PATH     Vault root (required if not passed as argument)\n    \
             OBSIDIAN_TRANSPORT      Transport: stdio | http        [default: stdio]\n    \
             OBSIDIAN_HTTP_PORT      HTTP listen port               [default: 37842]\n    \
             OBSIDIAN_HTTP_HOST      HTTP bind address              [default: 127.0.0.1]\n    \
             OBSIDIAN_HTTP_ALLOWED_HOSTS  Extra Host values, comma-separated (rejects Origin headers)\n    \
             OBSIDIAN_WATCH          Watch local files or poll SFTP [default: true]\n    \
             OBSIDIAN_LOG_LEVEL      Tracing log level              [default: info]\n    \
             OBSIDIAN_TANTIVY        Enable BM25 full-text index    [default: true]\n    \
             OBSIDIAN_SEMANTIC_MODE  Owner: auto | daemon | local   [default: auto]\n    \
             OBSIDIAN_SEMANTIC_CONNECT_TIMEOUT_MS Whole daemon call in ms [default: 2000]\n    \
             OBSIDIAN_SEMANTIC_MODEL    Daemon model               [default: BAAI/bge-small-en-v1.5]\n    \
             OBSIDIAN_EMBEDDINGS     Enable in-process embeddings   [default: false]\n    \
             OBSIDIAN_EMBEDDINGS_MODEL  In-process model           [default: BAAI/bge-small-en-v1.5]\n    \
             OBSIDIAN_SEMANTIC_ALPHA BM25/semantic blend weight     [default: 0.25]\n    \
             OBSIDIAN_EMBEDDING_PROVIDER  Backend: local | api      [default: infer from features]\n    \
             OBSIDIAN_EMBEDDING_API_KEY   API auth key              (or OPENAI_API_KEY)\n    \
             OBSIDIAN_EMBEDDING_API_BASE  API base URL              [default: https://api.openai.com/v1]\n    \
             OBSIDIAN_EMBEDDING_API_MODEL API model name            (or OPENAI_MODEL)\n    \
             OBSIDIAN_EMBEDDING_API_PROFILE Verified tokenizer/capacity JSON for custom APIs\n    \
             OBSIDIAN_EMBEDDING_API_TIMEOUT_SECS API request timeout [default: 30]\n    \
             OBSIDIAN_EMBEDDING_BATCH_SIZE Reconciliation notes per batch [default: 32]\n    \
             OBSIDIAN_EMBEDDING_DIM  Override embedding dimension   [default: probed from API]\n    \
             OBSIDIAN_EMBEDDING_CA_CERT   PEM CA cert path for API TLS\n    \
             OBSIDIAN_EMBEDDING_TLS_VERIFY  Verify API TLS certs    [default: true]\n    \
             OBSIDIAN_ACCESS_FILE    Protected policy; unset preserves ordinary access\n    \
             OBSIDIAN_ACCESS_TOKEN_FILE  Protected credential for restricted stdio\n    \
             OBSIDIAN_TOOLS          Tool filter: profile (full/core/read/minimal),\n    \
                                     comma-separated allow-list, or !-prefixed deny-list\n    \
             OBSIDIAN_MCP_DATA       Local directory for machine data\n    \
             OBSIDIAN_EXCLUDE_PATHS  Comma-separated exclusion globs   [default: none]\n    \
             OBSIDIAN_SFTP_TIMEOUT_SECS Source-operation deadline      [default: 30]\n    \
             OBSIDIAN_SFTP_POLL_INTERVAL_SECS Remote metadata polling  [default: 300]\n    \
             OBSIDIAN_SFTP_VERIFY_INTERVAL_SECS Full content check    [default: 3600]\n\
         \n\
         SFTP sources require an installed OpenSSH client, trusted host key and\n\
         non-interactive key or agent authentication. Generated data stays local.",
        name = env!("CARGO_PKG_NAME"),
        version = env!("CARGO_PKG_VERSION"),
        description = env!("CARGO_PKG_DESCRIPTION"),
    );
}

async fn run_upgrade_command() -> i32 {
    let args = std::env::args_os().skip(2).collect::<Vec<_>>();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_upgrade_help();
        return 0;
    }
    if args.iter().any(|arg| arg != "--dry-run") || args.len() > 1 {
        eprintln!(
            "error: usage: obsidian-mcp upgrade [--dry-run]\n\
             Try 'obsidian-mcp upgrade --help' for more information."
        );
        return 2;
    }
    let options = UpgradeOptions::normal(args.first().is_some_and(|arg| arg == "--dry-run"));
    match orchestrator::run(options).await {
        Ok(outcome) => print_upgrade_outcome(outcome),
        Err(err) => {
            eprintln!("upgrade failed: {err}");
            1
        }
    }
}

fn print_upgrade_help() {
    println!(
        "obsidian-mcp upgrade — safely update Cargo-installed binaries\n\
         \n\
         USAGE:\n    \
             obsidian-mcp upgrade [--dry-run]\n\
         \n\
         OPTIONS:\n    \
             --dry-run    Verify ownership and show the exact preserved build settings\n    \
             -h, --help   Print this help message\n\
         \n\
         Only official crates.io installations tracked by Cargo are supported.\n\
         Vault settings, semantic caches, and service definitions are not rewritten."
    );
}

fn print_upgrade_outcome(outcome: UpgradeRunOutcome) -> i32 {
    match outcome {
        UpgradeRunOutcome::DryRun(plan) => {
            println!(
                "Upgrade preflight passed for obsidian-mcp {}\n  target: {}\n  features: {}\n  Cargo root: {}",
                plan.identity.version,
                plan.identity.target,
                plan.identity.feature_list(),
                plan.install.root.display()
            );
            println!(
                "  command: cargo {}",
                display_command_args(&plan.cargo_args)
            );
            if plan.services.is_empty() {
                println!("  managed HTTP services: none detected");
            } else {
                println!("  managed HTTP services:");
                for service in &plan.services {
                    println!(
                        "    - {} ({:?}, {}:{})",
                        service.id, service.owner, service.host, service.port
                    );
                }
            }
            println!("Dry run complete; no files or processes were changed.");
            println!("Next: run 'obsidian-mcp upgrade' to install and activate the update.");
            0
        }
        UpgradeRunOutcome::Completed(report) => {
            if report.binaries_changed {
                println!(
                    "Updated obsidian-mcp {} -> {} (target {}, features {}).",
                    report.old_identity.version,
                    report.new_identity.version,
                    report.new_identity.target,
                    report.new_identity.feature_list()
                );
            } else {
                if report.activation_attempted {
                    println!(
                        "obsidian-mcp {} is already the latest Cargo version; pending runtime activation was repaired.",
                        report.new_identity.version
                    );
                } else {
                    println!(
                        "obsidian-mcp {} is already up to date; nothing was restarted.",
                        report.new_identity.version
                    );
                }
            }
            if let Some(semantic) = &report.semantic {
                println!("Semantic daemon: {}", semantic.diagnostic);
            }
            for service in &report.services {
                println!("Service {}: {}", service.target_id, service.diagnostic);
            }
            if report.stdio_reconnect_required {
                println!(
                    "Reconnect stdio MCP clients to start sessions with the updated binary; their settings are unchanged."
                );
            }
            if report.activation_succeeded() {
                0
            } else {
                eprintln!(
                    "The binaries were installed, but one or more running components could not be activated. Re-run 'obsidian-mcp upgrade' after resolving the diagnostics above."
                );
                1
            }
        }
        #[cfg(windows)]
        UpgradeRunOutcome::WindowsHandoff { helper } => {
            println!(
                "Validated the Cargo installation. Continuing from temporary helper '{}'; this process will now exit. This status confirms handoff only—the helper prints the final upgrade result.",
                helper.display()
            );
            0
        }
    }
}

fn display_command_args(args: &[std::ffi::OsString]) -> String {
    args.iter()
        .map(|argument| {
            let argument = argument.to_string_lossy();
            if argument
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "-._/:,=".contains(character))
            {
                argument.into_owned()
            } else {
                format!("{:?}", argument.as_ref())
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(windows)]
async fn run_windows_upgrade_helper() -> i32 {
    let mut parent_pid = None;
    let mut original_exe = None;
    let mut args = std::env::args_os().skip(2);
    while let Some(argument) = args.next() {
        if argument == "--parent-pid" {
            parent_pid = args
                .next()
                .and_then(|value| value.to_string_lossy().parse::<u32>().ok());
        } else if argument == "--original-exe" {
            original_exe = args.next().map(PathBuf::from);
        } else {
            eprintln!("upgrade helper received an unknown argument");
            return 2;
        }
    }
    let (Some(parent_pid), Some(original_exe)) = (parent_pid, original_exe) else {
        eprintln!("upgrade helper arguments are incomplete");
        return 2;
    };
    match orchestrator::run(UpgradeOptions::windows_helper(original_exe, parent_pid)).await {
        Ok(outcome) => print_upgrade_outcome(outcome),
        Err(err) => {
            eprintln!("upgrade failed: {err}");
            1
        }
    }
}

fn stop_server() -> Result<(), Box<dyn std::error::Error>> {
    // Stopping a server only needs its endpoint, even if its vault is gone.
    let (args, _) = access_startup::AccessOptions::parse(std::env::args_os().skip(2))?;
    let cli = parse_cli_args(args.into_iter())?;
    let endpoint = obsidian_mcp::config::resolve_http_endpoint(&cli)?;
    if http_process::stop(endpoint, &std::env::current_exe()?)? {
        println!("server on {endpoint} stopped");
    } else {
        println!("no server running on {endpoint}");
    }
    Ok(())
}

/// Spawn a detached child running `--http` and exit the parent.
/// Replace a running instance of this installation at the requested bind address.
fn daemonize() -> Result<(), Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("--http").args(std::env::args_os().skip(2));

    let startup = load_startup(cmd.get_args().map(std::ffi::OsStr::to_owned))?;
    let config = &startup.config;
    let endpoint = std::net::SocketAddr::new(config.http_host, config.http_port);
    if endpoint.port() == 0 {
        return Err(
            "serve and restart require a fixed port; use --http for an ephemeral port".into(),
        );
    }
    Vault::validate_startup(config, startup.access.is_some())
        .map_err(|error| format!("cannot prepare vault: {error}"))?;
    drop(startup);

    let log_file = daemon_log_path()?;
    if let Some(parent) = log_file.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot prepare HTTP log directory: {error}"))?;
    }
    let stderr_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_file)
        .map_err(|error| format!("cannot open HTTP log file: {error}"))?;

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{
            HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        };

        // CreateProcess inherits other inheritable handles alongside the
        // explicitly redirected stdio. A background child retaining the
        // launcher's original output pipes would keep its caller waiting for EOF.
        for handle in [
            std::io::stdin().as_raw_handle(),
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ] {
            if !handle.is_null()
                && handle != INVALID_HANDLE_VALUE
                && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
        }
    }
    http_process::stop(endpoint, &exe)?;
    let mut child = cmd.spawn()?;
    let child_pid = child.id();
    if let Err(reason) = wait_for_http_child(&mut child, endpoint) {
        if child.try_wait()?.is_none() {
            // Only this directly spawned child is eligible for cleanup.
            child.kill().and_then(|()| child.wait()).map_err(|error| {
                format!(
                    "{reason}; failed to clean up child {child_pid}: {error} (log: {})",
                    log_file.display()
                )
            })?;
        }
        return Err(format!(
            "HTTP server {child_pid} failed startup: {reason}\ncheck logs: {}",
            log_file.display()
        )
        .into());
    }

    eprintln!(
        "{name} {version} HTTP server started (PID {child_pid})\nlogs: {log}",
        name = env!("CARGO_PKG_NAME"),
        version = env!("CARGO_PKG_VERSION"),
        log = log_file.display(),
    );
    Ok(())
}

fn wait_for_http_child(
    child: &mut std::process::Child,
    endpoint: std::net::SocketAddr,
) -> std::io::Result<()> {
    use std::io;
    use std::time::{Duration, Instant};

    let start = Instant::now();
    let mut waiting_message = false;
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!("child exited with {status}")));
        }
        let pending = match http_process::listener_pid(endpoint)? {
            None => "child has not bound its listener".to_string(),
            Some(owner) if owner != child.id() => {
                return Err(io::Error::other(format!(
                    "another process owns {endpoint} (PID {owner})"
                )));
            }
            Some(_) => match obsidian_mcp::upgrade::health::probe(
                &endpoint.ip().to_string(),
                endpoint.port(),
            ) {
                Ok(health) => {
                    if health.version != env!("CARGO_PKG_VERSION") {
                        return Err(io::Error::other(format!(
                            "unexpected child HTTP version {}",
                            health.version
                        )));
                    }
                    if http_process::listener_pid(endpoint)? != Some(child.id()) {
                        return Err(io::Error::other(
                            "HTTP listener changed during health check",
                        ));
                    }
                    return Ok(());
                }
                Err(error) => error.to_string(),
            },
        };
        if start.elapsed() >= Duration::from_secs(15) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("child did not own a healthy listener on {endpoint} within 15s: {pending}"),
            ));
        }
        if !waiting_message && start.elapsed() >= Duration::from_secs(5) {
            eprintln!("waiting for server to become healthy…");
            waiting_message = true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn daemon_log_path() -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME")?;
        Ok(std::path::PathBuf::from(home)
            .join("Library/Logs")
            .join("obsidian-mcp.log"))
    }
    #[cfg(target_os = "windows")]
    {
        let local = std::env::var("LOCALAPPDATA")?;
        Ok(std::path::PathBuf::from(local)
            .join("obsidian-mcp")
            .join("obsidian-mcp.log"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let state = std::env::var("XDG_STATE_HOME").unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            format!("{home}/.local/state")
        });
        Ok(std::path::PathBuf::from(state)
            .join("obsidian-mcp")
            .join("obsidian-mcp.log"))
    }
}

fn endpoint_from_override(raw: &str) -> IpcEndpoint {
    #[cfg(unix)]
    {
        IpcEndpoint::UnixSocket(PathBuf::from(raw))
    }
    #[cfg(windows)]
    {
        IpcEndpoint::NamedPipe(raw.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime_config(mode: SemanticMode) -> SemanticRuntimeConfig {
        SemanticRuntimeConfig {
            mode,
            semantic_home_override: None,
            daemon_path_override: None,
            daemon_endpoint_override: Some("/tmp/semanticd.sock".to_string()),
            daemon_download_url: None,
            model_name: "BAAI/bge-small-en-v1.5".to_string(),
            connect_timeout_ms: 2_000,
            connect_retries: 2,
            retry_backoff_ms: 250,
            prefetch_count: 50,
        }
    }

    fn test_config() -> Config {
        Config {
            vault_path: PathBuf::from("/tmp/test-vault"),
            watch: false,
            log_level: "error".to_string(),
            transport: Transport::Stdio,
            http_host: obsidian_mcp::config::DEFAULT_HTTP_HOST,
            http_port: obsidian_mcp::config::DEFAULT_HTTP_PORT,
            tantivy: true,
            embeddings: false,
            embeddings_model: "BAAI/bge-small-en-v1.5".to_string(),
            hybrid_alpha: 0.25,
            embedding_provider: None,
            tool_filter: obsidian_mcp::config::ToolFilter::Full,
            mcp_data_dir: None,
            exclude_patterns: vec![],
        }
    }

    #[test]
    fn remote_semantics_select_local_without_fallback() {
        let mut config = test_config();
        config.vault_path = PathBuf::from("sftp://vault-server/home/alice/notes");
        config.embeddings = true;
        let mut runtime = runtime_config(SemanticMode::Auto);
        select_source_semantic_mode(&config, &mut runtime).unwrap();
        assert_eq!(runtime.mode, SemanticMode::Local);
    }

    #[test]
    fn remote_explicit_daemon_requires_a_supported_owner() {
        let mut config = test_config();
        config.vault_path = PathBuf::from("sftp://vault-server/home/alice/notes");
        config.embeddings = true;
        let mut runtime = runtime_config(SemanticMode::Daemon);
        assert!(select_source_semantic_mode(&config, &mut runtime).is_err());
        config.embeddings = false;
        select_source_semantic_mode(&config, &mut runtime).unwrap();
        assert_eq!(runtime.mode, SemanticMode::Local);
    }

    #[test]
    fn local_semantic_owner_selection_is_preserved() {
        let config = test_config();
        for mode in [
            SemanticMode::Auto,
            SemanticMode::Local,
            SemanticMode::Daemon,
        ] {
            let mut runtime = runtime_config(mode);
            select_source_semantic_mode(&config, &mut runtime).unwrap();
            assert_eq!(runtime.mode, mode);
        }
    }

    #[tokio::test]
    async fn watch_disabled_skips_automatic_daemon_initialization() {
        let config = test_config();
        let runtime = init_semantic_runtime(&config, &runtime_config(SemanticMode::Auto)).await;
        assert!(runtime.daemon_client.is_none());
        assert_eq!(
            runtime.daemon_unavailable_reason.as_deref(),
            Some(AUTO_WATCH_DISABLED)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unsupported_daemon_contract_retains_its_cause_without_local_fallback() {
        use obsidian_mcp::daemon::protocol;
        use serde_json::{Value, json};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let directory = tempfile::tempdir().unwrap();
        let endpoint = directory.path().join("old-daemon.sock");
        let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            // The initial handshake and both capability checks can inspect an
            // unsupported owner without attaching a vault or selecting fallback.
            for _ in 0..3 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                BufReader::new(read).read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["method"], "health");
                let response = json!({
                    "jsonrpc": "2.0", "id": request["id"], "result": {
                        "daemon_version": "3.2.1", "daemon_api_version": 2,
                        "status": "ok", "uptime_ms": 1,
                        "model_name": "legacy-model", "semantic_home": "/tmp/old"
                    }
                });
                write
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let mut config = test_config();
        config.watch = true;
        config.embeddings = true;
        let mut runtime_config = runtime_config(SemanticMode::Auto);
        runtime_config.daemon_endpoint_override = Some(endpoint.display().to_string());
        runtime_config.connect_retries = 0;
        let runtime = init_semantic_runtime(&config, &runtime_config).await;

        assert!(runtime.daemon_client.is_some());
        assert!(!runtime.uses_local_backend());
        assert!(
            runtime
                .daemon_unavailable_reason
                .as_ref()
                .unwrap()
                .contains(protocol::SEMANTIC_SOURCE_EVIDENCE_CAPABILITY)
        );
        let error = runtime.ensure_daemon_health().await.unwrap_err();
        assert!(matches!(
            error,
            VaultError::DaemonRpc {
                code: protocol::ERR_UNSUPPORTED_CAPABILITY,
                ..
            }
        ));
        assert!(!runtime.activate_local_fallback(&error));
        assert!(!runtime.uses_local_backend());
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("unsupported owner must receive the health inspections")
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manifest_health_timeout_resumes_once_on_search_and_status_stays_passive() {
        use obsidian_mcp::daemon::{home, manifest};
        use obsidian_mcp::tools::{search, utility};
        use serde_json::json;
        use tokio::io::{AsyncWriteExt, BufReader};

        let directory = tempfile::tempdir().unwrap();
        let endpoint = directory.path().join("daemon.sock");
        let paths = home::SemanticHomePaths::new(directory.path().join("semantic"));
        home::ensure_home_layout(&paths).unwrap();
        let saved = manifest::RuntimeManifest::from_input(manifest::RuntimeManifestInput {
            daemon_api_version: 2,
            daemon_version: env!("CARGO_PKG_VERSION").into(),
            binary_path: directory
                .path()
                .join("external-daemon")
                .display()
                .to_string(),
            binary_origin: manifest::BinaryOrigin::Override,
            binary_sha256: None,
            ipc: manifest::ManifestIpc {
                transport: "unix_socket".into(),
                endpoint: endpoint.display().to_string(),
            },
            pid: 1,
            semantic_home: paths.root.display().to_string(),
            fastembed_cache_dir: paths.fastembed_cache_dir.display().to_string(),
            model_name: "probe".into(),
            bootstrap_client_name: "test".into(),
            bootstrap_client_version: "1".into(),
        });
        manifest::save_atomic(&paths.manifest_path, &saved).unwrap();
        let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
        let recovered = Arc::new(tokio::sync::Notify::new());
        let server_recovered = Arc::clone(&recovered);
        let methods = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_methods = Arc::clone(&methods);
        let server = tokio::spawn(async move {
            for request_index in 0..5 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                let request = if request_index >= 2 {
                    crate::test_daemon_rpc::scoped_request(&mut reader, &mut write).await
                } else {
                    crate::test_daemon_rpc::request(&mut reader).await
                };
                let method = request["method"].as_str().unwrap();
                server_methods.lock().unwrap().push(method.to_string());
                if request_index == 0 {
                    server_recovered.notified().await;
                    continue;
                }
                let result = match method {
                    "health" => {
                        json!({"daemon_version":"3.1.0", "daemon_api_version":2, "pid":1, "status":"ok", "uptime_ms":1, "model_name":"probe", "semantic_home":"/tmp/test", "capabilities":["semantic_source_evidence_v1","scoped_indexing_v1"]})
                    }
                    "vault_status" => {
                        json!({"phase":"ready", "ready":true, "indexed_notes":0, "total_notes":0, "pending_notes":0})
                    }
                    "ensure_vault" => {
                        json!({"scope_id":"scope","attachment_id":"holder","vault_id":"test", "ready":true, "watch_enabled":true, "model_name":"probe"})
                    }
                    "search_semantic" => json!({"results":[]}),
                    other => panic!("unexpected request {other}"),
                };
                let response = json!({"jsonrpc":"2.0", "id":request["id"], "result":result});
                write
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let mut config = test_config();
        config.vault_path = directory.path().join("vault");
        std::fs::create_dir_all(config.vault_path.join(".obsidian")).unwrap();
        config.watch = true;
        config.embeddings = true;
        config.embeddings_model = "not-a-local-model".into();
        let mut runtime_config = runtime_config(SemanticMode::Auto);
        runtime_config.semantic_home_override = Some(paths.root);
        runtime_config.daemon_endpoint_override = None;
        let runtime = init_semantic_runtime(&config, &runtime_config).await;
        assert!(runtime.daemon_client.is_none());
        assert!(runtime.pending_daemon_bootstrap.is_some());
        assert!(!runtime.uses_local_backend());
        let vault = Vault::open_deferred_embeddings(&config).await.unwrap();
        let info = utility::vault_info(&vault, &runtime, utility::VaultInfoParams {})
            .await
            .unwrap();
        assert_eq!(
            info.structured_content.unwrap()["embeddings"]["availability"],
            "unavailable"
        );
        assert_eq!(*methods.lock().unwrap(), ["health"]);
        recovered.notify_one();
        let clone = runtime.clone();
        let (first, second) = tokio::join!(
            runtime.resolve_daemon_client(),
            clone.resolve_daemon_client()
        );
        assert!(std::ptr::eq(first.unwrap(), second.unwrap()));
        let info = utility::vault_info(&vault, &runtime, utility::VaultInfoParams {})
            .await
            .unwrap();
        assert_eq!(
            info.structured_content.unwrap()["embeddings"]["availability"],
            "available"
        );
        search::search_semantic(
            &vault,
            search::SearchSemanticParams {
                query: "probe".into(),
                ..Default::default()
            },
            0.25,
            &runtime,
        )
        .await
        .unwrap();
        assert!(!runtime.uses_local_backend());
        assert!(!vault.embeddings_active());
        server.await.unwrap();
        assert_eq!(
            *methods.lock().unwrap(),
            [
                "health",
                "health",
                "vault_status",
                "ensure_vault",
                "search_semantic"
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deferred_bootstrap_retains_unsupported_owner_until_health_recovers() {
        use obsidian_mcp::daemon::{home, manifest, protocol};
        use obsidian_mcp::tools::{search, utility};
        use serde_json::json;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncWriteExt, BufReader};

        let directory = tempfile::tempdir().unwrap();
        let endpoint = directory.path().join("daemon.sock");
        let paths = home::SemanticHomePaths::new(directory.path().join("semantic"));
        home::ensure_home_layout(&paths).unwrap();
        let saved = manifest::RuntimeManifest::from_input(manifest::RuntimeManifestInput {
            daemon_api_version: 2,
            daemon_version: env!("CARGO_PKG_VERSION").into(),
            binary_path: directory
                .path()
                .join("external-daemon")
                .display()
                .to_string(),
            binary_origin: manifest::BinaryOrigin::Override,
            binary_sha256: None,
            ipc: manifest::ManifestIpc {
                transport: "unix_socket".into(),
                endpoint: endpoint.display().to_string(),
            },
            pid: 1,
            semantic_home: paths.root.display().to_string(),
            fastembed_cache_dir: paths.fastembed_cache_dir.display().to_string(),
            model_name: "probe".into(),
            bootstrap_client_name: "test".into(),
            bootstrap_client_version: "1".into(),
        });
        manifest::save_atomic(&paths.manifest_path, &saved).unwrap();
        let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
        let recovered = Arc::new(tokio::sync::Notify::new());
        let server_recovered = Arc::clone(&recovered);
        let supports_evidence = Arc::new(AtomicBool::new(false));
        let server_supports_evidence = Arc::clone(&supports_evidence);
        let methods = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_methods = Arc::clone(&methods);
        let server = tokio::spawn(async move {
            for request_index in 0..9 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                let request = if request_index >= 6 {
                    crate::test_daemon_rpc::scoped_request(&mut reader, &mut write).await
                } else {
                    crate::test_daemon_rpc::request(&mut reader).await
                };
                let method = request["method"].as_str().unwrap();
                server_methods.lock().unwrap().push(method.to_string());
                if request_index == 0 {
                    server_recovered.notified().await;
                    continue;
                }
                let response = if method == "vault_status" {
                    json!({
                        "jsonrpc":"2.0", "id":request["id"],
                        "error":{"code":protocol::ERR_VAULT_NOT_ATTACHED, "message":"vault is not attached"}
                    })
                } else {
                    let result = match method {
                        "health" => {
                            let capabilities = if server_supports_evidence.load(Ordering::Acquire) {
                                protocol::SEMANTIC_CAPABILITIES.to_vec()
                            } else {
                                Vec::new()
                            };
                            json!({
                                "daemon_version":"3.1.0", "daemon_api_version":2,
                                "pid":1, "status":"ok", "uptime_ms":1,
                                "model_name":"probe", "semantic_home":"/tmp/test",
                                "capabilities":capabilities
                            })
                        }
                        "ensure_vault" => {
                            json!({"scope_id":"scope","attachment_id":"holder","vault_id":"test", "ready":true, "watch_enabled":true, "model_name":"probe"})
                        }
                        "search_semantic" => json!({"results":[]}),
                        other => panic!("unexpected request {other}"),
                    };
                    json!({"jsonrpc":"2.0", "id":request["id"], "result":result})
                };
                write
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let mut config = test_config();
        config.vault_path = directory.path().join("vault");
        std::fs::create_dir_all(config.vault_path.join(".obsidian")).unwrap();
        config.watch = true;
        config.embeddings = true;
        config.embeddings_model = "not-a-local-model".into();
        let mut runtime_config = runtime_config(SemanticMode::Auto);
        runtime_config.semantic_home_override = Some(paths.root.clone());
        runtime_config.daemon_endpoint_override = None;
        let runtime = init_semantic_runtime(&config, &runtime_config).await;
        let vault = Vault::open_deferred_embeddings(&config).await.unwrap();
        let info = utility::vault_info(&vault, &runtime, utility::VaultInfoParams {})
            .await
            .unwrap();
        assert_eq!(
            info.structured_content.unwrap()["embeddings"]["availability"],
            "unavailable"
        );
        assert_eq!(*methods.lock().unwrap(), ["health"]);

        recovered.notify_one();
        let error = runtime
            .resolve_daemon_client()
            .await
            .err()
            .expect("unsupported owner must fail semantic resolution");
        assert!(matches!(
            error,
            VaultError::DaemonRpc {
                code: protocol::ERR_UNSUPPORTED_CAPABILITY,
                ..
            }
        ));
        assert!(runtime.resolved_daemon_client().is_some());
        let manifest_after_resume = std::fs::read(&paths.manifest_path).unwrap();
        let info = utility::vault_info(&vault, &runtime, utility::VaultInfoParams {})
            .await
            .unwrap();
        let info = info.structured_content.unwrap();
        assert_eq!(info["embeddings"]["availability"], "unsupported");
        assert!(
            info["embeddings"]["error"]
                .as_str()
                .unwrap()
                .contains(protocol::SEMANTIC_SOURCE_EVIDENCE_CAPABILITY)
        );
        let clone = runtime.clone();
        assert!(std::ptr::eq(
            runtime.resolve_daemon_client().await.unwrap(),
            clone.resolve_daemon_client().await.unwrap()
        ));
        let error = runtime.ensure_daemon_health().await.unwrap_err();
        assert!(!runtime.activate_local_fallback(&error));

        supports_evidence.store(true, Ordering::Release);
        let info = utility::vault_info(&vault, &runtime, utility::VaultInfoParams {})
            .await
            .unwrap();
        assert_eq!(
            info.structured_content.unwrap()["embeddings"]["availability"],
            "unattached"
        );
        assert_eq!(
            std::fs::read(&paths.manifest_path).unwrap(),
            manifest_after_resume
        );
        assert_eq!(
            *methods.lock().unwrap(),
            [
                "health",
                "health",
                "health",
                "health",
                "health",
                "health",
                "vault_status"
            ]
        );
        search::search_semantic(
            &vault,
            search::SearchSemanticParams {
                query: "probe".into(),
                ..Default::default()
            },
            0.25,
            &runtime,
        )
        .await
        .unwrap();
        assert!(!runtime.uses_local_backend());
        assert!(!vault.embeddings_active());
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("semantic recovery must complete without another bootstrap")
            .unwrap();
        assert_eq!(
            std::fs::read(&paths.manifest_path).unwrap(),
            manifest_after_resume
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_health_timeout_recovers_without_local_indexing() {
        use obsidian_mcp::tools::{search, utility};
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let directory = tempfile::tempdir().unwrap();
        let endpoint = directory.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
        let recovered = Arc::new(tokio::sync::Notify::new());
        let server_recovered = Arc::clone(&recovered);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            let mut reader = BufReader::new(stream);
            reader.read_line(&mut line).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            drop(reader);
            server_recovered.notify_one();
            let mut methods = Vec::new();
            for request_index in 0..4 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                let request = if request_index != 0 {
                    crate::test_daemon_rpc::scoped_request(&mut reader, &mut write).await
                } else {
                    crate::test_daemon_rpc::request(&mut reader).await
                };
                let method = request["method"].as_str().unwrap();
                let result = match method {
                    "health" => {
                        json!({"daemon_version":"3.1.0", "daemon_api_version":2, "pid":1, "status":"ok", "uptime_ms":1, "model_name":"probe", "semantic_home":"/tmp/test", "capabilities":["semantic_source_evidence_v1","scoped_indexing_v1"]})
                    }
                    "vault_status" => {
                        json!({"phase":"ready", "ready":true, "indexed_notes":0, "total_notes":0, "pending_notes":0})
                    }
                    "ensure_vault" => {
                        json!({"scope_id":"scope","attachment_id":"holder","vault_id":"test", "ready":true, "watch_enabled":true, "model_name":"probe"})
                    }
                    "search_semantic" => json!({"results":[]}),
                    other => panic!("unexpected request {other}"),
                };
                methods.push(method.to_string());
                let response = json!({"jsonrpc":"2.0", "id":request["id"], "result":result});
                write
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
            methods
        });
        let mut config = test_config();
        config.vault_path = directory.path().join("vault");
        std::fs::create_dir_all(config.vault_path.join(".obsidian")).unwrap();
        config.watch = true;
        config.embeddings = true;
        config.embeddings_model = "not-a-local-model".into();
        let mut runtime_config = runtime_config(SemanticMode::Auto);
        runtime_config.daemon_endpoint_override = Some(endpoint.display().to_string());
        runtime_config.connect_timeout_ms = 50;
        runtime_config.connect_retries = 0;
        let runtime = init_semantic_runtime(&config, &runtime_config).await;
        assert!(runtime.daemon_client.is_some());
        assert!(
            runtime
                .daemon_health_pending
                .load(std::sync::atomic::Ordering::Acquire)
        );
        assert!(!runtime.uses_local_backend());
        let vault = Vault::open_deferred_embeddings(&config).await.unwrap();
        recovered.notified().await;
        let info = utility::vault_info(&vault, &runtime, utility::VaultInfoParams {})
            .await
            .unwrap();
        assert_eq!(
            info.structured_content.unwrap()["embeddings"]["availability"],
            "available"
        );
        let result = search::search_semantic(
            &vault,
            search::SearchSemanticParams {
                query: "probe".into(),
                ..Default::default()
            },
            0.25,
            &runtime,
        )
        .await
        .unwrap();
        assert_eq!(result.structured_content.unwrap()["results"], json!([]));
        assert!(!runtime.uses_local_backend());
        assert!(!vault.embeddings_active());
        assert!(
            !runtime
                .daemon_health_pending
                .load(std::sync::atomic::Ordering::Acquire)
        );
        assert_eq!(
            server.await.unwrap(),
            ["health", "vault_status", "ensure_vault", "search_semantic"]
        );
    }
}
