//! Content patching: insert, replace, and append operations on note bodies.

use std::ops::Range;
use std::path::Path;

use serde_yaml::Value as YamlValue;

use super::frontmatter::{
    editable_frontmatter, render_edited_content, split_bom, yaml_write_error,
};
use super::parser::{HeadingPos, extract_headings_with_offsets, find_block_ref};
use crate::error::{VaultError, VaultResult};
use crate::models::{PatchOperation, PatchRequest, PatchTargetType};

const HEADING_DELIMITER: &str = "::";

/// Apply a patch operation to note content. Returns the modified content.
///
/// `path` is used only for error context — all operations are pure string transforms.
pub fn apply_patch(content: &str, request: &PatchRequest, path: &Path) -> VaultResult<String> {
    match request.target_type {
        PatchTargetType::Heading => patch_heading(content, request, path),
        PatchTargetType::Block => patch_block(content, request, path),
        PatchTargetType::Frontmatter => patch_frontmatter(content, request, path),
    }
}

// ============================================================
// Shared helpers
// ============================================================

/// Parse an ATX heading line into `(level, text)`.
fn parse_heading(line: &str) -> Option<(u8, &str)> {
    let t = line.trim_start();
    if !t.starts_with('#') {
        return None;
    }
    let level = t.bytes().take_while(|&b| b == b'#').count();
    if level > 6 {
        return None;
    }
    let rest = &t[level..];
    if !rest.is_empty() && !rest.starts_with(' ') {
        return None;
    }
    Some((level as u8, rest.trim()))
}

fn normalize_heading_target_segment(segment: &str) -> &str {
    let trimmed = segment.trim();
    let level = trimmed.bytes().take_while(|&b| b == b'#').count();

    if (1..=6).contains(&level) {
        let rest = &trimmed[level..];
        if rest.chars().next().is_some_and(char::is_whitespace) {
            return rest.trim();
        }
    }

    trimmed
}

/// At an unterminated final line, use the nearest preceding terminator.
fn last_newline(prefix: &str) -> &'static str {
    if prefix
        .rsplit_once('\n')
        .is_some_and(|(line, _)| line.ends_with('\r'))
    {
        "\r\n"
    } else {
        "\n"
    }
}

fn ensure_trailing_newline(s: &mut String, newline: &str) {
    if !s.ends_with('\n') && !split_bom(s).1.is_empty() {
        s.push_str(newline);
    }
}

// ============================================================
// Heading patching
// ============================================================

/// The heading indices in the selected section, including its own heading.
fn heading_section<'s>(
    content: &str,
    headings: &[HeadingPos],
    segments: impl Iterator<Item = &'s str>,
) -> VaultResult<Option<Range<usize>>> {
    let mut selected = None;
    let mut scope = 0..headings.len();

    for segment in segments {
        let trimmed = segment.trim();
        let normalized = normalize_heading_target_segment(trimmed);
        let matches = |text: &str| {
            text.eq_ignore_ascii_case(trimmed)
                || (normalized != trimmed && text.eq_ignore_ascii_case(normalized))
        };
        let mut candidates = scope.clone().filter(|&index| {
            let heading = &headings[index];
            let raw = content[heading.offset..heading.end].lines().next();
            matches(&heading.text)
                || raw
                    .and_then(parse_heading)
                    .is_some_and(|(_, text)| matches(text))
        });
        let Some(index) = candidates.next() else {
            return Ok(None);
        };
        if candidates.next().is_some() {
            return Err(VaultError::InvalidSourceRange(
                "ambiguous heading, specify a unique Parent::Child path".into(),
            ));
        }
        let heading = &headings[index];
        if heading.in_container {
            return Err(VaultError::InvalidSourceRange(
                "cannot patch a heading inside a list or block quote".into(),
            ));
        }
        let end = (index + 1..scope.end)
            .find(|&next| headings[next].level <= heading.level)
            .unwrap_or(scope.end);
        selected = Some(index..end);
        scope = index + 1..end;
    }
    Ok(selected)
}

fn resolve_heading_range(
    content: &str,
    headings: &[HeadingPos],
    request: &PatchRequest,
    path: &Path,
) -> VaultResult<(usize, usize)> {
    let target = request.target.as_str();
    let mut section = heading_section(content, headings, target.split(HEADING_DELIMITER))?;
    // Rust paths, for example, can contain the same separator as a heading path.
    if target.contains(HEADING_DELIMITER)
        && let Some(literal) = heading_section(content, headings, std::iter::once(target))?
    {
        if section.is_some() {
            return Err(VaultError::InvalidSourceRange(
                "target matches both a literal heading and a nested heading path".into(),
            ));
        }
        section = Some(literal);
    }
    let section = section.ok_or_else(|| VaultError::PatchTargetNotFound {
        path: path.to_path_buf(),
        target_type: "heading".into(),
        target: request.target.clone(),
    })?;

    let body_start = headings[section.start].end;
    let Some(next) = headings.get(section.end) else {
        return Ok((body_start, content.len()));
    };
    // A heading range can start after a list marker or quote prefix. Splitting
    // there would move the next heading out of its containing Markdown block.
    if next.in_container && !matches!(request.operation, PatchOperation::Prepend) {
        return Err(VaultError::InvalidSourceRange(
            "the section ends inside a list or block quote".into(),
        ));
    }
    // Keep an ordinary sibling's indentation with its heading.
    let body_end = content[..next.offset].trim_end_matches([' ', '\t']).len();
    Ok((body_start, body_end))
}

