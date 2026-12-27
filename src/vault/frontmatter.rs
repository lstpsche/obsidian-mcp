//! YAML frontmatter parsing, serialization, and field-level manipulation.

use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde_yaml::{Mapping, Value as YamlValue};

use crate::error::{VaultError, VaultResult};

/// Keep a leading UTF-8 signature separate from Markdown and all edits.
pub(super) fn split_bom(content: &str) -> (&str, &str) {
    match content.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", content),
    }
}

/// Extract raw frontmatter string from markdown content.
/// Returns `None` if no frontmatter block exists.
/// Returns `(yaml_str, body_start_byte_offset)`.
pub fn extract_raw_frontmatter(content: &str) -> Option<(&str, usize)> {
    let (_, markdown) = split_bom(content);
    let rest = markdown
        .strip_prefix("---\n")
        .or_else(|| markdown.strip_prefix("---\r\n"))?;
    let after_open = content.len() - rest.len();
    let mut pos = 0;

    loop {
        let remaining = &rest[pos..];
        let line_end = remaining.find('\n');

        let line = match line_end {
            Some(end) => &remaining[..end],
            None => remaining,
        };

        if line.trim_end_matches('\r') == "---" {
            let yaml_str = &content[after_open..after_open + pos];
            let body_start = match line_end {
                Some(end) => after_open + pos + end + 1,
                None => content.len(),
            };
            return Some((yaml_str, body_start));
        }

        pos += line_end? + 1;
    }
}

/// Both insert positions meet the delimiter when a note ends at its closing
/// `---` without a line break. Keep the same CR handling as the delimiter parser.
pub(super) fn checked_body_start(content: &str, inserted: &str) -> VaultResult<usize> {
    let Some((_, start)) = extract_raw_frontmatter(content) else {
        return Ok(split_bom(content).0.len());
    };
    if start == content.len() && !content.ends_with('\n') {
        let next = inserted.trim_start_matches('\r');
        if !next.is_empty() && !next.starts_with('\n') {
            return Err(VaultError::InvalidSourceRange(
                "Start inserted content with a line break to keep the closing frontmatter delimiter on its own line.".into(),
            ));
        }
    }
    Ok(start)
}

/// Validate the complete result before either a native append or a remote rewrite.
pub(super) fn checked_append(mut content: String, suffix: &str) -> VaultResult<String> {
    if !content.ends_with('\n') {
        checked_body_start(&content, suffix)?;
    }
    content.push_str(suffix);
    parse_frontmatter(&content)?;
    Ok(content)
}

/// Start of the Markdown body in the raw bytes, after any signature and properties.
pub(super) fn body_start(content: &str) -> usize {
    extract_raw_frontmatter(content)
        .map_or_else(|| split_bom(content).0.len(), |(_, offset)| offset)
}

/// Get the body content (everything after the UTF-8 signature and frontmatter).
pub fn get_body(content: &str) -> &str {
    &content[body_start(content)..]
}

/// Parse frontmatter YAML into a `serde_json::Value` (JSON object).
/// Returns `None` if no frontmatter exists, `Err` on malformed YAML.
///
/// Callers with file-path context should map `VaultError::Other` into
/// `VaultError::FrontmatterParse` via `.map_err()`.
pub fn parse_frontmatter(content: &str) -> VaultResult<Option<serde_json::Value>> {
    let (yaml_str, _) = match extract_raw_frontmatter(content) {
        Some(v) => v,
        None => return Ok(None),
    };

    if yaml_str.trim().is_empty() {
        return Ok(Some(serde_json::Value::Object(serde_json::Map::new())));
    }

    let value: serde_json::Value = serde_yaml::from_str(yaml_str).map_err(yaml_parse_error)?;

    match &value {
        serde_json::Value::Object(_) => Ok(Some(value)),
        other => Err(VaultError::Other(format!(
            "Frontmatter must be a YAML mapping, got {}",
            json_type_name(other),
        ))),
    }
}

pub(crate) fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Array(_) => "array",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Null => "null",
        serde_json::Value::Object(_) => "object",
    }
}

