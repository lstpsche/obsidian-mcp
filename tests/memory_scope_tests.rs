//! Real HTTP reader coverage for audience-bound private memory grants.

#[path = "common/embedding_profiles.rs"]
mod embedding_profiles;
#[path = "common/http_listening.rs"]
mod http_listening;
#[path = "common/http_rpc.rs"]
mod http_rpc;

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use reqwest::Client;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::process::{Child, Command};

const ALICE: &str = "slack-t1-channel-ca";
const BOB: &str = "slack-t1-dm-ub";
const CAROL: &str = "slack-t1-dm-uc";
const DAN: &str = "slack-t1-channel-cd";

#[tokio::test]
async fn private_reader_rejects_shared_semantic_ownership_before_opening_source() {
    for mode in ["auto", "daemon"] {
        let vault = tempfile::tempdir().unwrap();
        let mut command = http_listening::isolated_command(env!("CARGO_BIN_EXE_obsidian-mcp"));
        let output = command
            .arg(vault.path())
            .arg("--http")
            .env(
                "OBSIDIAN_MEMORY_AUTHORIZER_URL",
                "http://127.0.0.1:1/vault/memory/authorize",
            )
            .env("OBSIDIAN_SEMANTIC_MODE", mode)
            .output()
            .await
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("requires OBSIDIAN_SEMANTIC_MODE=local")
        );
        assert!(!vault.path().join(".obsidian-mcp").exists());
    }
}

#[tokio::test]
async fn private_reader_rejects_remote_source_before_connection_or_local_state() {
    let data = tempfile::tempdir().unwrap();
    let mut command = http_listening::isolated_command(env!("CARGO_BIN_EXE_obsidian-mcp"));
    let output = command
        .arg("sftp://unreachable-private-reader.invalid/vault")
        .arg("--http")
        .env(
            "OBSIDIAN_MEMORY_AUTHORIZER_URL",
            "http://127.0.0.1:1/vault/memory/authorize",
        )
        .env("OBSIDIAN_MEMORY_KEY_FILE", data.path().join("missing-key"))
        .env("OBSIDIAN_MCP_DATA", data.path())
        .env("OBSIDIAN_SEMANTIC_MODE", "local")
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires a local vault source"));
    assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);
}

fn policy(token: &str) -> Value {
    let (scope, kind, audience) = match token {
        "alice" | "reflection" => (ALICE, "channel", "CA"),
        "carol" => (CAROL, "dm", "UC"),
        "dan" => (DAN, "channel", "CD"),
        _ => (BOB, "dm", "UB"),
    };
    json!({"version":1,"tenant_id":"bloomer","star_label":"bloom","workspace_id":"T1",
        "audience_kind":kind,"audience_id":audience,"purpose":"conversation","scope_id":scope,
        "allowed_prefixes":[format!("Organize/Work/{scope}/"),format!("Distill/{scope}/index.md")],
        "expires_at":4_000_000_000.0})
}

#[derive(Default)]
struct Authorization {
    requests: AtomicUsize,
    revoked: Mutex<HashSet<String>>,
}

async fn authorize(
    State(state): State<Arc<Authorization>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    state.requests.fetch_add(1, Ordering::SeqCst);
    assert_eq!(headers.get("X-Vault-Key").unwrap(), "local-service-key");
    assert_eq!(body["version"], 1);
    let token = body["token"].as_str().unwrap();
    if !matches!(
        token,
        "alice" | "bob" | "carol" | "dan" | "expired" | "reflection"
    ) || state.revoked.lock().unwrap().contains(token)
    {
        (StatusCode::FORBIDDEN, Json(json!({"error":"denied"})))
    } else {
        let mut scope = policy(token);
        if token == "expired" {
            scope["expires_at"] = json!(0.0);
        }
        if token == "reflection" {
            scope["purpose"] = json!("reflection");
            scope["allowed_prefixes"]
                .as_array_mut()
                .unwrap()
                .push(json!(format!("Capture/chats/{ALICE}/")));
        }
        (StatusCode::OK, Json(scope))
    }
}

struct Reader {
    child: Child,
    authorizer: tokio::task::JoinHandle<()>,
    authorization: Arc<Authorization>,
    vault: TempDir,
    client: Client,
    url: String,
    embedding_api: Option<tokio::task::JoinHandle<()>>,
    provider_inputs: Arc<Mutex<Vec<String>>>,
}

impl Reader {
    async fn start() -> Self {
        Self::start_with_embeddings(false).await
    }