/// A Setext heading can absorb an adjacent paragraph into its title. Only
/// Setext headings span multiple source lines in the Markdown parser.
fn precedes_setext_heading(content: &str, headings: &[HeadingPos], offset: usize) -> bool {
    let Some(next) = headings.iter().find(|heading| heading.offset >= offset) else {
        return false;
    };
    content[offset..next.offset]
        .trim_matches([' ', '\t'])
        .is_empty()
        && content[next.offset..next.end].lines().nth(1).is_some()
}

fn patch_heading(content: &str, request: &PatchRequest, path: &Path) -> VaultResult<String> {
    let headings = extract_headings_with_offsets(content);
    let (start, end) = resolve_heading_range(content, &headings, request, path)?;
    let edit = match request.operation {
        PatchOperation::Prepend => start..start,
        PatchOperation::Append => end..end,
        PatchOperation::Replace => start..end,
    };
    let newline = last_newline(&content[..start]);
    let mut result = String::with_capacity(content.len() + request.content.len() + 4);
    result.push_str(&content[..edit.start]);
    ensure_trailing_newline(&mut result, newline);
    result.push_str(&request.content);
    if edit.end < content.len() || !matches!(request.operation, PatchOperation::Replace) {
        ensure_trailing_newline(&mut result, newline);
        if precedes_setext_heading(content, &headings, edit.end)
            && request
                .content
                .lines()
                .next_back()
                .is_some_and(|line| !line.trim().is_empty())
        {
            result.push_str(newline);
        }
    }
    result.push_str(&content[edit.end..]);
    Ok(result)
}

// ============================================================
// Block ref patching
// ============================================================

fn patch_block(content: &str, request: &PatchRequest, path: &Path) -> VaultResult<String> {
    let block_id = request.target.strip_prefix('^').unwrap_or(&request.target);
    let block =
        find_block_ref(content, block_id).ok_or_else(|| VaultError::PatchTargetNotFound {
            path: path.to_path_buf(),
            target_type: "block".into(),
            target: request.target.clone(),
        })?;
    let mut result = String::with_capacity(content.len() + request.content.len() + 4);
    match request.operation {
        PatchOperation::Replace => {
            result.push_str(&content[..block.line.start]);
            if !request.content.is_empty() {
                result.push_str(&request.content);
                result.push(' ');
            }
            result.push_str(&content[block.marker_start..]);
        }
        PatchOperation::Prepend | PatchOperation::Append => {
            let insertion = if matches!(request.operation, PatchOperation::Prepend) {
                block.line.start
            } else {
                block.end_with_newline
            };
            let newline = last_newline(&content[..block.end_with_newline]);
            result.push_str(&content[..insertion]);
            ensure_trailing_newline(&mut result, newline);
            result.push_str(&request.content);
            ensure_trailing_newline(&mut result, newline);
            result.push_str(&content[insertion..]);
        }
    }
    Ok(result)
}

// ============================================================
// Frontmatter patching
// ============================================================

fn parse_yaml_value(s: &str) -> YamlValue {
    serde_yaml::from_str(s).unwrap_or_else(|_| YamlValue::String(s.to_string()))
}

fn yaml_scalar_to_string(v: &YamlValue) -> VaultResult<String> {
    Ok(match v {
        YamlValue::String(s) => s.clone(),
        YamlValue::Bool(b) => b.to_string(),
        YamlValue::Number(n) => n.to_string(),
        YamlValue::Null => String::new(),
        other => serde_yaml::to_string(other)
            .map_err(yaml_write_error)?
            .trim()
            .to_string(),
    })
}

