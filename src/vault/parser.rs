//! Markdown parsing: heading extraction, code-block detection, structure analysis.

use std::cell::OnceCell;
use std::ops::Range;
use std::sync::LazyLock;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use regex::Regex;

#[cfg(has_embeddings)]
use crate::error::{VaultError, VaultResult};
use crate::models::{DocumentMap, Heading, WikiLink};
use crate::vault::frontmatter;

// ---------------------------------------------------------------------------
// Parser options
// ---------------------------------------------------------------------------

fn parser_options() -> Options {
    Options::ENABLE_HEADING_ATTRIBUTES | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
}

/// Pulldown recognizes a metadata block only at the start of its input.
/// All returned ranges must still address the original source bytes.
fn markdown_events(
    content: &str,
    options: Options,
) -> impl Iterator<Item = (Event<'_>, Range<usize>)> {
    let (bom, markdown) = frontmatter::split_bom(content);
    let base = bom.len();
    Parser::new_ext(markdown, options)
        .into_offset_iter()
        .map(move |(event, range)| (event, range.start + base..range.end + base))
}

// ---------------------------------------------------------------------------
// Static regex patterns
// ---------------------------------------------------------------------------

static WIKILINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[\[([^\[\]]+)\]\]").expect("valid wikilink regex"));

/// Tag after whitespace or line start; first char must be a letter.
static INLINE_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)(?:^|[ \t]|\A\u{feff})#([a-zA-Z][\w/-]*)").expect("valid inline tag regex")
});

static BLOCK_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)\^([a-zA-Z0-9-]+)[^\S\n]*$").expect("valid block reference regex")
});

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Heading with byte offset preserved for range-finding operations.
#[derive(Debug, Clone)]
pub(crate) struct HeadingPos {
    pub(crate) level: u8,
    /// True for headings nested in a list item or block quote.
    pub(crate) in_container: bool,
    pub(crate) text: String,
    pub(crate) line: usize,
    pub(crate) offset: usize,
    pub(crate) end: usize,
}

/// An outer Markdown block, retaining its original source representation.
#[derive(Debug, Clone)]
#[cfg_attr(not(has_embeddings), allow(dead_code))]
pub(crate) struct MarkdownBlock {
    pub(crate) range: Range<usize>,
    pub(crate) kind: &'static str,
}

#[cfg(has_embeddings)]
pub(crate) struct MarkdownStructure {
    pub(crate) headings: Vec<HeadingPos>,
    pub(crate) blocks: Vec<MarkdownBlock>,
}

const MAX_SEMANTIC_HEADINGS: usize = 4096;
const MAX_SEMANTIC_BLOCKS: usize = 65_536;

struct StructureExtraction {
    headings: Vec<HeadingPos>,
    blocks: Vec<MarkdownBlock>,
    limit_exceeded: Option<(&'static str, usize)>,
}

impl StructureExtraction {
    fn limit(
        headings: Vec<HeadingPos>,
        blocks: Vec<MarkdownBlock>,
        resource: &'static str,
        maximum: usize,
    ) -> Self {
        Self {
            headings,
            blocks,
            limit_exceeded: Some((resource, maximum)),
        }
    }
}

fn heading_level_to_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// Compute zero-based lines for nondecreasing UTF-8 byte offsets.
pub(super) struct LineCursor<'a> {
    source: &'a str,
    offset: usize,
    line: usize,
}

impl<'a> LineCursor<'a> {
    pub(super) fn new(source: &'a str) -> Self {
        Self {
            source,
            offset: 0,
            line: 0,
        }
    }

    pub(super) fn line_at(&mut self, offset: usize) -> usize {
        self.line += self.source[self.offset..offset]
            .bytes()
            .filter(|&byte| byte == b'\n')
            .count();
        self.offset = offset;
        self.line
    }
}

/// Track non-prose ranges in the same parser dialect as ordinary headings.
fn excluded_range(
    block_start: &mut Option<usize>,
    event: &Event<'_>,
    range: &Range<usize>,
) -> Option<Range<usize>> {
    match event {
        Event::Start(Tag::CodeBlock(_) | Tag::MetadataBlock(_)) => {
            *block_start = Some(range.start);
            None
        }
        Event::End(TagEnd::CodeBlock | TagEnd::MetadataBlock(_)) => {
            block_start.take().map(|start| start..range.end)
        }
        Event::Code(_) => Some(range.clone()),
        _ => None,
    }
}

fn code_block_ranges(content: &str) -> Vec<Range<usize>> {
    let mut start = None;
    markdown_events(content, parser_options())
        .filter_map(|(event, range)| excluded_range(&mut start, &event, &range))
        .collect()
}

