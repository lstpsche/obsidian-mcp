//! Periodic note tool — unified handler for daily, weekly, monthly, quarterly, yearly notes.

use jiff::civil::Date;
use rmcp::model::{CallToolResult, ErrorCode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::models::NotePeriod;
use crate::vault::Vault;

fn parse_date(date_str: &str) -> Result<Date, rmcp::ErrorData> {
    Date::strptime("%Y-%m-%d", date_str).map_err(|_| {
        rmcp::ErrorData::new(
            ErrorCode::INVALID_PARAMS,
            format!("Invalid date '{date_str}'; expected YYYY-MM-DD"),
            None::<serde_json::Value>,
        )
    })
}

#[derive(Deserialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct PeriodicParams {
    /// Action to perform: `"get"` (read note content), `"create"` (create from template or custom content), or `"list"` (list recent notes).
    pub action: String,
    /// Period type: daily, weekly, monthly, quarterly, yearly.
    pub period: NotePeriod,
    /// ISO date (YYYY-MM-DD). Defaults to today. Used by `"get"` and `"create"`.
    #[serde(default)]
    pub date: Option<String>,
    /// Custom content; overrides template expansion. Only used by `"create"`.
    #[serde(default)]
    pub content: Option<String>,
    /// Maximum number of notes to return (default: 10). Only used by `"list"`.
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
#[schemars(extend("type" = "object"))]
pub(super) enum PeriodicOutput {
    Get {
        content: String,
    },
    Create {
        path: std::path::PathBuf,
        message: String,
    },
    List {
        results: Vec<PeriodicEntry>,
    },
}

#[derive(Serialize, JsonSchema)]
pub(super) struct PeriodicEntry {
    /// Filename stem in the configured periodic-note date format.
    date: String,
    path: std::path::PathBuf,
}

pub async fn periodic(
    vault: &Vault,
    params: PeriodicParams,
) -> Result<CallToolResult, rmcp::ErrorData> {
    match params.action.to_ascii_lowercase().as_str() {
        "get" => {
            let date = params.date.map(|s| parse_date(&s)).transpose()?;
            let content = vault
                .get_periodic_note(&params.period, date)
                .await
                .map_err(|error| periodic_error(vault, error))?;
            super::output::with_text(
                &PeriodicOutput::Get {
                    content: content.clone(),
                },
                content,
            )
        }
        "create" => {
            let date = params.date.map(|s| parse_date(&s)).transpose()?;
            let path = vault
                .create_periodic_note(&params.period, date, params.content.as_deref())
                .await
                .map_err(|error| periodic_error(vault, error))?;
            let message = format!("Created: {}", path.display());
            super::output::with_text(
                &PeriodicOutput::Create {
                    path,
                    message: message.clone(),
                },
                message,
            )
        }
        "list" => {
            let limit = params.limit.unwrap_or(10);
            let paths = vault
                .list_recent_periodic_notes(&params.period, limit)
                .await
                .map_err(|error| periodic_error(vault, error))?;

            let items: Vec<PeriodicEntry> = paths
                .into_iter()
                .map(|p| {
                    let date = crate::vault::path::logical_file_stem(&p)
                        .unwrap_or_default()
                        .to_string();
                    PeriodicEntry { path: p, date }
                })
                .collect();

            let text = serde_json::to_string_pretty(&items).map_err(|e| {
                rmcp::ErrorData::new(
                    ErrorCode::INTERNAL_ERROR,
                    e.to_string(),
                    None::<serde_json::Value>,
                )
            })?;
            super::output::with_text(&PeriodicOutput::List { results: items }, text)
        }
        other => Err(rmcp::ErrorData::new(
            ErrorCode::INVALID_PARAMS,
            format!("Unknown action '{other}'. Valid values: \"get\", \"create\", \"list\""),
            None::<serde_json::Value>,
        )),
    }
}

fn periodic_error(vault: &Vault, error: crate::error::VaultError) -> rmcp::ErrorData {
    if vault.is_authenticated()
        && matches!(
            error,
            crate::error::VaultError::InvalidPath(_)
                | crate::error::VaultError::OutsideVault(_)
                | crate::error::VaultError::InvalidDateFormat { .. }
        )
    {
        return rmcp::ErrorData::new(
            ErrorCode::INVALID_REQUEST,
            "Periodic note configuration cannot be used by this client; contact the vault owner",
            Some(serde_json::json!({"code": "periodic_configuration"})),
        );
    }
    error.into()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_helpers::{create_test_vault, extract_text, test_config};

    fn setup_daily_config(dir: &std::path::Path) {
        create_test_vault(dir);
        let daily_dir = dir.join("Daily");
        fs::create_dir_all(&daily_dir).unwrap();
        fs::write(
            dir.join(".obsidian/daily-notes.json"),
            r#"{"format":"YYYY-MM-DD","folder":"Daily"}"#,
        )
        .unwrap();
    }

    #[test]
    fn periodic_dates_require_a_complete_valid_calendar_day() {
        assert_eq!(
            parse_date("2024-02-29").unwrap(),
            jiff::civil::date(2024, 2, 29)
        );
        for invalid in ["2023-02-29", "2024-04-31", "2024-01", "2024-01-01T10:00:00"] {
            assert_eq!(
                parse_date(invalid).unwrap_err().code,
                ErrorCode::INVALID_PARAMS
            );
        }
    }

    #[tokio::test]
    async fn unknown_action_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        setup_daily_config(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = periodic(
            &vault,
            PeriodicParams {
                action: "destroy".into(),
                ..Default::default()
            },
        )
        .await;
        let err = result.unwrap_err();
        assert!(err.message.contains("Unknown action"));
        assert!(err.message.contains("destroy"));
    }

    #[tokio::test]
    async fn action_is_case_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        setup_daily_config(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = periodic(
            &vault,
            PeriodicParams {
                action: "LIST".into(),
                ..Default::default()
            },
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn list_returns_empty_array() {
        let dir = tempfile::tempdir().unwrap();
        setup_daily_config(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let result = periodic(
            &vault,
            PeriodicParams {
                action: "list".into(),
                limit: Some(5),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let items: Vec<serde_json::Value> = serde_json::from_str(extract_text(&result)).unwrap();
        assert!(items.is_empty());
    }

    async fn assert_list_rejects_folder(dir: &std::path::Path, period: NotePeriod) {
        let vault = Vault::open(&test_config(dir)).await.unwrap();
        let err = periodic(
            &vault,
            PeriodicParams {
                action: "list".into(),
                period,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
    }

    #[tokio::test]
    async fn list_rejects_outside_core_daily_folder() {
        let parent = tempfile::tempdir().unwrap();
        let vault_dir = parent.path().join("vault");
        let outside = parent.path().join("outside");
        create_test_vault(&vault_dir);
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("2026-01-15.md"), "outside note").unwrap();

        for folder in ["../outside".to_string(), outside.to_str().unwrap().into()] {
            fs::write(
                vault_dir.join(".obsidian/daily-notes.json"),
                serde_json::json!({"format": "YYYY-MM-DD", "folder": folder}).to_string(),
            )
            .unwrap();
            assert_list_rejects_folder(&vault_dir, NotePeriod::Daily).await;
        }
    }

    #[tokio::test]
    async fn list_rejects_outside_plugin_folders_for_every_period() {
        let parent = tempfile::tempdir().unwrap();
        let vault_dir = parent.path().join("vault");
        let outside = parent.path().join("outside");
        create_test_vault(&vault_dir);
        fs::create_dir(&outside).unwrap();
        for filename in [
            "2026-01-15.md",
            "2026-W03.md",
            "2026-01.md",
            "2026-Q1.md",
            "2026.md",
        ] {
            fs::write(outside.join(filename), "outside note").unwrap();
        }
        let plugin_dir = vault_dir.join(".obsidian/plugins/periodic-notes");
        fs::create_dir_all(&plugin_dir).unwrap();

        for (period, legacy_key, calendar_key) in [
            (NotePeriod::Daily, "daily", "day"),
            (NotePeriod::Weekly, "weekly", "week"),
            (NotePeriod::Monthly, "monthly", "month"),
            (NotePeriod::Quarterly, "quarterly", "quarter"),
            (NotePeriod::Yearly, "yearly", "year"),
        ] {
            for folder in ["../outside".to_string(), outside.to_str().unwrap().into()] {
                let entry = serde_json::json!({"enabled": true, "folder": folder});
                for config in [
                    serde_json::json!({(legacy_key): entry.clone()}),
                    serde_json::json!({"calendarSets": [{(calendar_key): entry.clone()}]}),
                ] {
                    fs::write(plugin_dir.join("data.json"), config.to_string()).unwrap();
                    assert_list_rejects_folder(&vault_dir, period.clone()).await;
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_rejects_configured_folder_symlink_outside_vault() {
        let parent = tempfile::tempdir().unwrap();
        let vault_dir = parent.path().join("vault");
        let outside = parent.path().join("outside");
        create_test_vault(&vault_dir);
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("2026-01-15.md"), "outside note").unwrap();
        std::os::unix::fs::symlink(&outside, vault_dir.join("Daily")).unwrap();
        fs::write(
            vault_dir.join(".obsidian/daily-notes.json"),
            r#"{"format":"YYYY-MM-DD","folder":"Daily"}"#,
        )
        .unwrap();

        assert_list_rejects_folder(&vault_dir, NotePeriod::Daily).await;
    }

    #[tokio::test]
    async fn create_then_get() {
        let dir = tempfile::tempdir().unwrap();
        setup_daily_config(dir.path());
        let vault = Vault::open(&test_config(dir.path())).await.unwrap();

        let msg = periodic(
            &vault,
            PeriodicParams {
                action: "create".into(),
                date: Some("2026-01-15".into()),
                content: Some("hello periodic".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(extract_text(&msg).contains("Created"));

        let content = periodic(
            &vault,
            PeriodicParams {
                action: "get".into(),
                date: Some("2026-01-15".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(extract_text(&content).contains("hello periodic"));
    }
}