fn patch_frontmatter(content: &str, request: &PatchRequest, path: &Path) -> VaultResult<String> {
    let (mut mapping, body) = editable_frontmatter(content)
        .map_err(|source| VaultError::FrontmatterParse {
            path: path.to_path_buf(),
            source,
        })?
        .ok_or_else(|| VaultError::PatchTargetNotFound {
            path: path.to_path_buf(),
            target_type: "frontmatter".into(),
            target: request.target.clone(),
        })?;

    let key = YamlValue::String(request.target.clone());

    match request.operation {
        PatchOperation::Replace => {
            mapping.insert(key, parse_yaml_value(&request.content));
        }
        PatchOperation::Append => {
            let current = mapping.remove(&key);
            let updated = match current {
                Some(YamlValue::Sequence(mut seq)) => {
                    seq.push(parse_yaml_value(&request.content));
                    YamlValue::Sequence(seq)
                }
                Some(YamlValue::String(mut s)) => {
                    s.push_str(&request.content);
                    YamlValue::String(s)
                }
                Some(other) => {
                    let mut s = yaml_scalar_to_string(&other)?;
                    s.push_str(&request.content);
                    YamlValue::String(s)
                }
                None => YamlValue::String(request.content.clone()),
            };
            mapping.insert(key, updated);
        }
        PatchOperation::Prepend => {
            let current = mapping.remove(&key);
            let updated = match current {
                Some(YamlValue::Sequence(mut seq)) => {
                    seq.insert(0, parse_yaml_value(&request.content));
                    YamlValue::Sequence(seq)
                }
                Some(YamlValue::String(s)) => {
                    let mut new = request.content.clone();
                    new.push_str(&s);
                    YamlValue::String(new)
                }
                Some(other) => {
                    let mut new = request.content.clone();
                    new.push_str(&yaml_scalar_to_string(&other)?);
                    YamlValue::String(new)
                }
                None => YamlValue::String(request.content.clone()),
            };
            mapping.insert(key, updated);
        }
    }

    let (bom, _) = split_bom(content);
    render_edited_content(bom, &mapping, body)
}

// ============================================================
// Tests
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::frontmatter::{extract_raw_frontmatter, get_body};

    fn req(op: PatchOperation, tt: PatchTargetType, target: &str, content: &str) -> PatchRequest {
        PatchRequest {
            operation: op,
            target_type: tt,
            target: target.into(),
            content: content.into(),
        }
    }

    fn p() -> &'static Path {
        Path::new("test.md")
    }

    fn properties(content: &str) -> YamlValue {
        let (raw, _) = extract_raw_frontmatter(content).unwrap();
        serde_yaml::from_str(raw).unwrap()
    }

    const SAMPLE: &str = "\
---
tags:
  - rust
  - mcp
title: Test Note
---
# Introduction
This is the intro.

## Details
Some details here.
Important detail ^block1

### Sub Details
Sub detail content ^block2

## Summary
Summary text.

