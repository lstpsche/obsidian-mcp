//! Shared test utilities for unit tests across vault and tool modules.

use std::path::Path;

use rmcp::model::CallToolResult;

use crate::access::ReadScope;
use crate::config::{Config, ToolFilter};

thread_local! {
    pub(crate) static EXACT_FILE_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static NAME_LOOKUP_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static INDEX_DIRECTORY_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn count_io(counter: &'static std::thread::LocalKey<std::cell::Cell<usize>>) {
    counter.set(counter.get() + 1);
}

pub(crate) fn private_scope(scope_id: &str, granted: &str) -> ReadScope {
    ReadScope {
        version: 1,
        tenant_id: "tenant".into(),
        star_label: "star".into(),
        workspace_id: "T1".into(),
        audience_kind: "dm".into(),
        audience_id: "U1".into(),
        purpose: "conversation".into(),
        scope_id: scope_id.into(),
        allowed_prefixes: vec![format!("{granted}/")],
        expires_at: 4_000_000_000.0,
    }
}

pub fn test_config(vault_root: &Path) -> Config {
    Config {
        vault_path: vault_root.to_path_buf(),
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
        tool_filter: ToolFilter::Full,
        mcp_data_dir: None,
        exclude_patterns: vec![],
    }
}

pub fn tantivy_config(vault_root: &Path) -> Config {
    Config {
        vault_path: vault_root.to_path_buf(),
        watch: false,
        log_level: "error".into(),
        transport: crate::config::Transport::Stdio,
        http_host: crate::config::DEFAULT_HTTP_HOST,
        http_port: crate::config::DEFAULT_HTTP_PORT,
        tantivy: true,
        embeddings: false,
        embeddings_model: String::new(),
        hybrid_alpha: 0.25,
        embedding_provider: None,
        tool_filter: ToolFilter::Full,
        mcp_data_dir: None,
        exclude_patterns: vec![],
    }
}

pub fn create_test_vault(dir: &Path) {
    std::fs::create_dir_all(dir.join(".obsidian")).unwrap();
}

pub fn extract_text(result: &CallToolResult) -> &str {
    result.content[0]
        .as_text()
        .expect("expected text content")
        .text
        .as_str()
}

pub fn read_http_request_headers(stream: &mut std::net::TcpStream) {
    use std::io::Read;

    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .expect("request timeout should be set");
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        let mut byte = [0_u8; 1];
        stream.read_exact(&mut byte).expect("request should arrive");
        request.push(byte[0]);
        assert!(request.len() <= 4096, "request headers should be bounded");
    }
}