/// Binary-search sorted, non-overlapping `ranges` to check if `offset` is
/// inside any of them.
fn is_in_code_block(offset: usize, ranges: &[Range<usize>]) -> bool {
    ranges
        .binary_search_by(|r| {
            if offset < r.start {
                std::cmp::Ordering::Greater
            } else if offset >= r.end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Parse the inner text of a `[[…]]` wikilink into a [`WikiLink`].
fn parse_wikilink_inner(raw: &str, inner: &str, line: usize) -> WikiLink {
    let (link_part, alias) = match inner.split_once('|') {
        // In Markdown tables the alias separator is escaped as \|.
        Some((link, alias)) => (
            link.strip_suffix('\\').unwrap_or(link),
            (!alias.is_empty()).then(|| alias.to_owned()),
        ),
        None => (inner, None),
    };

    let (target, fragment) = match link_part.split_once('#') {
        Some((t, f)) => (t.to_string(), Some(f)),
        None => (link_part.to_string(), None),
    };

    let (heading, block_ref) = match fragment {
        Some(f) if f.starts_with('^') => (None, Some(f[1..].to_string())),
        Some(f) => (Some(f.to_string()), None),
        None => (None, None),
    };

    WikiLink {
        raw: raw.to_string(),
        target,
        heading,
        block_ref,
        alias,
        line,
    }
}

/// Shared implementation that returns headings with both line numbers and byte
/// offsets.
pub(crate) fn extract_headings_with_offsets(content: &str) -> Vec<HeadingPos> {
    let structure = extract_structure(content, false, None);
    debug_assert!(structure.blocks.is_empty());
    debug_assert!(structure.limit_exceeded.is_none());
    structure.headings
}

#[cfg(has_embeddings)]
pub(crate) fn markdown_structure(content: &str) -> VaultResult<MarkdownStructure> {
    let structure = extract_structure(content, true, None);
    if let Some((resource, limit)) = structure.limit_exceeded {
        return Err(VaultError::SemanticResourceLimit {
            resource: resource.to_string(),
            actual: limit + 1,
            limit,
        });
    }
    Ok(MarkdownStructure {
        headings: structure.headings,
        blocks: structure.blocks,
    })
}

/// Upper bounds for application-owned output collections, counted without
/// materializing them. Private parser arenas remain bounded by source limits.
#[cfg(has_embeddings)]
pub(crate) fn semantic_structure_allocation_bound(content: &str) -> usize {
    let mut headings = 0usize;
    let mut heading_bytes = 0usize;
    let mut in_heading = false;
    let mut blocks = 0usize;
    let mut depth = 0usize;
    for (event, _) in markdown_events(content, parser_options() | Options::ENABLE_TABLES) {
        match &event {
            Event::Start(tag) if is_block_tag(tag) => depth += 1,
            Event::End(tag) if is_block_end(*tag) => {
                depth -= 1;
                if depth == 0 {
                    blocks += 1;
                }
            }
            Event::Rule if depth == 0 => blocks += 1,
            _ => {}
        }
        match event {
            Event::Start(Tag::Heading { .. }) => {
                headings += 1;
                in_heading = true;
            }
            Event::End(TagEnd::Heading(_)) => in_heading = false,
            Event::Text(text) | Event::Code(text) if in_heading => heading_bytes += text.len(),
            Event::SoftBreak if in_heading => heading_bytes += 1,
            _ => {}
        }
    }
    allocation_capacity_bound(headings)
        .saturating_mul(std::mem::size_of::<HeadingPos>())
        .saturating_add(
            allocation_capacity_bound(blocks).saturating_mul(std::mem::size_of::<MarkdownBlock>()),
        )
        .saturating_add(heading_bytes.saturating_mul(3))
}

#[cfg(has_embeddings)]
pub(crate) fn inline_tag_allocation_bound(content: &str) -> usize {
    let mut exclusions = 0usize;
    let mut block_start = None;
    let mut tag_count = 0usize;
    let mut tag_bytes = 0usize;
    let mut tags = INLINE_TAG_RE
        .captures_iter(content)
        .filter_map(|capture| capture.get(1))
        .peekable();
    if tags.peek().is_none() {
        return 0;
    }
    // This is intentionally the same dialect as code_block_ranges, including
    // text in excess table cells that the table-enabled parser may discard.
    for (event, range) in markdown_events(content, parser_options()) {
        let exclusion = excluded_range(&mut block_start, &event, &range);
        if let Some(range) = exclusion {
            exclusions += 1;
            while tags.peek().is_some_and(|tag| tag.start() < range.start) {
                if let Some(tag) = tags.next() {
                    tag_count += 1;
                    tag_bytes += tag.as_str().len();
                }
            }
            while tags.peek().is_some_and(|tag| tag.start() < range.end) {
                tags.next();
            }
        }
    }
    for tag in tags {
        tag_count += 1;
        tag_bytes += tag.as_str().len();
    }
    allocation_capacity_bound(exclusions)
        .saturating_mul(std::mem::size_of::<Range<usize>>())
        .saturating_add(
            allocation_capacity_bound(tag_count).saturating_mul(std::mem::size_of::<String>()),
        )
        .saturating_add(tag_bytes)
}

#[cfg(has_embeddings)]
pub(crate) fn allocation_capacity_bound(length: usize) -> usize {
    if length == 0 {
        0
    } else {
        length
            .checked_next_power_of_two()
            .unwrap_or(usize::MAX)
            .max(4)
    }
}

fn extract_structure(
    content: &str,
    collect_blocks: bool,
    mut exclusions: Option<&mut Vec<Range<usize>>>,
) -> StructureExtraction {
    let mut exclusion_start = None;
    let options = if collect_blocks {
        parser_options() | Options::ENABLE_TABLES
    } else {
        parser_options()
    };
    let mut headings = Vec::new();
    let mut blocks = Vec::new();
    let mut block_depth = 0usize;
    let mut block_start = 0usize;
    let mut block_kind = "other";
    let mut container_depth = 0usize;
    let mut in_heading = false;
    let mut current_level = 0u8;
    let mut current_text = String::new();
    let mut current_offset = 0usize;
    let mut current_line = 0usize;
    let mut lines = LineCursor::new(content);

    for (event, range) in markdown_events(content, options) {
        if let Some(ranges) = &mut exclusions
            && let Some(range) = excluded_range(&mut exclusion_start, &event, &range)
        {
            ranges.push(range);
        }
        if collect_blocks {
            match &event {
                Event::Start(tag) if is_block_tag(tag) => {
                    if block_depth == 0 {
                        block_start = range.start;
                        block_kind = markdown_block_kind(tag);
                    }
                    block_depth += 1;
                }
                Event::End(tag) if is_block_end(*tag) => {
                    block_depth = block_depth.saturating_sub(1);
                    if block_depth == 0 {
                        if blocks.len() == MAX_SEMANTIC_BLOCKS {
                            return StructureExtraction::limit(
                                headings,
                                blocks,
                                "Markdown block count",
                                MAX_SEMANTIC_BLOCKS,
                            );
                        }
                        blocks.push(MarkdownBlock {
                            range: block_start..range.end,
                            kind: block_kind,
                        });
                    }
                }
                Event::Rule if block_depth == 0 => {
                    if blocks.len() == MAX_SEMANTIC_BLOCKS {
                        return StructureExtraction::limit(
                            headings,
                            blocks,
                            "Markdown block count",
                            MAX_SEMANTIC_BLOCKS,
                        );
                    }
                    blocks.push(MarkdownBlock {
                        range: range.clone(),
                        kind: "rule",
                    });
                }
                _ => {}
            }
        }
        match event {
            Event::Start(Tag::BlockQuote(_) | Tag::Item) => container_depth += 1,
            Event::End(TagEnd::BlockQuote(_) | TagEnd::Item) => container_depth -= 1,
            Event::Start(Tag::Heading { level, .. }) => {
                in_heading = true;
                current_level = heading_level_to_u8(level);
                current_text.clear();
                current_offset = range.start;
                current_line = lines.line_at(current_offset);
            }
            Event::Text(ref text) | Event::Code(ref text) if in_heading => {
                current_text.push_str(text);
            }
            Event::SoftBreak if in_heading => {
                current_text.push(' ');
            }
            Event::End(TagEnd::Heading(_)) if in_heading => {
                if collect_blocks && headings.len() == MAX_SEMANTIC_HEADINGS {
                    return StructureExtraction::limit(
                        headings,
                        blocks,
                        "Markdown heading count",
                        MAX_SEMANTIC_HEADINGS,
                    );
                }
                headings.push(HeadingPos {
                    level: current_level,
                    in_container: container_depth != 0,
                    text: current_text.clone(),
                    line: current_line,
                    offset: current_offset,
                    end: range.end,
                });
                in_heading = false;
            }
            _ => {}
        }
    }

    StructureExtraction {
        headings,
        blocks,
        limit_exceeded: None,
    }
}

fn is_block_tag(tag: &Tag<'_>) -> bool {
    matches!(
        tag,
        Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::BlockQuote(_)
            | Tag::CodeBlock(_)
            | Tag::HtmlBlock
            | Tag::List(_)
            | Tag::Item
            | Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::Table(_)
            | Tag::TableHead
            | Tag::TableRow
            | Tag::TableCell
            | Tag::MetadataBlock(_)
    )
}

fn is_block_end(tag: TagEnd) -> bool {
    matches!(
        tag,
        TagEnd::Paragraph
            | TagEnd::Heading(_)
            | TagEnd::BlockQuote(_)
            | TagEnd::CodeBlock
            | TagEnd::HtmlBlock
            | TagEnd::List(_)
            | TagEnd::Item
            | TagEnd::FootnoteDefinition
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::Table
            | TagEnd::TableHead
            | TagEnd::TableRow
            | TagEnd::TableCell
            | TagEnd::MetadataBlock(_)
    )
}

fn markdown_block_kind(tag: &Tag<'_>) -> &'static str {
    match tag {
        Tag::Paragraph => "paragraph",
        Tag::Heading { .. } => "heading",
        Tag::BlockQuote(_) => "quote",
        Tag::CodeBlock(_) => "code",
        Tag::HtmlBlock => "html",
        Tag::List(_) => "list",
        Tag::Table(_) => "table",
        Tag::MetadataBlock(_) => "metadata",
        _ => "other",
    }
}

/// Use the editor's ordered property names. An invalid mapping leaves the
/// other patch targets available.
fn extract_frontmatter_keys(content: &str) -> Vec<String> {
    let Ok(Some((fields, _))) = frontmatter::editable_frontmatter(content) else {
        return Vec::new();
    };
    fields
        .into_keys()
        .filter_map(|key| match key {
            serde_yaml::Value::String(name) => Some(name),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Extract all headings from markdown content.
pub fn extract_headings(content: &str) -> Vec<Heading> {
    without_offsets(extract_headings_with_offsets(content))
}

fn without_offsets(headings: Vec<HeadingPos>) -> Vec<Heading> {
    headings
        .into_iter()
        .map(|h| Heading {
            level: h.level,
            text: h.text,
            line: h.line,
        })
        .collect()
}

/// Only a matching marker needs a Markdown parse to distinguish prose from
/// code and YAML. The index scans all three kinds of marker on the same note.
pub(super) struct Prose<'a> {
    source: &'a str,
    exclusions: OnceCell<Vec<Range<usize>>>,
}

impl<'a> Prose<'a> {
    pub(super) fn new(source: &'a str) -> Self {
        Self {
            source,
            exclusions: OnceCell::new(),
        }
    }

    /// Indexing needs headings even when the note has no prose markers.
    /// Keep code-only notes free of per-span allocations in that case.
    pub(super) fn with_headings(source: &'a str) -> (Option<Self>, Vec<Heading>) {
        if !WIKILINK_RE.is_match(source)
            && !INLINE_TAG_RE.is_match(source)
            && !BLOCK_REF_RE.is_match(source)
        {
            return (None, extract_headings(source));
        }
        let mut ranges = Vec::new();
        let structure = extract_structure(source, false, Some(&mut ranges));
        let prose = Self {
            source,
            exclusions: OnceCell::from(ranges),
        };
        (Some(prose), without_offsets(structure.headings))
    }

    fn excludes(&self, offset: usize) -> bool {
        let ranges = self
            .exclusions
            .get_or_init(|| code_block_ranges(self.source));
        is_in_code_block(offset, ranges)
    }

    pub(super) fn inline_tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = INLINE_TAG_RE
            .captures_iter(self.source)
            .filter_map(|cap| {
                let tag = cap.get(1)?;
                (!self.excludes(tag.start())).then(|| tag.as_str().to_owned())
            })
            .collect();
        tags.sort_unstable();
        tags.dedup();
        tags
    }

    pub(super) fn wikilinks(&self) -> Vec<WikiLink> {
        let mut lines = LineCursor::new(self.source);
        WIKILINK_RE
            .captures_iter(self.source)
            .filter_map(|cap| {
                let full = cap.get(0)?;
                if self.excludes(full.start()) {
                    return None;
                }
                let inner = cap.get(1)?.as_str();
                let line = lines.line_at(full.start());
                Some(parse_wikilink_inner(full.as_str(), inner, line))
            })
            .collect()
    }

    fn block_ref_ids(&self) -> impl Iterator<Item = regex::Match<'a>> + '_ {
        BLOCK_REF_RE.captures_iter(self.source).filter_map(|cap| {
            let id = cap.get(1)?;
            (!self.excludes(id.start())).then_some(id)
        })
    }

    pub(super) fn block_refs(&self) -> Vec<String> {
        self.block_ref_ids()
            .map(|id| id.as_str().to_owned())
            .collect()
    }
}

/// Extract sorted, unique inline tags outside code and frontmatter.
pub fn extract_inline_tags(content: &str) -> Vec<String> {
    Prose::new(content).inline_tags()
}

/// Extract all wikilinks outside code and frontmatter, including aliases,
/// heading and block references, and links to the current note.
pub fn extract_wikilinks(content: &str) -> Vec<WikiLink> {
    Prose::new(content).wikilinks()
}

/// Block IDs at the end of a physical line, outside code and frontmatter.
pub fn extract_block_refs(content: &str) -> Vec<String> {
    Prose::new(content).block_refs()
}

pub(super) struct BlockRef {
    pub line: Range<usize>,
    pub marker_start: usize,
    pub end_with_newline: usize,
}

pub(super) fn find_block_ref(content: &str, block_id: &str) -> Option<BlockRef> {
    let id = Prose::new(content)
        .block_ref_ids()
        .find(|id| id.as_str() == block_id)?;
    let marker_start = id.start() - 1; // ASCII caret preceding the captured ID.
    let start = content[..marker_start]
        .rfind('\n')
        .map_or_else(|| frontmatter::split_bom(content).0.len(), |i| i + 1);
    let (end, end_with_newline) = match content[id.end()..].find('\n') {
        Some(offset) => {
            let lf = id.end() + offset;
            let end = if content.as_bytes()[lf - 1] == b'\r' {
                lf - 1
            } else {
                lf
            };
            (end, lf + 1)
        }
        None => (content.len(), content.len()),
    };
    Some(BlockRef {
        line: start..end,
        marker_start,
        end_with_newline,
    })
}

/// Build a [`DocumentMap`] for a note (headings, block refs, frontmatter fields).
pub fn build_document_map(content: &str) -> DocumentMap {
    let headings = extract_headings(content)
        .into_iter()
        .map(|h| format!("{} {}", "#".repeat(h.level as usize), h.text))
        .collect();

    let block_refs = extract_block_refs(content);
    let frontmatter_fields = extract_frontmatter_keys(content);

    DocumentMap {
        headings,
        block_refs,
        frontmatter_fields,
    }
}

/// Find the byte range of a heading section.
///
/// `heading_path` supports nested headings separated by `delimiter`,
/// e.g. `"Introduction::Background"` with delimiter `"::"`.
///
/// The range spans from the heading line to just before the next heading of the
/// same or higher level (or EOF / end of the parent section).
pub fn find_heading_range(
    content: &str,
    heading_path: &str,
    delimiter: &str,
) -> Option<(usize, usize)> {
    let headings = extract_headings_with_offsets(content);
    let segments: Vec<&str> = heading_path.split(delimiter).map(str::trim).collect();

    let mut search_start = 0usize;
    let mut search_end = content.len();

    for segment in &segments {
        let idx = headings.iter().position(|h| {
            h.offset >= search_start
                && h.offset < search_end
                && h.text.eq_ignore_ascii_case(segment)
        })?;

        let level = headings[idx].level;
        search_start = headings[idx].offset;

        search_end = headings[idx + 1..]
            .iter()
            .find(|h| h.offset < search_end && h.level <= level)
            .map(|h| h.offset)
            .unwrap_or(search_end);
    }

    Some((search_start, search_end))
}

/// Find the byte range of the line containing a block reference (`^blockid`).
pub fn find_block_ref_range(content: &str, block_id: &str) -> Option<(usize, usize)> {
    let block = find_block_ref(content, block_id)?;
    Some((block.line.start, block.line.end))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // ── extract_headings ─────────────────────────────────────────────

    #[test]
    fn headings_basic() {
        let content = "# Title\n\nSome text.\n\n## Section\n\nMore text.\n\n### Sub\n";
        let h = extract_headings(content);

        assert_eq!(h.len(), 3);
        assert_eq!(h[0].level, 1);
        assert_eq!(h[0].text, "Title");
        assert_eq!(h[0].line, 0);
        assert_eq!(h[1].level, 2);
        assert_eq!(h[1].text, "Section");
        assert_eq!(h[2].level, 3);
        assert_eq!(h[2].text, "Sub");
    }

    #[test]
    fn headings_with_inline_code() {
        let content = "# The `foo` method\n";
        let h = extract_headings(content);

        assert_eq!(h.len(), 1);
        assert_eq!(h[0].text, "The foo method");
    }

    #[test]
    fn headings_with_frontmatter() {
        let content = "---\ntitle: Hello\n---\n\n# Real Heading\n";
        let h = extract_headings(content);

        assert_eq!(h.len(), 1);
        assert_eq!(h[0].text, "Real Heading");
    }

    #[test]
    fn headings_empty_content() {
        assert!(extract_headings("").is_empty());
        assert!(extract_headings("No headings here.").is_empty());
    }

    #[test]
    fn heading_offsets_and_lines_preserve_crlf_and_setext() {
        let content = "---\r\ntags: [x]\r\n---\r\n\r\n# First\r\nbody\r\n\r\nSecond\r\n======\r\n";
        let headings = extract_headings_with_offsets(content);
        assert_eq!(headings.len(), 2);
        assert_eq!(headings[0].line, 4);
        assert_eq!(headings[1].line, 7);
        assert_eq!(headings[0].offset, content.find("# First").unwrap());
        assert_eq!(headings[1].offset, content.find("Second").unwrap());
        assert!(content[headings[1].offset..headings[1].end].contains("======"));
    }

    #[cfg(has_embeddings)]
    #[test]
    fn semantic_structure_preserves_outer_blocks_and_ignores_code_headings() {
        let content =
            "# Real\n\n- first\n- second\n\n| A | B |\n| - | - |\n| 1 | 2 |\n\n```\n# fake\n```\n";
        let structure = markdown_structure(content).unwrap();
        assert_eq!(structure.headings.len(), 1);
        assert!(structure.blocks.iter().any(|block| block.kind == "list"));
        assert!(structure.blocks.iter().any(|block| block.kind == "table"));
        assert!(structure.blocks.iter().any(|block| block.kind == "code"));
        assert!(
            structure
                .blocks
                .windows(2)
                .all(|blocks| blocks[0].range.end <= blocks[1].range.start)
        );
    }

    #[cfg(has_embeddings)]
    #[test]
    fn semantic_structure_limits_do_not_truncate_ordinary_heading_extraction() {
        let content = "# Heading\n".repeat(MAX_SEMANTIC_HEADINGS + 1);
        assert!(matches!(
            markdown_structure(&content),
            Err(VaultError::SemanticResourceLimit { .. })
        ));
        assert_eq!(extract_headings(&content).len(), MAX_SEMANTIC_HEADINGS + 1);
        let blocks = "paragraph\n\n".repeat(MAX_SEMANTIC_BLOCKS + 1);
        assert!(matches!(
            markdown_structure(&blocks),
            Err(VaultError::SemanticResourceLimit { .. })
        ));
    }

    #[cfg(has_embeddings)]
    #[test]
    fn inline_allocation_preflight_matches_code_exclusion_dialect() {
        let content = "| A | B |\n| --- | --- |\n| a | b | `text #hidden` |\n";
        let exclusions = code_block_ranges(content);
        assert!(!exclusions.is_empty());
        let bound = inline_tag_allocation_bound(content);
        let tags = extract_inline_tags(content);
        let actual = exclusions.capacity() * std::mem::size_of::<Range<usize>>()
            + tags.capacity() * std::mem::size_of::<String>()
            + tags.iter().map(String::capacity).sum::<usize>();
        assert!(bound >= actual, "{bound} < {actual}");
    }

    #[cfg(has_embeddings)]
    #[test]
    fn inline_preflight_does_not_allocate_tag_records_for_code() {
        let content = format!("```\n{}\n```\n", "#tag ".repeat(10_000));
        let bound = inline_tag_allocation_bound(&content);
        assert_eq!(
            bound,
            allocation_capacity_bound(1) * std::mem::size_of::<Range<usize>>()
        );
    }

    #[cfg(has_embeddings)]
    #[test]
    fn inline_tags_without_candidates_need_no_exclusion_storage() {
        let content = "```\ncode without tags\n```\n\n`inline code` and ordinary prose.\n";
        assert_eq!(inline_tag_allocation_bound(content), 0);
        assert!(extract_inline_tags(content).is_empty());
    }

    // ── extract_wikilinks ────────────────────────────────────────────

    #[test]
    fn wikilink_simple() {
        let content = "See [[note]] for details.";
        let links = extract_wikilinks(content);

        assert_eq!(links.len(), 1);
        assert_eq!(links[0].raw, "[[note]]");
        assert_eq!(links[0].target, "note");
        assert!(links[0].heading.is_none());
        assert!(links[0].block_ref.is_none());
        assert!(links[0].alias.is_none());
    }

    #[test]
    fn wikilink_with_alias() {
        let links = extract_wikilinks("Check [[note|display text]].");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "note");
        assert_eq!(links[0].alias.as_deref(), Some("display text"));
    }

    #[test]
    fn wikilink_with_heading() {
        let links = extract_wikilinks("Go to [[note#section]].");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "note");
        assert_eq!(links[0].heading.as_deref(), Some("section"));
    }

    #[test]
    fn wikilink_with_block_ref() {
        let links = extract_wikilinks("See [[note#^abc123]].");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "note");
        assert_eq!(links[0].block_ref.as_deref(), Some("abc123"));
        assert!(links[0].heading.is_none());
    }

    #[test]
    fn wikilink_self_reference() {
        let links = extract_wikilinks("Jump to [[#heading]].");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "");
        assert_eq!(links[0].heading.as_deref(), Some("heading"));
    }

    #[test]
    fn wikilink_with_path() {
        let links = extract_wikilinks("[[folder/subfolder/note]]");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "folder/subfolder/note");
    }

    #[test]
    fn wikilink_heading_and_alias() {
        let links = extract_wikilinks("[[note#heading|alias]]");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "note");
        assert_eq!(links[0].heading.as_deref(), Some("heading"));
        assert_eq!(links[0].alias.as_deref(), Some("alias"));
    }

    #[test]
    fn wikilink_table_aliases_keep_raw_text_and_line_numbers() {
        for (raw, heading, block) in [
            (r"[[Books/Guide\|Read]]", None, None),
            (
                r"[[Books/Guide#Train times\|Read]]",
                Some("Train times"),
                None,
            ),
            (r"[[Books/Guide#^gate\|Read]]", None, Some("gate")),
        ] {
            let table = format!("| Link |\n| --- |\n| {raw} |\n");
            let links = extract_wikilinks(&table);
            assert_eq!(links.len(), 1);
            let link = &links[0];
            assert_eq!(link.raw, raw);
            assert_eq!(link.line, 2);
            assert_eq!(link.target, "Books/Guide");
            assert_eq!(link.heading.as_deref(), heading);
            assert_eq!(link.block_ref.as_deref(), block);
            assert_eq!(link.alias.as_deref(), Some("Read"));
        }
    }

    #[test]
    fn wikilink_only_unescapes_the_alias_separator() {
        let links = extract_wikilinks(r"[[Books\Guide|A\B]] [[Books\Guide]] [[Guide\|]]");
        assert_eq!(links.len(), 3);
        assert_eq!(links[0].target, r"Books\Guide");
        assert_eq!(links[0].alias.as_deref(), Some(r"A\B"));
        assert_eq!(links[1].target, r"Books\Guide");
        assert_eq!(links[2].target, "Guide");
        assert!(links[2].alias.is_none());
    }

    #[test]
    fn wikilink_in_code_block_excluded() {
        let content = "Real [[link]]\n\n```\n[[not-a-link]]\n```\n";
        let links = extract_wikilinks(content);

        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "link");
    }

    #[test]
    fn wikilink_in_inline_code_excluded() {
        let content = "Real [[link]] and `[[not-a-link]]` here.";
        let links = extract_wikilinks(content);

        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "link");
    }

    #[test]
    fn wikilinks_line_numbers() {
        let content = "[[a]]\ntext\n[[b]]\n";
        let links = extract_wikilinks(content);

        assert_eq!(links.len(), 2);
        assert_eq!(links[0].line, 0);
        assert_eq!(links[1].line, 2);
    }

    #[test]
    fn prose_preserves_line_numbers_through_code_and_multiline_links() {
        let source = concat!(
            "---\r\nkey: '[[yaml]] #yaml'\r\n---\r\n",
            "Café [[α]] [[β]] #tag ^first\r\n",
            "\r\n```\r\n[[code]] #code ^code\r\n```\r\n",
            "`[[inline]] #hidden` [[two\nlines]]\r\n",
            "🏔 [[last]] #tag ^last\n",
        );
        let prose = Prose::new(source);
        assert_eq!(prose.inline_tags(), ["tag"]);
        assert_eq!(prose.block_refs(), ["first", "last"]);
        let links = prose.wikilinks();
        assert_eq!(
            links
                .iter()
                .map(|link| (link.target.as_str(), link.line))
                .collect::<Vec<_>>(),
            [("α", 3), ("β", 3), ("two\nlines", 8), ("last", 10)],
        );
    }

    #[test]
    fn indexed_headings_and_prose_use_the_same_markdown_dialect() {
        let content = concat!(
            "---\nname: '[[hidden]] #secret'\n---\n",
            "# Use `[[code]] #sample` here\n",
            "Actual [[target]] #visible ^allowed\n\n",
            "| A | B |\n| --- | --- |\n| a | b | `[[extra]] #hidden` |\n\n",
            "    [[indented]] #hidden ^id\n\n",
            "~~~\n## ignored\n[[fenced]] #no ^block\n~~~\n",
            "Other\n-----\n",
        );
        let (prose, headings) = Prose::with_headings(content);
        assert_eq!(headings.len(), 2);
        assert_eq!(headings[0].text, "Use [[code]] #sample here");
        assert_eq!(headings[1].text, "Other");
        let prose = prose.unwrap();
        assert_eq!(prose.inline_tags(), ["visible"]);
        assert_eq!(prose.block_refs(), ["allowed"]);
        let links = prose.wikilinks();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "target");
        assert_eq!(links[0].line, 4);
    }

    #[test]
    fn prose_without_candidates_does_not_collect_code_ranges() {
        let prose = Prose::new("# Title\n\n`inline`\n\n```\ncode\n```\n");
        assert!(prose.wikilinks().is_empty());
        assert!(prose.inline_tags().is_empty());
        assert!(prose.block_refs().is_empty());
        assert!(prose.exclusions.get().is_none());
        let (indexed, headings) = Prose::with_headings(prose.source);
        assert!(indexed.is_none());
        assert_eq!(headings[0].text, "Title");
    }

    // ── extract_inline_tags ──────────────────────────────────────────

    #[test]
    fn tags_basic() {
        let content = "Some #rust and #mcp tags.";
        let tags = extract_inline_tags(content);

        assert_eq!(tags, vec!["mcp", "rust"]);
    }

    #[test]
    fn tags_nested() {
        let content = "Tagged #lang/rust here.";
        let tags = extract_inline_tags(content);

        assert_eq!(tags, vec!["lang/rust"]);
    }

    #[test]
    fn tags_at_line_start() {
        let content = "#tag at start\n#another at start";
        let tags = extract_inline_tags(content);

        assert_eq!(tags, vec!["another", "tag"]);
    }

    #[test]
    fn tags_skip_code_block() {
        let content = "#real\n\n```\n#not-a-tag\n```\n\n#also-real\n";
        let tags = extract_inline_tags(content);

        assert_eq!(tags, vec!["also-real", "real"]);
    }

    #[test]
    fn tags_skip_inline_code() {
        let content = "#real and `#fake` here.";
        let tags = extract_inline_tags(content);

        assert_eq!(tags, vec!["real"]);
    }

    #[test]
    fn tags_numeric_rejected() {
        let content = "Issue #123 is not a tag.";
        let tags = extract_inline_tags(content);

        assert!(tags.is_empty());
    }

    #[test]
    fn tags_deduplicated() {
        let content = "#rust is great. #rust again.";
        let tags = extract_inline_tags(content);

        assert_eq!(tags, vec!["rust"]);
    }

    #[test]
    fn tags_not_from_heading_markers() {
        let content = "# Heading\n\n## Another Heading\n";
        let tags = extract_inline_tags(content);

        assert!(tags.is_empty());
    }

    #[test]
    fn tags_skip_frontmatter() {
        let content = "---\ntags: [rust]\n---\n\n#visible\n";
        let tags = extract_inline_tags(content);

        assert_eq!(tags, vec!["visible"]);
    }

    // ── extract_block_refs ───────────────────────────────────────────

    #[test]
    fn block_refs_basic() {
        let content = "Some text ^abc123\nMore text ^def456\n";
        let refs = extract_block_refs(content);

        assert_eq!(refs, vec!["abc123", "def456"]);
    }

    #[test]
    fn block_refs_with_trailing_whitespace() {
        let content = "Text ^myref   \n";
        let refs = extract_block_refs(content);

        assert_eq!(refs, vec!["myref"]);
    }

    #[test]
    fn block_refs_standalone() {
        let content = "^standalone\n";
        let refs = extract_block_refs(content);

        assert_eq!(refs, vec!["standalone"]);
    }

    #[test]
    fn block_refs_with_dashes() {
        let content = "Line ^my-block-ref\n";
        let refs = extract_block_refs(content);

        assert_eq!(refs, vec!["my-block-ref"]);
    }

    #[test]
    fn block_refs_empty_content() {
        assert!(extract_block_refs("").is_empty());
        assert!(extract_block_refs("no refs here").is_empty());
    }

    // ── find_heading_range ──────────────────────────────────────────

    #[test]
    fn heading_range_simple() {
        let content = "# Intro\n\nText here.\n\n# Next\n\nMore.\n";
        let range = find_heading_range(content, "Intro", "::");

        assert!(range.is_some());
        let (start, end) = range.unwrap();
        let section = &content[start..end];
        assert!(section.starts_with("# Intro"));
        assert!(!section.contains("# Next"));
    }

    #[test]
    fn heading_range_nested() {
        let content = "\
# A
## B
Some B content.
## C
Some C content.
# D
";
        let range = find_heading_range(content, "A::B", "::");

        assert!(range.is_some());
        let (start, end) = range.unwrap();
        let section = &content[start..end];
        assert!(section.starts_with("## B"));
        assert!(section.contains("Some B content."));
        assert!(!section.contains("## C"));
    }

    #[test]
    fn heading_range_to_eof() {
        let content = "# Only\n\nContent until end.";
        let range = find_heading_range(content, "Only", "::");

        assert!(range.is_some());
        let (start, end) = range.unwrap();
        assert_eq!(start, 0);
        assert_eq!(end, content.len());
    }

    #[test]
    fn heading_range_not_found() {
        let content = "# Exists\n\nContent.";
        assert!(find_heading_range(content, "Missing", "::").is_none());
    }

    #[test]
    fn heading_range_custom_delimiter() {
        let content = "# A\n## B\nContent.\n# C\n";
        let range = find_heading_range(content, "A/B", "/");

        assert!(range.is_some());
        let (start, end) = range.unwrap();
        let section = &content[start..end];
        assert!(section.starts_with("## B"));
    }

    // ── find_block_ref_range ────────────────────────────────────────

    #[test]
    fn block_ref_range_found() {
        let content = "First line\nImportant text ^myref\nThird line\n";
        let range = find_block_ref_range(content, "myref");

        assert!(range.is_some());
        let (start, end) = range.unwrap();
        let line = &content[start..end];
        assert!(line.contains("Important text"));
        assert!(line.contains("^myref"));
    }

    #[test]
    fn block_ref_range_not_found() {
        let content = "No block refs here.\n";
        assert!(find_block_ref_range(content, "missing").is_none());
    }

    #[test]
    fn block_ref_range_standalone() {
        let content = "Line above\n^solo\nLine below\n";
        let range = find_block_ref_range(content, "solo");

        assert!(range.is_some());
        let (start, end) = range.unwrap();
        assert_eq!(&content[start..end], "^solo");
    }

    // ── build_document_map ──────────────────────────────────────────

    #[test]
    fn document_map_full() {
        let content = "\
---
tags: [rust]
2026: Jan
True: x
true: y
null: z
終: last
date: 2026-03-19
---

# Introduction

Some text ^ref1

## Details

More text ^ref2
";
        let map = build_document_map(content);

        assert_eq!(map.headings, vec!["# Introduction", "## Details"]);
        assert_eq!(map.block_refs, vec!["ref1", "ref2"]);
        assert_eq!(
            map.frontmatter_fields,
            ["tags", "2026", "True", "true", "null", "終", "date"]
        );
    }

    #[test]
    fn document_map_keeps_body_targets_without_invalid_properties() {
        for yaml in [
            "alpha: 1\nalpha: 2",
            "2026: Jan\n'2026': Feb\nkept: yes",
            "name: [one, two",
            "- list\n- items",
        ] {
            let map = build_document_map(&format!("---\n{yaml}\n---\n# Main\nText ^entry\n"));
            assert!(map.frontmatter_fields.is_empty(), "{yaml}");
            assert_eq!(map.headings, ["# Main"]);
            assert_eq!(map.block_refs, ["entry"]);
        }
    }

    #[test]
    fn document_map_no_frontmatter() {
        let content = "# Just a heading\n\nBody text.\n";
        let map = build_document_map(content);

        assert_eq!(map.headings, vec!["# Just a heading"]);
        assert!(map.block_refs.is_empty());
        assert!(map.frontmatter_fields.is_empty());
    }

    #[test]
    fn document_map_empty() {
        let map = build_document_map("");

        assert!(map.headings.is_empty());
        assert!(map.block_refs.is_empty());
        assert!(map.frontmatter_fields.is_empty());
    }

    // ── edge cases ──────────────────────────────────────────────────

    #[test]
    fn empty_content_all_extractors() {
        let content = "";
        assert!(extract_headings(content).is_empty());
        assert!(extract_inline_tags(content).is_empty());
        assert!(extract_wikilinks(content).is_empty());
        assert!(extract_block_refs(content).is_empty());
    }

    #[test]
    fn code_block_only_content() {
        let content = "```\n# not heading\n[[not-link]]\n#not-tag\n^not-ref\n```\n";
        assert!(extract_headings(content).is_empty());
        assert!(extract_wikilinks(content).is_empty());
        assert!(extract_inline_tags(content).is_empty());
        assert!(extract_block_refs(content).is_empty());
    }

    #[test]
    fn block_refs_skip_code_block() {
        let content = "Real text ^real-ref\n\n```\n^fake-ref\n```\n\nAnother ^also-real\n";
        let refs = extract_block_refs(content);
        assert_eq!(refs, vec!["real-ref", "also-real"]);
    }

    #[test]
    fn heading_range_case_insensitive() {
        let content = "# My Title\n\nContent here.\n\n# Other\n";
        let range = find_heading_range(content, "my title", "::");
        assert!(range.is_some());
        let (start, _) = range.unwrap();
        assert_eq!(start, 0);
    }
}
