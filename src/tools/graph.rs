//! Backlink, outgoing-link, and graph traversal tools.

use std::path::{Path, PathBuf};

use rmcp::model::{CallToolResult, ErrorCode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::models::NoteMetadata;
use crate::vault::Vault;
use crate::vault::index::VaultIndex;

// ── param struct ────────────────────────────────────────────────────

/// Parameters for the `wikilinks` tool.
#[derive(Debug, Deserialize, JsonSchema, Default)]
pub struct WikilinksParams {
    /// Query type: `"backlinks"`, `"outgoing"`, `"broken"`, or `"orphans"`.
    pub query: String,
    /// Note path (relative to vault root). Required for `"backlinks"` and `"outgoing"`, optional for `"broken"`, unused for `"orphans"`.
    pub path: Option<String>,
}

// ── response types ──────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct BacklinkSource {
    /// Path of the note that contains links to the target.
    pub source_path: PathBuf,
    /// The specific wikilinks in this note that point to the target.
    pub links: Vec<BacklinkRef>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct BacklinkRef {
    /// Raw wikilink text, e.g. `[[note#heading|alias]]`.
    pub raw: String,
    /// 0-based line number where the link appears.
    pub line: usize,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct OutgoingLink {
    /// Raw wikilink text.
    pub raw: String,
    /// Link target (note name or path).
    pub target: String,
    /// Path of the resolved note, or `null` if no unique indexed note matches.
    pub resolved_path: Option<PathBuf>,
    /// Heading fragment, if present.
    pub heading: Option<String>,
    /// Block reference, if present.
    pub block_ref: Option<String>,
    /// Display alias, if present.
    pub alias: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct BrokenLink {
    /// Path of the note containing the unresolved link.
    pub source_path: PathBuf,
    /// Raw wikilink text.
    pub link_raw: String,
    /// Unresolved target.
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OrphanStatus {
    /// Note has no inbound links and no outbound wikilinks at all.
    NoLinks,
    /// Note has no inbound links and no resolvable outbound links,
    /// but it does contain unresolved outgoing wikilinks.
    BrokenOutgoingOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct OrphanNoteEntry {
    /// Path of the disconnected note.
    pub path: PathBuf,
    /// Why this note is disconnected from the resolvable graph.
    pub status: OrphanStatus,
    /// Unresolved outgoing targets in this note (empty for `no_links`).
    pub broken_targets: Vec<String>,
}

// ── handler functions ───────────────────────────────────────────────

pub(super) type WikilinksOutput = super::output::Results<WikilinkEntries>;

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub(super) enum WikilinkEntries {
    Backlinks(Vec<BacklinkSource>),
    Outgoing(Vec<OutgoingLink>),
    Broken(Vec<BrokenLink>),
    Orphans(Vec<OrphanNoteEntry>),
}

/// Query an authorized view of the vault's wikilink graph.
pub async fn wikilinks(
    vault: &Vault,
    params: WikilinksParams,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let path = params.path.as_deref().map(Path::new);
    let required_path = || {
        path.ok_or_else(|| {
            rmcp::ErrorData::new(
                ErrorCode::INVALID_PARAMS,
                format!("'path' is required for query '{}'", params.query),
                None::<serde_json::Value>,
            )
        })
    };
    let entries = if params.query.eq_ignore_ascii_case("backlinks") {
        vault.with_indexed_note(required_path()?, backlinks).await?
    } else if params.query.eq_ignore_ascii_case("outgoing") {
        vault.with_indexed_note(required_path()?, outgoing).await?
    } else if params.query.eq_ignore_ascii_case("broken") {
        if let Some(path) = path {
            vault
                .with_indexed_note(path, |index, note| broken(index, [note]))
                .await?
        } else {
            vault
                .with_catalog_index(|index| Ok(broken(index, index.notes().values())))
                .await?
        }
    } else if params.query.eq_ignore_ascii_case("orphans") {
        vault.with_catalog_index(|index| Ok(orphans(index))).await?
    } else {
        return Err(rmcp::ErrorData::new(
            ErrorCode::INVALID_PARAMS,
            format!(
                "Unknown query '{}'. Valid values: \"backlinks\", \"outgoing\", \"broken\", \"orphans\"",
                params.query
            ),
            None::<serde_json::Value>,
        ));
    };
    super::output::results(entries)
}

fn backlinks(index: &VaultIndex, note: &NoteMetadata) -> WikilinkEntries {
    let mut sources = index.backlinks_to(&note.path);
    sources.sort_unstable_by_key(|source| source.path.as_os_str());
    let result = sources
        .into_iter()
        .map(|source| {
            let links = source
                .links
                .iter()
                .filter(|link| {
                    index
                        .resolve_link(&link.target)
                        .is_some_and(|resolved| resolved.as_os_str() == note.path.as_os_str())
                })
                .map(|link| BacklinkRef {
                    raw: link.raw.clone(),
                    line: link.line,
                })
                .collect();
            BacklinkSource {
                source_path: source.path.clone(),
                links,
            }
        })
        .collect();
    WikilinkEntries::Backlinks(result)
}

fn outgoing(index: &VaultIndex, note: &NoteMetadata) -> WikilinkEntries {
    let result = note
        .links
        .iter()
        .map(|link| OutgoingLink {
            raw: link.raw.clone(),
            target: link.target.clone(),
            resolved_path: index.resolve_link(&link.target),
            heading: link.heading.clone(),
            block_ref: link.block_ref.clone(),
            alias: link.alias.clone(),
        })
        .collect();
    WikilinkEntries::Outgoing(result)
}

fn broken<'a>(
    index: &'a VaultIndex,
    notes: impl IntoIterator<Item = &'a NoteMetadata>,
) -> WikilinkEntries {
    let mut result = Vec::new();
    for note in notes {
        result.extend(index.unresolved_links(note).map(|link| BrokenLink {
            source_path: note.path.clone(),
            link_raw: link.raw.clone(),
            target: link.target.clone(),
        }));
    }
    // Preserve source order within each file.
    result.sort_by(|a, b| a.source_path.as_os_str().cmp(b.source_path.as_os_str()));
    WikilinkEntries::Broken(result)
}

fn orphans(index: &VaultIndex) -> WikilinkEntries {
    let mut disconnected = Vec::new();
    'notes: for note in index.notes().values() {
        if index.backlink_count(&note.path) != 0 {
            continue;
        }
        let mut broken_targets = Vec::new();
        for link in &note.links {
            if link.target.is_empty() {
                continue;
            }
            if index.resolve_link(&link.target).is_some() {
                continue 'notes;
            }
            broken_targets.push(link.target.clone());
        }
        broken_targets.sort_unstable();
        broken_targets.dedup();
        disconnected.push(OrphanNoteEntry {
            path: note.path.clone(),
            status: if broken_targets.is_empty() {
                OrphanStatus::NoLinks
            } else {
                OrphanStatus::BrokenOutgoingOnly
            },
            broken_targets,
        });
    }
    disconnected.sort_unstable_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));
    WikilinkEntries::Orphans(disconnected)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_helpers::{extract_text, test_config};
    use unicode_normalization::UnicodeNormalization;

    fn create_test_vault(dir: &Path) {
        crate::test_helpers::create_test_vault(dir);

        std::fs::write(dir.join("a.md"), "# A\n\nLinks to [[b]] and [[c]].\n").unwrap();
        std::fs::write(dir.join("b.md"), "# B\n\nLinks back to [[a]].\n").unwrap();
        std::fs::write(dir.join("c.md"), "# C\n\nLinks to [[a#heading|alias]].\n").unwrap();
        std::fs::write(
            dir.join("d.md"),
            "# D\n\nLinks to [[nonexistent]] and [[a]].\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("broken_only.md"),
            "# Broken Only\n\nLinks to [[still_missing]].\n",
        )
        .unwrap();
        std::fs::write(dir.join("orphan.md"), "# Orphan\n\nNo links here.\n").unwrap();
    }

    fn backlinks_params(path: &str) -> WikilinksParams {
        WikilinksParams {
            query: "backlinks".into(),
            path: Some(path.into()),
        }
    }

    fn outgoing_params(path: &str) -> WikilinksParams {
        WikilinksParams {
            query: "outgoing".into(),
            path: Some(path.into()),
        }
    }

    fn broken_params(path: Option<&str>) -> WikilinksParams {
        WikilinksParams {
            query: "broken".into(),
            path: path.map(Into::into),
        }
    }

    fn orphans_params() -> WikilinksParams {
        WikilinksParams {
            query: "orphans".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn private_graph_reads_each_visible_note_once_per_view() {
        use crate::test_helpers::{EXACT_FILE_OPENS, private_scope};

        let dir = tempfile::tempdir().unwrap();
        let scope_id = "slack-t1-dm-u1";
        let granted = format!("Organize/Work/{scope_id}");
        let folder = dir.path().join(&granted);
        std::fs::create_dir_all(&folder).unwrap();
        let origin = "---\nmemory_schema: slack-code/1\nsensitivity: normal\ntenant_id: tenant\n\
                      star_label: star\nworkspace_id: T1\naudience_kind: dm\naudience_id: U1\n---\n";
        std::fs::write(
            folder.join("a.md"),
            format!("{origin}{}", "[[b]] ".repeat(128)),
        )
        .unwrap();
        std::fs::write(folder.join("b.md"), format!("{origin}# B\n")).unwrap();
        let vault = Vault::open(&test_config(dir.path()))
            .await
            .unwrap()
            .with_read_scope(private_scope(scope_id, &granted))
            .unwrap();

        EXACT_FILE_OPENS.set(0);
        let result = wikilinks(&vault, orphans_params()).await.unwrap();
        assert_eq!(extract_text(&result), "[]");
        assert_eq!(EXACT_FILE_OPENS.get(), 2);

        EXACT_FILE_OPENS.set(0);
        let result = wikilinks(&vault, backlinks_params(&format!("{granted}/b.md")))
            .await
            .unwrap();
        let sources: Vec<serde_json::Value> = serde_json::from_str(extract_text(&result)).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0]["links"].as_array().unwrap().len(), 128);
        // The explicit note also needs one read to authorize the requested path.
        assert_eq!(EXACT_FILE_OPENS.get(), 3);
    }

    #[tokio::test]
    async fn backlinks_returns_correct_sources_and_refs() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(&vault, backlinks_params("a.md")).await.unwrap();
        let text = extract_text(&result);
        let backlinks: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();

        let source_paths: Vec<&str> = backlinks
            .iter()
            .filter_map(|bl| bl["source_path"].as_str())
            .collect();
        assert!(source_paths.contains(&"b.md"));
        assert!(source_paths.contains(&"c.md"));
        assert!(source_paths.contains(&"d.md"));

        let b_entry = backlinks
            .iter()
            .find(|bl| bl["source_path"] == "b.md")
            .unwrap();
        let b_links = b_entry["links"].as_array().unwrap();
        assert_eq!(b_links.len(), 1);
        assert!(b_links[0]["raw"].as_str().unwrap().contains("[[a]]"));
    }

    #[tokio::test]
    async fn backlinks_accept_canonically_equivalent_unicode_path() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let composed = "02_База-знаний/Сущности/lic1c.md";
        let decomposed: String = composed.nfd().collect();
        let disk_path = PathBuf::from(&decomposed);
        std::fs::create_dir_all(dir.path().join(disk_path.parent().unwrap())).unwrap();
        std::fs::write(dir.path().join(&disk_path), "# License\n").unwrap();
        std::fs::write(
            dir.path().join("source.md"),
            "# Source\n\nLinks to [[02_База-знаний/Сущности/lic1c]].\n",
        )
        .unwrap();
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(&vault, backlinks_params(composed)).await.unwrap();
        let text = extract_text(&result);
        let backlinks: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();

        assert!(
            backlinks
                .iter()
                .any(|entry| entry["source_path"] == "source.md")
        );
    }

    #[tokio::test]
    async fn backlinks_nonexistent_note_errors() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        assert!(
            wikilinks(&vault, backlinks_params("nonexistent.md"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn backlinks_note_with_none_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(&vault, backlinks_params("orphan.md"))
            .await
            .unwrap();
        let text = extract_text(&result);
        let backlinks: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert!(backlinks.is_empty());
    }

    #[tokio::test]
    async fn backlinks_missing_path_errors() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(
            &vault,
            WikilinksParams {
                query: "backlinks".into(),
                path: None,
            },
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn outgoing_links_with_resolved_paths() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(&vault, outgoing_params("a.md")).await.unwrap();
        let text = extract_text(&result);
        let links: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert_eq!(links.len(), 2);

        let b_link = links.iter().find(|l| l["target"] == "b").unwrap();
        assert_eq!(b_link["resolved_path"], "b.md");

        let c_link = links.iter().find(|l| l["target"] == "c").unwrap();
        assert_eq!(c_link["resolved_path"], "c.md");
    }

    #[tokio::test]
    async fn outgoing_links_broken_shown_as_null() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(&vault, outgoing_params("d.md")).await.unwrap();
        let text = extract_text(&result);
        let links: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();

        let broken = links.iter().find(|l| l["target"] == "nonexistent").unwrap();
        assert!(broken["resolved_path"].is_null());

        let resolved = links.iter().find(|l| l["target"] == "a").unwrap();
        assert_eq!(resolved["resolved_path"], "a.md");
    }

    #[tokio::test]
    async fn outgoing_links_include_heading_and_alias() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(&vault, outgoing_params("c.md")).await.unwrap();
        let text = extract_text(&result);
        let links: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0]["target"], "a");
        assert_eq!(links[0]["heading"], "heading");
        assert_eq!(links[0]["alias"], "alias");
        assert_eq!(links[0]["resolved_path"], "a.md");
    }

    #[tokio::test]
    async fn outgoing_links_nonexistent_note_errors() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        assert!(
            wikilinks(&vault, outgoing_params("nonexistent.md"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn broken_links_vault_wide() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(&vault, broken_params(None)).await.unwrap();
        let text = extract_text(&result);
        let broken: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert!(!broken.is_empty());
        assert!(broken.iter().any(|bl| bl["target"] == "nonexistent"));
        assert!(broken.iter().any(|bl| bl["source_path"] == "d.md"));
    }

    #[tokio::test]
    async fn broken_links_single_note_with_broken() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(&vault, broken_params(Some("d.md")))
            .await
            .unwrap();
        let text = extract_text(&result);
        let broken: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert_eq!(broken.len(), 1);
        assert_eq!(broken[0]["target"], "nonexistent");
    }

    #[tokio::test]
    async fn broken_links_single_note_without_broken() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(&vault, broken_params(Some("a.md")))
            .await
            .unwrap();
        let text = extract_text(&result);
        let broken: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        assert!(broken.is_empty());
    }

    #[tokio::test]
    async fn broken_links_nonexistent_note_errors() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        assert!(
            wikilinks(&vault, broken_params(Some("nonexistent.md")))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn orphan_notes_detected() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(&vault, orphans_params()).await.unwrap();
        let text = extract_text(&result);
        let orphans: Vec<OrphanNoteEntry> = serde_json::from_str(text).unwrap();

        let orphan_entry = orphans
            .iter()
            .find(|entry| entry.path == Path::new("orphan.md"))
            .expect("expected orphan.md in orphans");
        assert_eq!(orphan_entry.status, OrphanStatus::NoLinks);

        let broken_only_entry = orphans
            .iter()
            .find(|entry| entry.path == Path::new("broken_only.md"))
            .expect("expected broken_only.md in orphans");
        assert_eq!(broken_only_entry.status, OrphanStatus::BrokenOutgoingOnly);
        assert!(
            broken_only_entry
                .broken_targets
                .iter()
                .any(|target| target == "still_missing")
        );

        assert!(!orphans.iter().any(|entry| entry.path == Path::new("a.md")));
        assert!(!orphans.iter().any(|entry| entry.path == Path::new("b.md")));
        assert!(!orphans.iter().any(|entry| entry.path == Path::new("c.md")));
    }

    #[tokio::test]
    async fn orphan_notes_exclude_notes_with_outgoing_links() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(&vault, orphans_params()).await.unwrap();
        let text = extract_text(&result);
        let orphans: Vec<OrphanNoteEntry> = serde_json::from_str(text).unwrap();
        assert!(!orphans.iter().any(|entry| entry.path == Path::new("d.md")));
    }

    #[tokio::test]
    async fn graph_queries_preserve_repeated_refs_and_classify_disconnected_sources_once() {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in [
            ("z.md", "[[target]] [[target#topic|link]] [[missing]]"),
            ("a.md", "[[target]]"),
            ("target.md", "[[missing]]"),
            ("self.md", "[[self]]"),
            ("anchors.md", "[[#topic]] [[#^block]]"),
            ("lost.md", "[[zzz]] [[aaa]] [[zzz|alias]] [[#here]]"),
        ] {
            std::fs::write(dir.path().join(name), body).unwrap();
        }
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();
        let refs = wikilinks(&vault, backlinks_params("target.md"))
            .await
            .unwrap();
        let refs: serde_json::Value = serde_json::from_str(extract_text(&refs)).unwrap();
        assert_eq!(refs[0]["source_path"], "a.md");
        assert_eq!(refs[1]["source_path"], "z.md");
        assert_eq!(refs[1]["links"].as_array().unwrap().len(), 2);

        let bad = wikilinks(&vault, broken_params(None)).await.unwrap();
        let bad: Vec<serde_json::Value> = serde_json::from_str(extract_text(&bad)).unwrap();
        assert_eq!(
            bad.iter()
                .map(|link| link["link_raw"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "[[zzz]]",
                "[[aaa]]",
                "[[zzz|alias]]",
                "[[missing]]",
                "[[missing]]"
            ]
        );
        let lost = wikilinks(&vault, orphans_params()).await.unwrap();
        let lost: Vec<OrphanNoteEntry> = serde_json::from_str(extract_text(&lost)).unwrap();
        assert_eq!(lost.len(), 2);
        assert_eq!(lost[0].path, Path::new("anchors.md"));
        assert_eq!(lost[0].status, OrphanStatus::NoLinks);
        assert_eq!(lost[1].path, Path::new("lost.md"));
        assert_eq!(lost[1].broken_targets, ["aaa", "zzz"]);
    }

    #[tokio::test]
    async fn wikilinks_invalid_query() {
        let dir = tempfile::tempdir().unwrap();
        create_test_vault(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = wikilinks(
            &vault,
            WikilinksParams {
                query: "invalid".into(),
                ..Default::default()
            },
        )
        .await;
        assert!(result.is_err());
    }
}