    async fn start_with_embeddings(embeddings: bool) -> Self {
        Self::start_with_notes(embeddings, |_| {}).await
    }

    async fn start_with_notes(embeddings: bool, setup: impl FnOnce(&std::path::Path)) -> Self {
        let vault = tempfile::tempdir().unwrap();
        for (scope, kind, id, secret) in [
            (ALICE, "channel", "CA", "violet-origin"),
            (BOB, "dm", "UB", "saffron-private"),
            (CAROL, "dm", "UC", "carol-private"),
            (DAN, "channel", "CD", "dan-private"),
        ] {
            let dir = vault.path().join(format!("Organize/Work/{scope}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("decision.md"), content(kind, id, secret)).unwrap();
        }
        std::fs::write(
            vault.path().join("shared.md"),
            "# tenant-shared-secret\nShared content requires the shared service.",
        )
        .unwrap();
        let hot = vault.path().join(format!("Distill/{ALICE}"));
        std::fs::create_dir_all(&hot).unwrap();
        std::fs::write(
            hot.join("index.md"),
            content("channel", "CA", "authorized-index"),
        )
        .unwrap();
        for (name, body) in [
            (
                "sensitive",
                content("channel", "CA", "sensitive-provider-secret")
                    .replace("sensitivity: normal", "sensitivity: sensitive"),
            ),
            (
                "inferred",
                content(
                    "channel",
                    "CA",
                    "inferred-provider-secret\n  *   [inferred 2026-11-06] uncertain",
                ),
            ),
            (
                "legacy",
                "# legacy-provider-secret\nMoved without origin metadata.".into(),
            ),
        ] {
            std::fs::write(
                vault
                    .path()
                    .join(format!("Organize/Work/{ALICE}/{name}.md")),
                body,
            )
            .unwrap();
        }
        std::fs::write(
            hot.join("index.md-extra.md"),
            content("channel", "CA", "exact-path-secret"),
        )
        .unwrap();
        let raw = vault.path().join(format!("Capture/chats/{ALICE}"));
        std::fs::create_dir_all(&raw).unwrap();
        std::fs::write(
            raw.join("raw.md"),
            content("channel", "CA", "raw-capture-secret"),
        )
        .unwrap();
        std::fs::write(
            vault
                .path()
                .join(format!("Organize/Work/{ALICE}/mismatched.md")),
            content("dm", "UB", "wrong-origin-secret"),
        )
        .unwrap();
        setup(vault.path());
        let key = vault.path().join("service-key");
        std::fs::write(&key, "local-service-key\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let authorization = Arc::new(Authorization::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/vault/memory/authorize", post(authorize))
            .with_state(authorization.clone());
        let authorizer = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut command: Command =
            http_listening::isolated_command(env!("CARGO_BIN_EXE_obsidian-mcp"));
        command
            .arg(vault.path())
            .args(["--http", "--host", "127.0.0.1", "--port", "0"])
            .env("OBSIDIAN_WATCH", "false")
            .env("OBSIDIAN_EMBEDDINGS", "false")
            .env("OBSIDIAN_SEMANTIC_MODE", "local")
            .env("OBSIDIAN_LOG_LEVEL", "info")
            .env("NO_COLOR", "1")
            .env(
                "OBSIDIAN_MEMORY_AUTHORIZER_URL",
                format!("http://{address}/vault/memory/authorize"),
            )
            .env("OBSIDIAN_MEMORY_KEY_FILE", key)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let provider_inputs = Arc::new(Mutex::new(Vec::new()));
        let embedding_api = if embeddings {
            async fn embed(
                State(inputs): State<Arc<Mutex<Vec<String>>>>,
                Json(body): Json<Value>,
            ) -> Json<Value> {
                let text = body["input"].as_array().unwrap();
                inputs
                    .lock()
                    .unwrap()
                    .extend(text.iter().map(|value| value.as_str().unwrap().to_owned()));
                Json(
                    json!({"data":text.iter().enumerate().map(|(index,_)| json!({"index":index,"embedding":[1.0,0.0]})).collect::<Vec<_>>()}),
                )
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let profile = embedding_profiles::write_api_profile(
                vault.path(),
                port,
                "memory-fixture",
                8192,
                32,
            );
            command
                .env("OBSIDIAN_EMBEDDINGS", "true")
                .env("OBSIDIAN_WATCH", "true")
                .env("OBSIDIAN_EMBEDDING_PROVIDER", "api")
                .env(
                    "OBSIDIAN_EMBEDDING_API_BASE",
                    format!("http://127.0.0.1:{port}/v1"),
                )
                .env("OBSIDIAN_EMBEDDING_API_KEY", "synthetic-provider-key")
                .env("OBSIDIAN_EMBEDDING_API_MODEL", "memory-fixture")
                .env("OBSIDIAN_EMBEDDING_API_PROFILE", profile)
                .env("OBSIDIAN_EMBEDDING_DIM", "2");
            let app = Router::new()
                .route("/v1/embeddings", post(embed))
                .with_state(provider_inputs.clone());
            Some(tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            }))
        } else {
            None
        };
        let mut child = command.spawn().unwrap();
        let address = http_listening::ready(&mut child).await.unwrap();
        Self {
            child,
            authorizer,
            authorization,
            vault,
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap(),
            url: format!("http://{address}"),
            embedding_api,
            provider_inputs,
        }
    }

    fn request(&self, token: &str, method: &str, params: Value) -> reqwest::RequestBuilder {
        http_rpc::request(&self.client, &self.url, method, params, http_rpc::MODERN)
            .bearer_auth(token)
    }
    async fn call(&self, token: &str, name: &str, arguments: Value) -> Value {
        http_rpc::rpc_response(
            self.request(
                token,
                "tools/call",
                json!({"name":name,"arguments":arguments}),
            )
            .send()
            .await
            .unwrap(),
        )
        .await
    }
    async fn stop(mut self) {
        self.child.kill().await.unwrap();
        self.child.wait().await.unwrap();
        self.authorizer.abort();
        if let Some(api) = self.embedding_api {
            api.abort();
        }
    }
}

fn content(kind: &str, id: &str, body: &str) -> String {
    format!(
        "---\nmemory_schema: slack-code/1\nsensitivity: normal\ntenant_id: bloomer\nstar_label: bloom\nworkspace_id: T1\naudience_kind: {kind}\naudience_id: {id}\n---\n# {body}\n\nShared search term launch {body}.\n"
    )
}

#[tokio::test]
async fn private_listings_show_only_directories_with_visible_notes() {
    let reader = Reader::start().await;
    for dir in [
        format!("Organize/Work/{BOB}"),
        "Organize/Work/absent".into(),
    ] {
        for (tool, args) in [
            ("vault_list", json!({"path":dir})),
            ("vault_list", json!({"path":dir,"format":"tree"})),
            ("note_read_many", json!({"dir":dir,"recursive":true})),
        ] {
            let response = reader.call("alice", tool, args).await;
            assert_eq!(response["error"]["code"], -32002, "{response}");
        }
    }
    let folder = "Organize/Work";
    let paths = reader
        .call("alice", "vault_list", json!({"path":folder}))
        .await;
    assert_eq!(
        paths["result"]["structuredContent"]["results"],
        json!([format!("{folder}/{ALICE}")])
    );
    let tree = reader
        .call(
            "alice",
            "vault_list",
            json!({"path":folder,"format":"tree"}),
        )
        .await;
    let output = tree["result"]["structuredContent"]["content"]
        .as_str()
        .unwrap();
    assert!(
        output.contains(ALICE) && output.contains("decision.md"),
        "{tree}"
    );
    assert!(!output.contains(BOB), "{tree}");
    let listing = reader
        .call(
            "alice",
            "vault_list",
            json!({"recursive":true,"glob":"**/decision.md"}),
        )
        .await;
    assert_eq!(
        listing["result"]["structuredContent"]["results"],
        json!([format!("{folder}/{ALICE}/decision.md")])
    );
    reader.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn private_aliases_require_the_requested_path_and_a_unique_authorized_target() {
    let own = format!("Organize/Work/{ALICE}/decision.md");
    let other = format!("Organize/Work/{BOB}/alias.md");
    let outside = format!("Organize/Work/{ALICE}/outside.md");
    let multiple = format!("Organize/Work/{ALICE}/multiple.md");
    let reader = Reader::start_with_notes(false, |root| {
        std::os::unix::fs::symlink(root.join(&own), root.join(&other)).unwrap();
        std::os::unix::fs::symlink(
            root.parent().unwrap().join("ungranted-location"),
            root.join(&outside),
        )
        .unwrap();
        let hidden = root.join("source-with-multiple-names.md");
        std::fs::write(&hidden, content("channel", "CA", "multi-name-body")).unwrap();
        std::fs::hard_link(hidden, root.join(&multiple)).unwrap();
    })
    .await;
    for path in [&other, &outside, &multiple] {
        for (tool, args) in [
            ("note_read", json!({"path":path})),
            ("wikilinks", json!({"query":"outgoing", "path":path})),
        ] {
            let response = reader.call("alice", tool, args).await;
            assert_eq!(
                response["error"]["code"], -32002,
                "{tool} {path} {response}"
            );
            assert!(!response.to_string().contains("ungranted-location"));
        }
        let bulk = reader
            .call("alice", "note_read_many", json!({"paths":[path]}))
            .await;
        let result = &bulk["result"]["structuredContent"];
        assert_eq!(result["notes"], json!([]), "{bulk}");
        assert_eq!(result["skipped"][0]["reason"], "not_found", "{bulk}");
        assert_eq!(result["skipped"][0]["path"], *path, "{bulk}");
    }
    let search = reader
        .call("alice", "search_text", json!({"query":"multiple"}))
        .await;
    assert_eq!(
        search["result"]["structuredContent"]["results"],
        json!([]),
        "{search}"
    );
    reader.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn private_index_never_substitutes_an_alias_for_an_observed_source_key() {
    let reader = Reader::start().await;
    let path = format!("Distill/{ALICE}/index.md");
    let file = reader.vault.path().join(&path);
    std::fs::remove_file(&file).unwrap();
    let raw = reader
        .vault
        .path()
        .join(format!("Capture/chats/{ALICE}/raw.md"));
    std::os::unix::fs::symlink(raw, file).unwrap();
    // The reflection grant allows both spellings for a direct read. This
    // must not add raw Capture bytes to the curated Distill index.
    let direct = reader
        .call("reflection", "note_read", json!({"path":path}))
        .await;
    assert!(
        direct.to_string().contains("raw-capture-secret"),
        "{direct}"
    );
    for (name, args) in [
        ("vault_list", json!({"recursive":true})),
        ("search_text", json!({"query":"capture"})),
        ("search_regex", json!({"pattern":"raw-capture-secret"})),
    ] {
        let response = reader.call("reflection", name, args).await;
        assert!(response.get("result").is_some(), "{response}");
        assert!(!response.to_string().contains(&path), "{response}");
        assert!(
            !response.to_string().contains("raw-capture-secret"),
            "{response}"
        );
    }
    reader.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn private_reads_conceal_targets_until_origin_is_proven() {
    let reader = Reader::start().await;
    let folder = reader.vault.path().join(format!("Organize/Work/{ALICE}"));
    let alias = folder.join("lookup.md");
    let target = folder.join("unverified-origin.md");
    let args = json!({"path":format!("Organize/Work/{ALICE}/lookup.md"), "max_bytes":64});
    let bulk_args = json!({"paths":[args["path"]], "max_bytes":64});
    let absent = reader
        .call("alice", "note_read_many", bulk_args.clone())
        .await;
    assert_eq!(
        absent["result"]["structuredContent"]["skipped"],
        json!([{"path":args["path"], "reason":"not_found"}])
    );
    let missing = reader.call("alice", "note_read", args.clone()).await;
    assert_eq!(missing["error"]["code"], -32002, "{missing}");
    std::os::unix::fs::symlink(&target, &alias).unwrap();
    for state in ["dangling", "loop", "invalid", "oversize", "sensitive"] {
        match state {
            "loop" => std::os::unix::fs::symlink(&alias, &target).unwrap(),
            "invalid" => {
                std::fs::remove_file(&target).unwrap();
                std::fs::write(&target, [0xff]).unwrap();
            }
            "oversize" => std::fs::File::create(&target)
                .unwrap()
                .set_len(16 * 1024 * 1024 + 1)
                .unwrap(),
            "sensitive" => std::fs::write(&target, content("dm", "UB", "private")).unwrap(),
            _ => {}
        }
        let denied = reader.call("alice", "note_read", args.clone()).await;
        assert_eq!(denied["error"], missing["error"], "{state} {denied}");
        let bulk = reader
            .call("alice", "note_read_many", bulk_args.clone())
            .await;
        assert_eq!(bulk["result"], absent["result"], "{state} {bulk}");
    }
    let raw = content("channel", "CA", "approved");
    std::fs::write(&target, &raw).unwrap();
    let canonical = format!("Organize/Work/{ALICE}/unverified-origin.md");
    let large = reader.call("alice", "note_read_many", bulk_args).await;
    assert_eq!(
        large["result"]["structuredContent"]["skipped"],
        json!([{"path":canonical,"reason":"byte_limit"}])
    );
    let fits = reader
        .call(
            "alice",
            "note_read_many",
            json!({"paths":[args["path"]],"max_bytes":raw.len()}),
        )
        .await;
    assert_eq!(
        fits["result"]["structuredContent"]["notes"],
        json!([{"path":canonical,"content":raw}])
    );
    reader.stop().await;
}

#[tokio::test]
async fn private_vault_info_omits_host_paths_and_source_configuration() {
    let reader = Reader::start().await;
    let response = reader.call("alice", "vault_info", json!({})).await;
    let result = &response["result"]["structuredContent"];
    assert_eq!(result["total_notes"], 2, "{response}");
    for key in ["vault_path", "mcp_data_dir", "exclude_patterns", "source"] {
        assert!(result.get(key).is_none(), "{key}: {result}");
    }
    assert!(result["embeddings"]["status"].is_null());
    reader.stop().await;
}

#[tokio::test]
async fn private_graph_resolves_only_against_visible_paths() {
    let reader = Reader::start_with_notes(false, |root| {
        std::fs::write(
            root.join(format!("Distill/{ALICE}/index.md")),
            content("channel", "CA", "[[decision]] [[reference]] [[unknown]]"),
        )
        .unwrap();
        std::fs::write(
            root.join(format!("Organize/Work/{BOB}/reference.md")),
            content("dm", "UB", "other audience"),
        )
        .unwrap();
    })
    .await;
    let path = format!("Distill/{ALICE}/index.md");
    let outgoing = reader
        .call(
            "alice",
            "wikilinks",
            json!({"query":"outgoing","path":path}),
        )
        .await;
    let links = outgoing["result"]["structuredContent"]["results"]
        .as_array()
        .unwrap();
    for target in ["reference", "unknown"] {
        assert!(
            links
                .iter()
                .any(|link| link["target"] == target && link["resolved_path"].is_null()),
            "{outgoing}"
        );
    }
    let decision = format!("Organize/Work/{ALICE}/decision.md");
    assert!(links.iter().any(|link| link["resolved_path"] == decision));
    let backlinks = reader
        .call(
            "alice",
            "wikilinks",
            json!({"query":"backlinks","path":decision}),
        )
        .await;
    assert_eq!(
        backlinks["result"]["structuredContent"]["results"][0]["source_path"],
        path
    );
    reader.stop().await;
}

#[tokio::test]
async fn private_search_charges_only_visible_snippets() {
    let reader = Reader::start_with_notes(false, |root| {
        std::fs::write(
            root.join(format!("Organize/Work/{BOB}/dense.md")),
            content("dm", "UB", "private") + &"violet ".repeat(16_385),
        )
        .unwrap();
    })
    .await;
    for (name, mut args) in [
        ("search_text", json!({"query":"violet","context_length":1})),
        (
            "search_regex",
            json!({"pattern":"violet","context_length":1}),
        ),
    ] {
        let visible = reader.call("alice", name, args.clone()).await;
        let hits = visible["result"]["structuredContent"]["results"]
            .as_array()
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["matches"].as_array().unwrap().len(), 2);

        let rejected = reader.call("bob", name, args.clone()).await;
        assert_eq!(rejected["error"]["data"]["code"], "search_result_limit");
        assert!(!rejected.to_string().contains("dense.md"));
        let mut grouped_args = args.clone();
        grouped_args["group_matches"] = json!(true);
        let grouped = reader.call("bob", name, grouped_args.clone()).await;
        assert_eq!(grouped["error"], rejected["error"]);
        grouped_args["context_length"] = json!(100);
        let grouped = reader.call("alice", name, grouped_args).await;
        let selected = &grouped["result"]["structuredContent"]["results"];
        assert_eq!(selected.as_array().unwrap().len(), 1);
        assert_eq!(selected[0]["path"], hits[0]["path"]);
        assert_eq!(selected[0]["score"], hits[0]["score"]);
        assert_eq!(
            selected[0]["matches"][0]["also"].as_array().unwrap().len(),
            1
        );
        args["max_matches_per_file"] = json!(1);
        let selected = reader.call("bob", name, args).await;
        let matches = &selected["result"]["structuredContent"]["results"][0]["matches"];
        assert_eq!(matches.as_array().unwrap().len(), 1);
    }
    reader.stop().await;
}

#[tokio::test]
async fn private_lexical_scores_ignore_other_audiences() {
    let baseline = Reader::start().await;
    let expanded = Reader::start_with_notes(false, |root| {
        for n in 0..12 {
            std::fs::write(
                root.join(format!("Organize/Work/{BOB}/other-{n}.md")),
                content("dm", "UB", "violet violet violet"),
            )
            .unwrap();
        }
    })
    .await;
    for args in [
        json!({"query":"violet","context_length":0}),
        json!({"query":"violet","fields":["body"]}),
        json!({"query":"violat","fuzzy":true}),
    ] {
        let first = baseline.call("alice", "search_text", args.clone()).await;
        let second = expanded.call("alice", "search_text", args.clone()).await;
        let hits = &first["result"]["structuredContent"]["results"];
        assert_eq!(hits.as_array().unwrap().len(), 1, "{args} {first}");
        assert_eq!(second["result"]["structuredContent"]["results"], *hits);
    }
    baseline.stop().await;
    expanded.stop().await;
}

#[tokio::test]
async fn every_private_read_surface_is_scoped_and_revocation_is_immediate() {
    let server = Reader::start().await;
    let health: Value = serde_json::from_str(
        &server
            .client
            .get(format!("{}/health", server.url))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(health["memory_scope_v1"], true);
    assert_eq!(health["memory_authorization_required"], true);
    assert!(server.provider_inputs.lock().unwrap().is_empty());
    for token in ["", "unknown", "expired"] {
        assert_eq!(
            server
                .request(token, "tools/list", json!({}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let own = server
        .call(
            "alice",
            "note_read",
            json!({"path":format!("Organize/Work/{ALICE}/decision.md")}),
        )
        .await;
    assert!(own.to_string().contains("violet-origin"), "{own}");
    let bulk = server
        .call(
            "alice",
            "note_read_many",
            json!({"paths":[
                format!("Organize/Work/{BOB}/decision.md"),
                format!("Organize/Work/{ALICE}/sensitive.md"),
                format!("Organize/Work/{ALICE}/decision.md")
            ]}),
        )
        .await;
    assert!(bulk.get("error").is_none(), "{bulk}");
    let bulk_text = bulk.to_string();
    assert!(bulk_text.contains("violet-origin"), "{bulk}");
    for forbidden in ["saffron-private", "sensitive-provider-secret"] {
        assert!(!bulk_text.contains(forbidden), "{bulk}");
    }
    let capture_path = format!("Capture/chats/{ALICE}/raw.md");
    let denied_capture = server
        .call("alice", "note_read", json!({"path":capture_path}))
        .await;
    assert_eq!(denied_capture["error"]["code"], -32002);
    let reflection_capture = server
        .call("reflection", "note_read", json!({"path":capture_path}))
        .await;
    assert!(
        reflection_capture
            .to_string()
            .contains("raw-capture-secret")
    );
    for (tool, args) in [
        (
            "vault_list",
            json!({"recursive":true,"include_metadata":true}),
        ),
        ("search_text", json!({"query":"launch","max_results":1})),
        (
            "search_text",
            json!({"query":"launch","max_results":1,"fuzzy":true,"fields":["body"]}),
        ),
        ("search_regex", json!({"pattern":"launch"})),
        (
            "search_metadata",
            json!({"type":"frontmatter","field":"tenant_id","value":"bloomer"}),
        ),
        ("note_read_many", json!({"dir":"","recursive":true})),
        ("wikilinks", json!({"query":"orphans"})),
        ("vault_info", json!({})),
    ] {
        let result = server.call("alice", tool, args).await;
        assert!(result.get("error").is_none(), "{tool}: {result}");
        assert_ne!(result["result"]["isError"], true, "{tool}: {result}");
        let text = result.to_string();
        for forbidden in [
            BOB,
            "saffron-private",
            "raw-capture-secret",
            "wrong-origin-secret",
            "exact-path-secret",
            "sensitive-provider-secret",
            "inferred-provider-secret",
            "legacy-provider-secret",
            "carol-private",
            "dan-private",
            "tenant-shared-secret",
        ] {
            assert!(
                !text.contains(forbidden),
                "{tool} leaked {forbidden}: {text}"
            );
        }
    }
    for path in [
        format!("Organize/Work/{ALICE}/decision.md"),
        format!("Distill/{ALICE}/index.md"),
    ] {
        let result = server.call("bob", "note_read", json!({"path":path})).await;
        assert_eq!(result["error"]["code"], -32002, "{result}");
        assert!(!result.to_string().contains("violet-origin"));
    }
    let sensitive = server
        .call(
            "alice",
            "note_read",
            json!({"path":format!("Organize/Work/{ALICE}/sensitive.md")}),
        )
        .await;
    assert_eq!(sensitive["error"]["code"], -32002);
    assert!(!sensitive.to_string().contains("sensitive-provider-secret"));
    for (token, own_scope) in [
        ("alice", ALICE),
        ("bob", BOB),
        ("carol", CAROL),
        ("dan", DAN),
    ] {
        for scope in [ALICE, BOB, CAROL, DAN] {
            let result = server
                .call(
                    token,
                    "note_read",
                    json!({"path":format!("Organize/Work/{scope}/decision.md")}),
                )
                .await;
            assert_eq!(
                result.get("error").is_some(),
                scope != own_scope,
                "{token}: {result}"
            );
        }
    }
    let tools = http_rpc::rpc_response(
        server
            .request("alice", "tools/list", json!({}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(tools["result"]["ttlMs"], 0);
    assert_eq!(tools["result"]["cacheScope"], "private");
    assert!(
        !tools.to_string().contains("note_write"),
        "scoped reader must reject mutations even with default-full server config"
    );
    let mutation = server.call("alice", "note_write", json!({"path":format!("Organize/Work/{ALICE}/decision.md"),"content":"unexpected mutation"})).await;
    assert!(
        mutation.get("error").is_some() || mutation["result"]["isError"] == true,
        "{mutation}"
    );
    assert!(
        std::fs::read_to_string(
            server
                .vault
                .path()
                .join(format!("Organize/Work/{ALICE}/decision.md"))
        )
        .unwrap()
        .contains("violet-origin")
    );
    server
        .authorization
        .revoked
        .lock()
        .unwrap()
        .insert("alice".into());
    assert_eq!(
        server
            .request("alice", "tools/list", json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let other = server
        .call(
            "bob",
            "note_read",
            json!({"path":format!("Organize/Work/{BOB}/decision.md")}),
        )
        .await;
    assert!(other.to_string().contains("saffron-private"));
    server.authorizer.abort();
    assert_eq!(
        server
            .request("bob", "tools/list", json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    server.stop().await;
}

#[cfg(feature = "embeddings-api")]
#[tokio::test]
async fn private_provider_never_receives_raw_sensitive_inferred_or_unclassified_documents() {
    let server = Reader::start_with_notes(true, |root| {
        let own = root.join(format!("Organize/Work/{ALICE}"));
        let signed = content("channel", "CA", "violet-origin")
            .replace("memory_schema:", "code: header-only-value\nmemory_schema:");
        std::fs::write(own.join("decision.md"), format!("\u{feff}{signed}")).unwrap();
        let wrong = content("dm", "UB", "wrong-signed-origin");
        std::fs::write(own.join("wrong.md"), format!("\u{feff}{wrong}")).unwrap();
        std::fs::write(
            own.join("invalid.md"),
            "\u{feff}---\nbad: [\n---\ninvalid-signed-origin",
        )
        .unwrap();
        #[cfg(unix)]
        {
            let hidden = root.join("aliased-source.md");
            std::fs::write(
                &hidden,
                content("channel", "CA", "hardlink-provider-secret"),
            )
            .unwrap();
            std::fs::hard_link(&hidden, own.join("duplicate.md")).unwrap();
        }
    })
    .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = server
                .client
                .get(format!("{}/health", server.url))
                .send()
                .await
                .unwrap();
            let health: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
            if health["embeddings_phase"] == "ready" {
                assert_eq!(health["notes"], 5, "{health}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let inputs = server.provider_inputs.lock().unwrap().join("\n");
    for allowed in ["violet-origin", "saffron-private", "authorized-index"] {
        assert!(inputs.contains(allowed), "missing {allowed}: {inputs}");
    }
    for forbidden in [
        "raw-capture-secret",
        "hardlink-provider-secret",
        "header-only-value",
        "wrong-signed-origin",
        "invalid-signed-origin",
        "wrong-origin-secret",
        "exact-path-secret",
        "sensitive-provider-secret",
        "inferred-provider-secret",
        "legacy-provider-secret",
        "tenant-shared-secret",
    ] {
        assert!(
            !inputs.contains(forbidden),
            "provider received {forbidden}: {inputs}"
        );
    }
    let result = server
        .call(
            "alice",
            "search_semantic",
            json!({"query":"launch","top_k":1,"include_content":true}),
        )
        .await;
    assert!(result.get("error").is_none(), "{result}");
    assert!(!result.to_string().contains("saffron-private"), "{result}");
    let own_path = server
        .vault
        .path()
        .join(format!("Organize/Work/{ALICE}/decision.md"));
    std::fs::write(
        &own_path,
        format!(
            "\u{feff}{}",
            content("channel", "CA", "transition-provider-secret")
        )
        .replace("sensitivity: normal", "sensitivity: sensitive"),
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = server
                .client
                .get(format!("{}/health", server.url))
                .send()
                .await
                .unwrap();
            let health: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
            if health["notes"] == 4 && health["embeddings_pending_notes"] == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        !server
            .provider_inputs
            .lock()
            .unwrap()
            .join("\n")
            .contains("transition-provider-secret")
    );
    std::fs::write(
        &own_path,
        content("channel", "CA", "permitted-provider-update"),
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !server
            .provider_inputs
            .lock()
            .unwrap()
            .join("\n")
            .contains("permitted-provider-update")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    server.stop().await;
}

#[tokio::test]
async fn source_metadata_changes_and_legacy_sessions_cannot_cross_audiences() {
    let server = Reader::start().await;
    let request = http_rpc::request(
        &server.client,
        &server.url,
        "initialize",
        json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"scope-fixture","version":"1"}}),
        "2025-11-25",
    );
    let response = request.bearer_auth("alice").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let session = response.headers()["Mcp-Session-Id"]
        .to_str()
        .unwrap()
        .to_owned();
    let _ = http_rpc::rpc_response(response).await;
    let initialized = server
        .client
        .post(format!("{}/mcp", server.url))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("Mcp-Protocol-Version", "2025-11-25")
        .header("Mcp-Session-Id", &session)
        .bearer_auth("alice")
        .body(json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(initialized.status(), StatusCode::ACCEPTED);
    let own_session_read = http_rpc::rpc_response(
        http_rpc::request(
            &server.client,
            &server.url,
            "tools/call",
            json!({"name":"note_read","arguments":{"path":format!("Organize/Work/{ALICE}/decision.md")}}),
            "2025-11-25",
        )
        .header("Mcp-Session-Id", &session)
        .bearer_auth("alice")
        .send()
        .await
        .unwrap(),
    )
    .await;
    assert!(
        own_session_read.to_string().contains("violet-origin"),
        "{own_session_read}"
    );
    let borrowed = http_rpc::request(
        &server.client,
        &server.url,
        "tools/list",
        json!({}),
        "2025-11-25",
    )
    .header("Mcp-Session-Id", &session)
    .bearer_auth("bob")
    .send()
    .await
    .unwrap();
    assert_eq!(borrowed.status(), StatusCode::NOT_FOUND);
    std::fs::write(
        server
            .vault
            .path()
            .join(format!("Organize/Work/{ALICE}/decision.md")),
        content("dm", "UB", "changed-origin-secret"),
    )
    .unwrap();
    for tool in ["note_read", "note_inspect"] {
        let denied = server
            .call(
                "alice",
                tool,
                json!({"path":format!("Organize/Work/{ALICE}/decision.md")}),
            )
            .await;
        assert_eq!(denied["error"]["code"], -32002, "{denied}");
        assert!(!denied.to_string().contains("changed-origin-secret"));
    }
    let listing = server
        .call("alice", "vault_list", json!({"recursive":true}))
        .await;
    assert!(!listing.to_string().contains("decision.md"));
    server
        .authorization
        .revoked
        .lock()
        .unwrap()
        .insert("alice".into());
    let revoked = http_rpc::request(
        &server.client,
        &server.url,
        "tools/list",
        json!({}),
        "2025-11-25",
    )
    .header("Mcp-Session-Id", &session)
    .bearer_auth("alice")
    .send()
    .await
    .unwrap();
    assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);
    server.stop().await;
}

#[tokio::test]
async fn ambiguous_private_headers_are_rejected_before_authorization() {
    let server = Reader::start().await;
    let request = || server.request("alice", "tools/list", json!({}));
    for malformed in [
        request().header("Authorization", "Bearer bob"),
        server.request("alice,bob", "tools/list", json!({})),
    ] {
        let response = malformed.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    for malformed in [
        request()
            .header("Mcp-Session-Id", "a")
            .header("Mcp-Session-Id", "b"),
        request().header("Mcp-Session-Id", "a,b"),
        request().header("Mcp-Session-Id", "a b"),
        request().header("Mcp-Session-Id", ""),
        request().header("Mcp-Session-Id", b"a\xff".as_slice()),
    ] {
        let response = malformed.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(server.authorization.requests.load(Ordering::SeqCst), 0);
    assert_eq!(request().send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(server.authorization.requests.load(Ordering::SeqCst), 1);
    server.stop().await;
}