/// Shared helper: extract a string list from a frontmatter field.
/// Handles YAML arrays, single strings (comma-separated), and other scalars.
fn extract_string_list(frontmatter: &serde_json::Value, key: &str) -> Vec<String> {
    let Some(val) = frontmatter.get(key) else {
        return Vec::new();
    };

    match val {
        serde_json::Value::Array(arr) => arr
            .iter()
            .filter_map(|v| match v {
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Null => None,
                other => Some(other.to_string()),
            })
            .collect(),
        serde_json::Value::String(s) => s
            .split(',')
            .map(|part| part.trim().to_string())
            .filter(|part| !part.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// Extract tags from frontmatter. Handles both:
///   `tags: [a, b]`  and  `tags:\n  - a\n  - b`
pub fn extract_frontmatter_tags(frontmatter: &serde_json::Value) -> Vec<String> {
    extract_string_list(frontmatter, "tags")
}

/// Extract aliases from frontmatter.
pub fn extract_aliases(frontmatter: &serde_json::Value) -> Vec<String> {
    extract_string_list(frontmatter, "aliases")
}

fn yaml_parse_error(error: serde_yaml::Error) -> VaultError {
    VaultError::Other(format!("Frontmatter YAML parse error: {error}"))
}

pub(super) fn yaml_write_error(error: serde_yaml::Error) -> VaultError {
    VaultError::Other(format!("Cannot serialize frontmatter: {error}"))
}

/// Read names as strings, just like the JSON view, but keep YAML values.
/// A JSON round trip would turn nonfinite numbers into literal nulls.
pub(super) fn editable_frontmatter(content: &str) -> serde_yaml::Result<Option<(Mapping, &str)>> {
    struct Fields;
    impl<'de> Visitor<'de> for Fields {
        type Value = Mapping;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a YAML mapping with unique property names")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Mapping, A::Error> {
            let mut fields = Mapping::new();
            while let Some(key) = map.next_key::<String>()? {
                if fields.contains_key(key.as_str()) {
                    return Err(de::Error::custom("duplicate frontmatter property name"));
                }
                fields.insert(YamlValue::String(key), map.next_value()?);
            }
            Ok(fields)
        }
    }

    let Some((raw, body_start)) = extract_raw_frontmatter(content) else {
        return Ok(None);
    };
    let fields = if raw.trim().is_empty() {
        Mapping::new()
    } else {
        serde_yaml::Deserializer::from_str(raw).deserialize_map(Fields)?
    };
    Ok(Some((fields, &content[body_start..])))
}

// YAML serialization can collapse distinct nested names in the JSON view.
// For example, an unquoted False becomes false beside an existing 'false'.
fn has_string_keys(value: &YamlValue) -> bool {
    match value {
        YamlValue::Mapping(map) => map.iter().all(|(k, v)| k.is_string() && has_string_keys(v)),
        YamlValue::Sequence(items) => items.iter().all(has_string_keys),
        _ => true,
    }
}

pub(super) fn render_edited_content(
    bom: &str,
    fields: &Mapping,
    body: &str,
) -> VaultResult<String> {
    if !fields.values().all(has_string_keys) {
        return Err(VaultError::Other(
            "Quote non-string keys in nested YAML mappings before editing frontmatter".into(),
        ));
    }
    let yaml = serde_yaml::to_string(fields).map_err(yaml_write_error)?;
    Ok(format!("{bom}---\n{yaml}---\n{body}"))
}

/// Set a field in frontmatter. If frontmatter doesn't exist, creates it.
/// Returns the modified full file content.
pub fn set_frontmatter_field(
    content: &str,
    key: &str,
    value: serde_json::Value,
) -> VaultResult<String> {
    let (bom, markdown) = split_bom(content);
    let (mut fields, body) = editable_frontmatter(content)
        .map_err(yaml_parse_error)?
        .unwrap_or_else(|| (Mapping::new(), markdown));
    fields.insert(
        YamlValue::String(key.to_owned()),
        serde_yaml::to_value(value).map_err(yaml_write_error)?,
    );
    render_edited_content(bom, &fields, body)
}

/// Remove a field from frontmatter. Returns the modified full file content.
/// Returns content unchanged if field doesn't exist or no frontmatter.
pub fn remove_frontmatter_field(content: &str, key: &str) -> VaultResult<String> {
    let Some((mut fields, body)) = editable_frontmatter(content).map_err(yaml_parse_error)? else {
        return Ok(content.to_string());
    };
    if fields.shift_remove(key).is_none() {
        return Ok(content.to_string());
    }

    let (bom, _) = split_bom(content);
    if fields.is_empty() {
        // Keep body text from becoming a signature or a second set of properties.
        if (bom.is_empty() && body.starts_with('\u{feff}'))
            || extract_raw_frontmatter(body).is_some()
        {
            return Ok(format!("{bom}---\n---\n{body}"));
        }
        Ok(format!("{bom}{body}"))
    } else {
        render_edited_content(bom, &fields, body)
    }
}

/// Rebuild full file content from frontmatter value + body.
pub fn rebuild_content(frontmatter: Option<&serde_json::Value>, body: &str) -> String {
    match frontmatter {
        Some(fm) if fm.as_object().is_some_and(|m| !m.is_empty()) => {
            match serde_yaml::to_string(fm) {
                Ok(yaml) => {
                    let (bom, markdown) = split_bom(body);
                    format!("{bom}---\n{yaml}---\n{markdown}")
                }
                Err(e) => {
                    tracing::warn!("Failed to serialize frontmatter, dropping it: {e}");
                    body.to_string()
                }
            }
        }
        _ => body.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ── extract_raw_frontmatter ──────────────────────────────────────

    #[test]
    fn extract_no_frontmatter() {
        assert!(extract_raw_frontmatter("# Just a heading\n").is_none());
    }

    #[test]
    fn bom_is_only_an_encoding_signature_at_byte_zero() {
        let body = "# Café\r\n\u{feff}text";
        for newline in ["\n", "\r\n"] {
            let header = format!("\u{feff}---{newline}key: val{newline}---{newline}");
            let content = format!("{header}{body}");
            let (yaml, offset) = extract_raw_frontmatter(&content).unwrap();
            assert_eq!(yaml, format!("key: val{newline}"));
            assert_eq!(offset, header.len());
            assert_eq!(checked_body_start(&content, "start").unwrap(), offset);
            assert_eq!(get_body(&content), body);
            let after = set_frontmatter_field(&content, "key", json!("new")).unwrap();
            assert!(after.starts_with("\u{feff}---\n"));
            assert_eq!(
                parse_frontmatter(&after).unwrap(),
                Some(json!({"key": "new"}))
            );
            assert_eq!(
                remove_frontmatter_field(&after, "key").unwrap(),
                format!("\u{feff}{body}")
            );
            for prefix in [" ", "\u{feff}", "\n"] {
                assert!(extract_raw_frontmatter(&format!("{prefix}{content}")).is_none());
            }
        }
        assert!(checked_body_start("\u{feff}---\nkey: val\n---", "text").is_err());
    }

    #[test]
    fn bom_stays_first_when_adding_frontmatter_or_body_text() {
        let content = "\u{feff}# Title\n";
        assert_eq!(get_body(content), "# Title\n");
        assert_eq!(get_body("\u{feff}\u{feff}text"), "\u{feff}text");
        let added = set_frontmatter_field(content, "key", json!("val")).unwrap();
        assert_eq!(added, "\u{feff}---\nkey: val\n---\n# Title\n");
        assert_eq!(rebuild_content(Some(&json!({"key":"val"})), content), added);
        assert_eq!(
            checked_body_start(content, "text\n").unwrap(),
            '\u{feff}'.len_utf8()
        );
        assert_eq!(remove_frontmatter_field(&added, "key").unwrap(), content);

        let embedded = "---\nkey: val\n---\n\u{feff}text";
        let removed = remove_frontmatter_field(embedded, "key").unwrap();
        assert_eq!(get_body(&removed), "\u{feff}text");
        assert_eq!(removed, "---\n---\n\u{feff}text");
    }

    #[test]
    fn extract_empty_frontmatter() {
        let content = "---\n---\n";
        let (yaml, body_start) = extract_raw_frontmatter(content).unwrap();
        assert_eq!(yaml, "");
        assert_eq!(&content[body_start..], "");
    }

    #[test]
    fn extract_empty_frontmatter_with_body() {
        let content = "---\n---\nbody";
        let (yaml, body_start) = extract_raw_frontmatter(content).unwrap();
        assert_eq!(yaml, "");
        assert_eq!(&content[body_start..], "body");
    }

    #[test]
    fn extract_standard_frontmatter() {
        let content = "---\ntags: [a, b]\ntitle: Hello\n---\n# Body\n";
        let (yaml, body_start) = extract_raw_frontmatter(content).unwrap();
        assert_eq!(yaml, "tags: [a, b]\ntitle: Hello\n");
        assert_eq!(&content[body_start..], "# Body\n");
    }

    #[test]
    fn extract_frontmatter_only_no_trailing_newline() {
        let content = "---\ntags: [a]\n---";
        let (yaml, body_start) = extract_raw_frontmatter(content).unwrap();
        assert_eq!(yaml, "tags: [a]\n");
        assert_eq!(body_start, content.len());
        assert_eq!(&content[body_start..], "");
    }

    #[test]
    fn extract_crlf_frontmatter() {
        let content = "---\r\ntags: [a]\r\n---\r\nbody";
        let (yaml, body_start) = extract_raw_frontmatter(content).unwrap();
        assert_eq!(yaml, "tags: [a]\r\n");
        assert_eq!(&content[body_start..], "body");
    }

    #[test]
    fn extract_no_closing_delimiter() {
        assert!(extract_raw_frontmatter("---\ntags: [a]\n").is_none());
    }

    #[test]
    fn extract_four_dashes_not_frontmatter() {
        assert!(extract_raw_frontmatter("----\ntags: [a]\n---\n").is_none());
    }

    #[test]
    fn extract_delimiter_with_trailing_space_not_matched() {
        assert!(extract_raw_frontmatter("--- \ntags: [a]\n---\n").is_none());
    }

    #[test]
    fn extract_hr_in_body_not_confused() {
        let content = "---\ntitle: Test\n---\nSome text\n\n---\n\nMore text\n";
        let (yaml, body_start) = extract_raw_frontmatter(content).unwrap();
        assert_eq!(yaml, "title: Test\n");
        assert_eq!(&content[body_start..], "Some text\n\n---\n\nMore text\n");
    }

    // ── get_body ─────────────────────────────────────────────────────

    #[test]
    fn body_with_frontmatter() {
        assert_eq!(get_body("---\na: 1\n---\nbody"), "body");
    }

    #[test]
    fn body_without_frontmatter() {
        assert_eq!(get_body("just text"), "just text");
    }

    #[test]
    fn body_empty_after_frontmatter() {
        assert_eq!(get_body("---\na: 1\n---\n"), "");
    }

    // ── parse_frontmatter ────────────────────────────────────────────

    #[test]
    fn parse_no_frontmatter() {
        assert_eq!(parse_frontmatter("# Title").unwrap(), None);
    }

    #[test]
    fn parse_empty_frontmatter() {
        let result = parse_frontmatter("---\n---\n").unwrap().unwrap();
        assert_eq!(result, json!({}));
    }

    #[test]
    fn parse_standard_frontmatter() {
        let content = "---\ntags:\n  - rust\n  - mcp\ntitle: Hello\n---\nbody";
        let fm = parse_frontmatter(content).unwrap().unwrap();
        assert_eq!(fm["tags"], json!(["rust", "mcp"]));
        assert_eq!(fm["title"], json!("Hello"));
    }

    #[test]
    fn parse_various_value_types() {
        let content = "---\ncount: 42\nactive: true\ntags: [a, b]\n---\n";
        let fm = parse_frontmatter(content).unwrap().unwrap();
        assert_eq!(fm["count"], json!(42));
        assert_eq!(fm["active"], json!(true));
        assert_eq!(fm["tags"], json!(["a", "b"]));
    }

    #[test]
    fn parse_malformed_yaml() {
        let content = "---\n[invalid yaml\n---\nbody";
        assert!(parse_frontmatter(content).is_err());
    }

    #[test]
    fn parse_non_mapping_yaml_array() {
        let content = "---\n- a\n- b\n---\nbody";
        let err = parse_frontmatter(content).unwrap_err();
        assert!(err.to_string().contains("array"));
    }

    #[test]
    fn parse_non_mapping_yaml_scalar() {
        let content = "---\njust a string\n---\nbody";
        let err = parse_frontmatter(content).unwrap_err();
        assert!(err.to_string().contains("string"));
    }

    // ── extract_frontmatter_tags ─────────────────────────────────────

    #[test]
    fn tags_from_array() {
        let fm = json!({"tags": ["rust", "mcp"]});
        assert_eq!(extract_frontmatter_tags(&fm), vec!["rust", "mcp"]);
    }

    #[test]
    fn tags_from_comma_string() {
        let fm = json!({"tags": "rust, mcp, tools"});
        assert_eq!(extract_frontmatter_tags(&fm), vec!["rust", "mcp", "tools"]);
    }

    #[test]
    fn tags_missing_key() {
        let fm = json!({"title": "Hello"});
        assert!(extract_frontmatter_tags(&fm).is_empty());
    }

    #[test]
    fn tags_with_non_string_elements() {
        let fm = json!({"tags": [42, "rust", true, null]});
        let tags = extract_frontmatter_tags(&fm);
        assert_eq!(tags, vec!["42", "rust", "true"]);
    }

    // ── extract_aliases ──────────────────────────────────────────────

    #[test]
    fn aliases_from_array() {
        let fm = json!({"aliases": ["server", "mcp-server"]});
        assert_eq!(extract_aliases(&fm), vec!["server", "mcp-server"]);
    }

    #[test]
    fn aliases_from_comma_string() {
        let fm = json!({"aliases": "server, mcp-server"});
        assert_eq!(extract_aliases(&fm), vec!["server", "mcp-server"]);
    }

    #[test]
    fn aliases_missing() {
        assert!(extract_aliases(&json!({})).is_empty());
    }

    // ── set_frontmatter_field ────────────────────────────────────────

    #[test]
    fn set_field_in_existing_frontmatter() {
        let content = "---\ntags:\n- a\n---\nbody";
        let result = set_frontmatter_field(content, "title", json!("Hello")).unwrap();
        let fm = parse_frontmatter(&result).unwrap().unwrap();
        assert_eq!(fm["title"], json!("Hello"));
        assert_eq!(fm["tags"], json!(["a"]));
        assert_eq!(get_body(&result), "body");
    }

    #[test]
    fn set_field_creates_frontmatter() {
        let content = "just body";
        let result = set_frontmatter_field(content, "title", json!("Hello")).unwrap();
        let fm = parse_frontmatter(&result).unwrap().unwrap();
        assert_eq!(fm["title"], json!("Hello"));
        assert_eq!(get_body(&result), "just body");
    }

    #[test]
    fn set_field_overwrites_existing() {
        let content = "---\ntitle: Old\n---\nbody";
        let result = set_frontmatter_field(content, "title", json!("New")).unwrap();
        let fm = parse_frontmatter(&result).unwrap().unwrap();
        assert_eq!(fm["title"], json!("New"));
    }

    #[test]
    fn edits_keep_nonfinite_yaml_numbers_despite_their_null_json_view() {
        let content = "---\nstatus: old\nlimits: [.inf, -.inf, .NaN, null]\n---\nbody\r\n";
        assert_eq!(
            parse_frontmatter(content).unwrap().unwrap()["limits"],
            json!([null, null, null, null])
        );
        for result in [
            set_frontmatter_field(content, "status", json!("new")).unwrap(),
            remove_frontmatter_field(content, "status").unwrap(),
        ] {
            let (raw, _) = extract_raw_frontmatter(&result).unwrap();
            let yaml: serde_yaml::Value = serde_yaml::from_str(raw).unwrap();
            let limits = &yaml["limits"];
            assert_eq!(limits[0].as_f64(), Some(f64::INFINITY));
            assert_eq!(limits[1].as_f64(), Some(f64::NEG_INFINITY));
            assert!(limits[2].as_f64().unwrap().is_nan());
            assert!(limits[3].is_null());
            assert_eq!(get_body(&result), "body\r\n");
        }
    }

    #[test]
    fn edits_reject_duplicate_properties_and_ambiguous_nested_keys() {
        for fields in [
            "owner: old\nowner: new",
            "2026: year\n'2026': age",
            "nested: [{False: Feb, 'false': June}]",
        ] {
            let content = format!("---\nstatus: old\n{fields}\n---\nbody");
            assert!(set_frontmatter_field(&content, "status", json!("new")).is_err());
            assert!(remove_frontmatter_field(&content, "status").is_err());
        }
    }

    // ── remove_frontmatter_field ─────────────────────────────────────

    #[test]
    fn remove_existing_field() {
        let content = "---\ntags:\n- a\ntitle: Hello\n---\nbody";
        let result = remove_frontmatter_field(content, "tags").unwrap();
        let fm = parse_frontmatter(&result).unwrap().unwrap();
        assert!(fm.get("tags").is_none());
        assert_eq!(fm["title"], json!("Hello"));
        assert_eq!(get_body(&result), "body");
    }

    #[test]
    fn remove_nonexistent_field() {
        let content = "---\ntags:\n- a\n---\nbody";
        let result = remove_frontmatter_field(content, "missing").unwrap();
        assert_eq!(result, content);
    }

    #[test]
    fn remove_last_field_strips_frontmatter() {
        let content = "---\ntags:\n- a\n---\nbody";
        let result = remove_frontmatter_field(content, "tags").unwrap();
        assert_eq!(result, "body");
        assert!(parse_frontmatter(&result).unwrap().is_none());
    }

    #[test]
    fn removing_the_last_field_does_not_promote_body_text_to_properties() {
        let body = "---\r\nrole: example\r\n---\r\nUnrelated text\r\n";
        let content = format!("---\r\nstatus: old\r\n---\r\n{body}");
        let result = remove_frontmatter_field(&content, "status").unwrap();
        assert_eq!(get_body(&result), body);
        assert_eq!(parse_frontmatter(&result).unwrap(), Some(json!({})));
    }

    #[test]
    fn remove_from_no_frontmatter() {
        let content = "just body";
        let result = remove_frontmatter_field(content, "tags").unwrap();
        assert_eq!(result, "just body");
    }

    // ── rebuild_content ──────────────────────────────────────────────

    #[test]
    fn rebuild_with_frontmatter() {
        let fm = json!({"title": "Hello"});
        let result = rebuild_content(Some(&fm), "body\n");
        assert!(result.starts_with("---\n"));
        assert!(result.ends_with("---\nbody\n"));
        assert!(result.contains("title:"));
    }

    #[test]
    fn rebuild_no_frontmatter() {
        assert_eq!(rebuild_content(None, "body"), "body");
    }

    #[test]
    fn rebuild_empty_frontmatter_returns_body() {
        assert_eq!(rebuild_content(Some(&json!({})), "body"), "body");
    }

    // ── roundtrip ────────────────────────────────────────────────────

    #[test]
    fn roundtrip_preserves_body_exactly() {
        let body = "\n# Heading\n\nSome text with **bold** and `code`.\n\n- list item\n";
        let content = format!("---\ntags:\n- rust\n---\n{body}");

        let fm = parse_frontmatter(&content).unwrap().unwrap();
        let rebuilt = rebuild_content(Some(&fm), get_body(&content));

        assert_eq!(get_body(&rebuilt), body);
    }

    #[test]
    fn roundtrip_set_then_remove_restores_body() {
        let original = "just the body\nwith multiple lines\n";
        let with_field = set_frontmatter_field(original, "title", json!("Test")).unwrap();
        let restored = remove_frontmatter_field(&with_field, "title").unwrap();
        assert_eq!(restored, original);
    }
}