# Conclusion
Final thoughts.
";

    // ---- Heading: prepend ----

    #[test]
    fn heading_prepend() {
        let r = req(
            PatchOperation::Prepend,
            PatchTargetType::Heading,
            "Introduction",
            "Prepended line.",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let lines: Vec<&str> = result.lines().collect();
        let idx = lines.iter().position(|l| *l == "# Introduction").unwrap();
        assert_eq!(lines[idx + 1], "Prepended line.");
        assert_eq!(lines[idx + 2], "This is the intro.");
    }

    // ---- Heading: append ----

    #[test]
    fn heading_append() {
        let r = req(
            PatchOperation::Append,
            PatchTargetType::Heading,
            "Details",
            "Appended to details.",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let lines: Vec<&str> = result.lines().collect();
        let summary_idx = lines.iter().position(|l| *l == "## Summary").unwrap();
        assert_eq!(lines[summary_idx - 1], "Appended to details.");
    }

    #[test]
    fn unterminated_heading_inherits_the_previous_line_ending() {
        for (prefix, newline) in [
            ("# Трек\r\nline\r\n", "\r\n"),
            ("# Трек\nline\r\n", "\r\n"),
            ("# Трек\r\nline\n", "\n"),
            ("", "\n"),
        ] {
            let note = format!("{prefix}## Log");
            for operation in [
                PatchOperation::Prepend,
                PatchOperation::Append,
                PatchOperation::Replace,
            ] {
                let request = req(operation, PatchTargetType::Heading, "Log", "Entry");
                let end = if matches!(request.operation, PatchOperation::Replace) {
                    ""
                } else {
                    newline
                };
                assert_eq!(
                    apply_patch(&note, &request, p()).unwrap(),
                    format!("{note}{newline}Entry{end}")
                );
            }
        }
    }

    #[test]
    fn heading_marker_prefixed_target_matches() {
        let r = req(
            PatchOperation::Append,
            PatchTargetType::Heading,
            "## Details",
            "Appended to details.",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let lines: Vec<&str> = result.lines().collect();
        let summary_idx = lines.iter().position(|l| *l == "## Summary").unwrap();
        assert_eq!(lines[summary_idx - 1], "Appended to details.");
    }

    #[test]
    fn heading_top_level_marker_prefixed_target_matches() {
        let r = req(
            PatchOperation::Prepend,
            PatchTargetType::Heading,
            "# Introduction",
            "Prepended line.",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let lines: Vec<&str> = result.lines().collect();
        let idx = lines.iter().position(|l| *l == "# Introduction").unwrap();
        assert_eq!(lines[idx + 1], "Prepended line.");
    }

    // ---- Heading: replace ----

    #[test]
    fn heading_replace() {
        let r = req(
            PatchOperation::Replace,
            PatchTargetType::Heading,
            "Summary",
            "New summary content.",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let lines: Vec<&str> = result.lines().collect();
        let idx = lines.iter().position(|l| *l == "## Summary").unwrap();
        assert_eq!(lines[idx + 1], "New summary content.");
        assert!(!result.contains("Summary text."));
        assert!(result.contains("# Conclusion"));
    }

    // ---- Heading: nested path ----

    #[test]
    fn heading_patch_requires_a_unique_target_in_the_selected_section() {
        let content = "# Jan\n## Status\nGreen\n# Feb\n## *Status*\nAmber\n";
        for target in ["Status", "## Status", "status"] {
            let request = req(
                PatchOperation::Replace,
                PatchTargetType::Heading,
                target,
                "Red",
            );
            assert!(matches!(
                apply_patch(content, &request, p()),
                Err(VaultError::InvalidSourceRange(_))
            ));
        }
        let request = req(
            PatchOperation::Replace,
            PatchTargetType::Heading,
            "Feb::Status",
            "Red\n",
        );
        assert_eq!(
            apply_patch(content, &request, p()).unwrap(),
            content.replace("Amber", "Red")
        );
        let duplicate = format!("{content}## Status\nGreen\n");
        assert!(matches!(
            apply_patch(&duplicate, &request, p()),
            Err(VaultError::InvalidSourceRange(_))
        ));
    }

    #[test]
    fn literal_heading_and_heading_path_must_not_select_different_sections() {
        let content = "# job::enqueue\nOne\n";
        for target in ["job::enqueue", "# job::enqueue"] {
            let request = req(
                PatchOperation::Replace,
                PatchTargetType::Heading,
                target,
                "Two\n",
            );
            assert_eq!(
                apply_patch(content, &request, p()).unwrap(),
                content.replace("One", "Two")
            );
            let duplicate = format!("{content}# job\n## enqueue\nThree\n");
            assert!(matches!(
                apply_patch(&duplicate, &request, p()),
                Err(VaultError::InvalidSourceRange(_))
            ));
        }
    }

    #[test]
    fn heading_nested_path() {
        let r = req(
            PatchOperation::Prepend,
            PatchTargetType::Heading,
            "Introduction::Details",
            "Nested prepend.",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let lines: Vec<&str> = result.lines().collect();
        let idx = lines.iter().position(|l| *l == "## Details").unwrap();
        assert_eq!(lines[idx + 1], "Nested prepend.");
    }

    #[test]
    fn heading_marker_prefixed_nested_path_matches() {
        let r = req(
            PatchOperation::Prepend,
            PatchTargetType::Heading,
            "# Introduction::## Details",
            "Nested prepend.",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let lines: Vec<&str> = result.lines().collect();
        let idx = lines.iter().position(|l| *l == "## Details").unwrap();
        assert_eq!(lines[idx + 1], "Nested prepend.");
    }

    #[test]
    fn heading_deeply_nested() {
        let r = req(
            PatchOperation::Replace,
            PatchTargetType::Heading,
            "Introduction::Details::Sub Details",
            "Replaced sub content.",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        assert!(result.contains("Replaced sub content."));
        assert!(!result.contains("Sub detail content ^block2"));
        assert!(result.contains("## Summary"));
    }

    // ---- Heading: missing ----

    #[test]
    fn heading_missing() {
        let r = req(
            PatchOperation::Append,
            PatchTargetType::Heading,
            "Nonexistent",
            "content",
        );
        let err = apply_patch(SAMPLE, &r, p()).unwrap_err();
        match err {
            VaultError::PatchTargetNotFound { target, .. } => {
                assert_eq!(target, "Nonexistent");
            }
            other => panic!("Expected PatchTargetNotFound, got {other:?}"),
        }
    }

    #[test]
    fn malformed_heading_marker_targets_do_not_match() {
        for target in ["#Details", "####### Details"] {
            let r = req(
                PatchOperation::Append,
                PatchTargetType::Heading,
                target,
                "content",
            );
            assert!(
                matches!(
                    apply_patch(SAMPLE, &r, p()),
                    Err(VaultError::PatchTargetNotFound { .. })
                ),
                "malformed target {target:?} should not match"
            );
        }
    }

    #[test]
    fn heading_hash_text_requires_an_unambiguous_name() {
        let content =
            "# Hash Heading\nWrong target.\n\n# # Hash Heading\nRight target.\n\n# After\n";
        let mut r = req(
            PatchOperation::Append,
            PatchTargetType::Heading,
            "# Hash Heading",
            "Appended.",
        );
        assert!(matches!(
            apply_patch(content, &r, p()),
            Err(VaultError::InvalidSourceRange(_))
        ));
        r.target = "# # Hash Heading".into();
        let result = apply_patch(content, &r, p()).unwrap();
        let wrong_idx = result.find("Wrong target.").unwrap();
        let right_idx = result.find("Right target.").unwrap();
        let appended_idx = result.find("Appended.").unwrap();
        let after_idx = result.find("# After").unwrap();
        assert!(wrong_idx < right_idx);
        assert!(right_idx < appended_idx);
        assert!(appended_idx < after_idx);
    }

    #[test]
    fn heading_marker_cannot_select_another_section() {
        for (content, prefix) in [
            ("# ## Log\nA\n## Log\nB\n", ""),
            ("# Parent\n## ## Log\nA\n### Log\nB\n", "Parent::"),
        ] {
            let replace = |target| {
                let r = req(
                    PatchOperation::Replace,
                    PatchTargetType::Heading,
                    &format!("{prefix}{target}"),
                    "C",
                );
                apply_patch(content, &r, p())
            };
            assert!(matches!(
                replace("## Log"),
                Err(VaultError::InvalidSourceRange(_))
            ));
            let inner = replace("Log").unwrap();
            assert!(inner.contains("\nA\n"));
            assert!(!inner.contains("\nB\n"));
            let outer = replace("# ## Log").unwrap();
            assert!(!outer.contains("\nA\n"));
            assert!(!outer.contains("\nB\n"));
        }
    }

    // ---- Block: prepend ----

    #[test]
    fn block_prepend() {
        let r = req(
            PatchOperation::Prepend,
            PatchTargetType::Block,
            "block1",
            "Before block.",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let lines: Vec<&str> = result.lines().collect();
        let idx = lines.iter().position(|l| l.contains("^block1")).unwrap();
        assert_eq!(lines[idx - 1], "Before block.");
    }

    // ---- Block: append ----

    #[test]
    fn block_append() {
        let r = req(
            PatchOperation::Append,
            PatchTargetType::Block,
            "block1",
            "After block.",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let lines: Vec<&str> = result.lines().collect();
        let idx = lines.iter().position(|l| l.contains("^block1")).unwrap();
        assert_eq!(lines[idx + 1], "After block.");
    }

    // ---- Block: replace ----

    #[test]
    fn block_replace() {
        let r = req(
            PatchOperation::Replace,
            PatchTargetType::Block,
            "block1",
            "New block text",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        assert!(result.contains("New block text ^block1"));
        assert!(!result.contains("Important detail ^block1"));
    }

    #[test]
    fn block_with_caret_prefix() {
        let r = req(
            PatchOperation::Append,
            PatchTargetType::Block,
            "^block2",
            "After block2.",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let lines: Vec<&str> = result.lines().collect();
        let idx = lines.iter().position(|l| l.contains("^block2")).unwrap();
        assert_eq!(lines[idx + 1], "After block2.");
    }

    #[test]
    fn block_missing() {
        let r = req(
            PatchOperation::Append,
            PatchTargetType::Block,
            "nonexistent",
            "content",
        );
        assert!(matches!(
            apply_patch(SAMPLE, &r, p()),
            Err(VaultError::PatchTargetNotFound { .. })
        ));
    }

    // ---- Block: standalone ref ----

    #[test]
    fn block_ref_standalone_replace() {
        let content = "First line\n^solo\nLast line\n";
        let r = req(
            PatchOperation::Replace,
            PatchTargetType::Block,
            "solo",
            "Replaced",
        );
        let result = apply_patch(content, &r, p()).unwrap();
        assert!(result.contains("Replaced ^solo"));
        assert!(result.contains("First line"));
        assert!(result.contains("Last line"));
    }

    // ---- Frontmatter: replace ----

    #[test]
    fn frontmatter_replace() {
        let r = req(
            PatchOperation::Replace,
            PatchTargetType::Frontmatter,
            "title",
            "New Title",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let yaml = properties(&result);
        assert_eq!(yaml["title"].as_str().unwrap(), "New Title");
        assert!(result.contains("# Introduction"));
    }

    // ---- Frontmatter: append list ----

    #[test]
    fn frontmatter_append_list() {
        let r = req(
            PatchOperation::Append,
            PatchTargetType::Frontmatter,
            "tags",
            "obsidian",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let yaml = properties(&result);
        let tags = yaml["tags"].as_sequence().unwrap();
        let texts: Vec<&str> = tags.iter().filter_map(|v| v.as_str()).collect();
        assert!(texts.contains(&"rust"));
        assert!(texts.contains(&"mcp"));
        assert!(texts.contains(&"obsidian"));
        assert_eq!(*texts.last().unwrap(), "obsidian");
    }

    // ---- Frontmatter: prepend list ----

    #[test]
    fn frontmatter_prepend_list() {
        let r = req(
            PatchOperation::Prepend,
            PatchTargetType::Frontmatter,
            "tags",
            "first",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let yaml = properties(&result);
        let tags = yaml["tags"].as_sequence().unwrap();
        assert_eq!(tags[0].as_str().unwrap(), "first");
    }

    // ---- Frontmatter: append string ----

    #[test]
    fn frontmatter_append_string() {
        let r = req(
            PatchOperation::Append,
            PatchTargetType::Frontmatter,
            "title",
            " (v2)",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let yaml = properties(&result);
        assert_eq!(yaml["title"].as_str().unwrap(), "Test Note (v2)");
    }

    // ---- Frontmatter: prepend string ----

    #[test]
    fn frontmatter_prepend_string() {
        let r = req(
            PatchOperation::Prepend,
            PatchTargetType::Frontmatter,
            "title",
            "Prefix: ",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let yaml = properties(&result);
        assert_eq!(yaml["title"].as_str().unwrap(), "Prefix: Test Note");
    }

    // ---- Frontmatter: new field ----

    #[test]
    fn frontmatter_new_field() {
        let r = req(
            PatchOperation::Replace,
            PatchTargetType::Frontmatter,
            "status",
            "draft",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        let yaml = properties(&result);
        assert_eq!(yaml["status"].as_str().unwrap(), "draft");
    }

    // ---- Frontmatter: missing block ----

    #[test]
    fn frontmatter_missing_block() {
        let content = "# No frontmatter\nJust content.\n";
        let r = req(
            PatchOperation::Replace,
            PatchTargetType::Frontmatter,
            "key",
            "value",
        );
        assert!(matches!(
            apply_patch(content, &r, p()),
            Err(VaultError::PatchTargetNotFound { .. })
        ));
    }

    // ---- Edge cases ----

    #[test]
    fn heading_inside_code_block_ignored() {
        let content = "# Real Heading\nSome text.\n```\n# Not A Heading\n```\n# After Code\n";
        let headings = extract_headings_with_offsets(content);
        let texts: Vec<&str> = headings.iter().map(|h| h.text.as_str()).collect();
        assert_eq!(texts, vec!["Real Heading", "After Code"]);
    }

    #[test]
    fn block_inside_code_block_ignored() {
        let content = "Start\n```\nfake ^block9\n```\nReal ^block9\n";
        let block = find_block_ref(content, "block9").unwrap();
        assert_eq!(&content[block.line], "Real ^block9");
    }

    #[test]
    fn inspection_range_and_patches_select_the_same_prose_marker() {
        let excluded = "---\nkey: ^a-1\n---\n\n    example ^a-1\n\n```md\ncode ^a-1\n```\n\n> ~~~\n> quoted ^a-1\n> ~~~\n\n- item\n\n      nested ^a-1\n\n`inline ^a-1\ncontinued`\n\n";
        for eol in ["\n", "\r\n"] {
            let before = excluded.replace('\n', eol);
            let after = format!("{eol}second ^a-1");
            let line = "Пример^a-1  ";
            let content = format!("{before}{line}{eol}{after}");
            assert_eq!(
                super::super::parser::extract_block_refs(&content),
                ["a-1", "a-1"]
            );
            assert_eq!(
                super::super::parser::find_block_ref_range(&content, "a-1"),
                Some((before.len(), before.len() + line.len()))
            );
            for (operation, middle) in [
                (PatchOperation::Prepend, format!("new{eol}{line}{eol}")),
                (PatchOperation::Append, format!("{line}{eol}new{eol}")),
                (PatchOperation::Replace, format!("new ^a-1  {eol}")),
            ] {
                let request = req(operation, PatchTargetType::Block, "^a-1", "new");
                assert_eq!(
                    apply_patch(&content, &request, p()).unwrap(),
                    format!("{before}{middle}{after}")
                );
            }
            let only_examples = req(
                PatchOperation::Replace,
                PatchTargetType::Block,
                "a-1",
                "new",
            );
            assert!(matches!(
                apply_patch(&before, &only_examples, p()),
                Err(VaultError::PatchTargetNotFound { .. })
            ));
        }
    }

    #[test]
    fn standalone_marker_at_eof_keeps_the_preceding_crlf_line() {
        let content = "preceding text\r\n^abc";
        let replace = req(
            PatchOperation::Replace,
            PatchTargetType::Block,
            "abc",
            "new",
        );
        assert_eq!(
            apply_patch(content, &replace, p()).unwrap(),
            "preceding text\r\nnew ^abc"
        );
        let append = req(PatchOperation::Append, PatchTargetType::Block, "abc", "new");
        assert_eq!(
            apply_patch(content, &append, p()).unwrap(),
            "preceding text\r\n^abc\r\nnew\r\n"
        );
    }

    #[test]
    fn content_preservation() {
        let r = req(
            PatchOperation::Prepend,
            PatchTargetType::Heading,
            "Conclusion",
            "Added.",
        );
        let result = apply_patch(SAMPLE, &r, p()).unwrap();
        assert!(result.contains("This is the intro."));
        assert!(result.contains("Some details here."));
        assert!(result.contains("Summary text."));
        assert!(result.contains("Important detail ^block1"));
    }

    #[test]
    fn heading_at_end_of_file() {
        let content = "# Only Heading\n";
        let r = req(
            PatchOperation::Append,
            PatchTargetType::Heading,
            "Only Heading",
            "Content added.",
        );
        let result = apply_patch(content, &r, p()).unwrap();
        assert!(result.contains("# Only Heading"));
        assert!(result.contains("Content added."));
    }

    #[test]
    fn heading_case_insensitive() {
        let content = "# My Heading\nBody text.\n";
        let r = req(
            PatchOperation::Append,
            PatchTargetType::Heading,
            "my heading",
            "Appended.",
        );
        let result = apply_patch(content, &r, p()).unwrap();
        assert!(result.contains("Appended."));
    }

    #[test]
    fn frontmatter_patch_keeps_indented_separators_in_yaml_values() {
        for eol in ["\n", "\r\n"] {
            let body = "# 日誌\n\nBody\n".replace('\n', eol);
            let header =
                "---\ntitle: Old\nsummary: |-\n  Before\n  ---\n  После\ntags: [a, b]\n---\n"
                    .replace('\n', eol);
            let content = format!("{header}{body}");
            let request = req(
                PatchOperation::Append,
                PatchTargetType::Frontmatter,
                "tags",
                "c",
            );
            let result = apply_patch(&content, &request, p()).unwrap();
            let yaml = properties(&result);
            assert_eq!(yaml["title"].as_str(), Some("Old"));
            assert_eq!(yaml["summary"].as_str(), Some("Before\n---\nПосле"));
            assert_eq!(yaml["tags"][2].as_str(), Some("c"));
            assert_eq!(get_body(&result), body);
        }
    }

    #[test]
    fn frontmatter_patch_requires_the_same_delimiters_as_a_read() {
        let request = req(
            PatchOperation::Replace,
            PatchTargetType::Frontmatter,
            "key",
            "changed",
        );
        for content in ["--- \nkey: val\n---\n", "---\nkey: val\n  ---\n"] {
            assert!(matches!(
                apply_patch(content, &request, p()),
                Err(VaultError::PatchTargetNotFound { .. })
            ));
        }
    }

    #[test]
    fn frontmatter_patch_uses_the_same_property_names_as_a_read() {
        let content = "---\n2026: year\nFalse: flag\nlimit: .inf\n---\nbody";
        let request = req(
            PatchOperation::Append,
            PatchTargetType::Frontmatter,
            "2026",
            " end",
        );
        let result = apply_patch(content, &request, p()).unwrap();
        let yaml = properties(&result);
        assert_eq!(yaml.as_mapping().unwrap().len(), 3);
        assert_eq!(yaml["2026"].as_str(), Some("year end"));
        assert_eq!(yaml["False"].as_str(), Some("flag"));
        assert_eq!(yaml["limit"].as_f64(), Some(f64::INFINITY));
    }

    #[test]
    fn heading_patch_cannot_split_a_quote_or_list() {
        for block in [
            "> [!note]\n> ## 記録\n> Inside",
            "- ## 記録\n  Inside",
            "- Item\n\n  ## 記録\n  Inside",
            "> - ## 記録\n>   Inside",
        ] {
            let content = format!("## Earlier\nold\n\n{block}\n\nOutside\n## End\nKeep\n");
            for operation in [
                PatchOperation::Append,
                PatchOperation::Replace,
                PatchOperation::Prepend,
            ] {
                for target in ["Earlier", "## 記録"] {
                    let request = req(operation.clone(), PatchTargetType::Heading, target, "new");
                    let result = apply_patch(&content, &request, p());
                    if target == "Earlier" && matches!(operation, PatchOperation::Prepend) {
                        assert_eq!(result.unwrap(), content.replace("old", "new\nold"));
                    } else {
                        assert!(matches!(result, Err(VaultError::InvalidSourceRange(_))));
                    }
                }
            }
        }
    }

    #[test]
    fn replacing_a_section_preserves_the_next_headings_indentation() {
        let content = "## 前\r\nold\r\n  ## 次\r\nKeep\r\n";
        let request = req(
            PatchOperation::Replace,
            PatchTargetType::Heading,
            "前",
            "new\r\n",
        );
        assert_eq!(
            apply_patch(content, &request, p()).unwrap(),
            content.replace("old", "new")
        );
    }

    #[test]
    fn frontmatter_body_preserved_exactly() {
        let content = "---\nkey: val\n---\nBody with special chars: *bold* [[link]] #tag\n";
        let r = req(
            PatchOperation::Replace,
            PatchTargetType::Frontmatter,
            "key",
            "new",
        );
        let result = apply_patch(content, &r, p()).unwrap();
        assert!(result.contains("Body with special chars: *bold* [[link]] #tag"));
    }

    #[test]
    fn frontmatter_yaml_comment_not_heading() {
        let content = "---\n# yaml comment\nkey: val\n---\n# Real Heading\n";
        let headings = extract_headings_with_offsets(content);
        assert_eq!(headings.len(), 1);
        assert_eq!(headings[0].text, "Real Heading");
    }

    #[test]
    fn bom_heading_offsets_and_edits_refer_to_the_raw_source() {
        let header = "\u{feff}---\n# YAML [[Secret]] #hidden ^id\nkey: val\n---\n";
        let body = "# Café\ntext #visible\n";
        let content = format!("{header}{body}");
        let headings = extract_headings_with_offsets(&content);
        assert_eq!(headings.len(), 1);
        assert_eq!((headings[0].offset, headings[0].line), (header.len(), 4));
        assert!(find_block_ref(&content, "id").is_none());
        assert!(super::super::parser::extract_wikilinks(&content).is_empty());
        assert_eq!(
            super::super::parser::extract_inline_tags(&content),
            ["visible"]
        );
        let request = req(
            PatchOperation::Replace,
            PatchTargetType::Frontmatter,
            "key",
            "changed",
        );
        let updated = apply_patch(&content, &request, p()).unwrap();
        assert_eq!(updated, format!("\u{feff}---\nkey: changed\n---\n{body}"));
    }

    #[test]
    fn bom_stays_first_in_a_patched_block() {
        let content = "\u{feff}one ^a";
        let empty = req(PatchOperation::Prepend, PatchTargetType::Block, "a", "");
        assert_eq!(apply_patch(content, &empty, p()).unwrap(), content);
        for (op, expected) in [
            (PatchOperation::Prepend, "\u{feff}two\none ^a"),
            (PatchOperation::Replace, "\u{feff}two ^a"),
        ] {
            let request = req(op, PatchTargetType::Block, "a", "two");
            assert_eq!(apply_patch(content, &request, p()).unwrap(), expected);
        }
    }

    #[test]
    fn heading_replace_preserves_setext_siblings_and_their_underlines() {
        let content = "# Parent\nold\n\nSibling\n=======\nkeep\n";
        let result = apply_patch(
            content,
            &req(
                PatchOperation::Replace,
                PatchTargetType::Heading,
                "Parent",
                "NEW",
            ),
            p(),
        )
        .unwrap();
        assert_eq!(result, "# Parent\nNEW\n\nSibling\n=======\nkeep\n");
        assert_eq!(extract_headings_with_offsets(&result)[1].text, "Sibling");
        let result = apply_patch(
            content,
            &req(
                PatchOperation::Replace,
                PatchTargetType::Heading,
                "Sibling",
                "NEW",
            ),
            p(),
        )
        .unwrap();
        assert_eq!(result, "# Parent\nold\n\nSibling\n=======\nNEW");
    }

    #[test]
    fn heading_insertions_keep_an_adjacent_setext_title_separate() {
        for (operation, underline) in [
            (PatchOperation::Prepend, "-----"),
            (PatchOperation::Append, "====="),
        ] {
            let content = format!("# Parent\r\n  次\r\n{underline}\r\nkeep\r\n");
            let request = req(operation, PatchTargetType::Heading, "Parent", "NEW");
            let result = apply_patch(&content, &request, p()).unwrap();
            assert_eq!(result, content.replace("  次", "NEW\r\n\r\n  次"));
            assert_eq!(extract_headings_with_offsets(&result)[1].text, "次");
        }
    }

    #[test]
    fn heading_targets_round_trip_from_inspection_and_ignore_indented_code() {
        let content = "## `code` heading\nold\n\n    # Fake\n    code\n\n## Next\nkeep\n";
        let target = &super::super::parser::build_document_map(content).headings[0];
        for target in [target.as_str(), "`code` heading"] {
            let result = apply_patch(
                content,
                &req(
                    PatchOperation::Replace,
                    PatchTargetType::Heading,
                    target,
                    "NEW",
                ),
                p(),
            )
            .unwrap();
            assert_eq!(result, "## `code` heading\nNEW\n## Next\nkeep\n");
        }
    }

    #[test]
    fn block_append_at_eof_preserves_reference() {
        let result = apply_patch(
            "text ^id",
            &req(PatchOperation::Append, PatchTargetType::Block, "id", "NEW"),
            p(),
        )
        .unwrap();
        assert_eq!(result, "text ^id\nNEW\n");
        assert_eq!(find_block_ref(&result, "id").unwrap().line.start, 0);
    }
}
