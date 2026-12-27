//! Shared search utility functions used by both MCP tools and the semantic daemon.

use std::path::PathBuf;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::Serialize;

use crate::error::{VaultError, VaultResult};
use crate::models::{SearchField, SearchMatch, SearchResult};

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct LexicalResult {
    pub(crate) path: PathBuf,
    #[schemars(with = "Vec<SearchWindow<'static>>")]
    pub(super) matches: Snippets,
    pub(super) score: Option<f64>,
}

impl LexicalResult {
    pub(crate) fn has_grouped_matches(&self) -> bool {
        !self.matches.also.is_empty()
    }
}

/// Public Rust searches always request separate matches.
pub(super) fn separate_results(hits: Vec<LexicalResult>) -> Vec<SearchResult> {
    hits.into_iter()
        .map(|hit| SearchResult {
            path: hit.path,
            matches: hit.matches.windows,
            score: hit.score,
        })
        .collect()
}

#[derive(Serialize, JsonSchema)]
struct SearchWindow<'a> {
    #[serde(flatten)]
    first: &'a SearchMatch,
    /// Later matches in this context, in source order. Only present for grouped matches.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    #[schemars(length(min = 1))]
    also: &'a [MatchPosition],
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
struct MatchPosition {
    /// Zero-based line in the original note.
    line: usize,
    /// Zero-based Unicode scalar offset in the shared context.
    match_start: usize,
    /// Exclusive Unicode scalar offset in the shared context.
    match_end: usize,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Snippets {
    pub(super) windows: Vec<SearchMatch>,
    // Indexed by window. Keep separate Rust searches free of per-match overhead.
    also: Vec<Vec<MatchPosition>>,
    // Original charges, including all repeated context.
    count: usize,
    bytes: usize,
}

impl Serialize for Snippets {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.also.is_empty() {
            return self.windows.serialize(serializer);
        }
        serializer.collect_seq(
            self.windows
                .iter()
                .enumerate()
                .map(|(i, first)| SearchWindow {
                    first,
                    also: self.also.get(i).map_or(&[], Vec::as_slice),
                }),
        )
    }
}

/// Each attempt owns its counters and shares the request's cancellation check.
#[derive(Clone)]
pub(crate) struct SnippetBudget {
    pub(super) context_len: usize,
    max_matches_per_file: usize,
    group_matches: bool,
    matches_left: usize,
    bytes_left: usize,
    cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl SnippetBudget {
    pub(crate) fn bounded(context_len: usize, max_matches_per_file: Option<usize>) -> Self {
        Self {
            context_len,
            max_matches_per_file: max_matches_per_file.unwrap_or(usize::MAX),
            group_matches: false,
            matches_left: 16_384,
            bytes_left: 4 * 1024 * 1024,
            cancelled: None,
        }
    }

    pub(super) fn unbounded(context_len: usize) -> Self {
        Self {
            context_len,
            max_matches_per_file: usize::MAX,
            group_matches: false,
            matches_left: usize::MAX,
            bytes_left: usize::MAX,
            cancelled: None,
        }
    }

    pub(crate) fn group_matches(mut self, enabled: bool) -> Self {
        self.group_matches = enabled && self.context_len > 0;
        self
    }

    pub(crate) fn cancel_if(mut self, check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.cancelled = Some(Arc::new(check));
        self
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.as_ref().is_some_and(|check| check())
    }

    pub(super) fn check_cancelled(&self) -> VaultResult<()> {
        if self.is_cancelled() {
            return Err(VaultError::Other("search cancelled".into()));
        }
        Ok(())
    }

    fn charge(&mut self, matches: usize, bytes: usize) -> VaultResult<()> {
        for (resource, actual, limit) in [
            (VaultError::SNIPPET_COUNT, matches, self.matches_left),
            (VaultError::SNIPPET_BYTES, bytes, self.bytes_left),
        ] {
            if actual > limit {
                return Err(VaultError::SemanticResourceLimit {
                    resource: resource.to_owned(),
                    actual,
                    limit,
                });
            }
        }
        self.matches_left -= matches;
        self.bytes_left -= bytes;
        Ok(())
    }

    /// Workers use copies of the remaining budget. Charge only selected files
    /// in result order, independent of when each worker finishes.
    pub(super) fn include(&mut self, matches: &Snippets) -> VaultResult<()> {
        self.charge(matches.count, matches.bytes)
    }

    /// Regex matches arrive in source order. Count each newline only once, including
    /// those inside the previous match. Context lengths and offsets use chars.
    pub(super) fn find_matches(
        &mut self,
        content: &str,
        regex: &regex::Regex,
    ) -> VaultResult<Snippets> {
        self.check_cancelled()?;
        let mut lines = super::parser::LineCursor::new(content);
        let mut hits = Snippets::default();
        let mut window_end = 0;
        let mut previous_match_end = 0;
        let mut match_end = 0;
        for matched in regex.find_iter(content).take(self.max_matches_per_file) {
            let start = matched.start();
            let from = content[..start]
                .char_indices()
                .rev()
                .nth(self.context_len)
                .map_or(0, |(offset, ch)| offset + ch.len_utf8());
            let to = content[matched.end()..]
                .char_indices()
                .nth(self.context_len)
                .map_or(content.len(), |(offset, _)| matched.end() + offset);
            self.charge(1, to - from)?;
            hits.count += 1;
            hits.bytes += to - from;
            let line = lines.line_at(start);
            let length = matched.as_str().chars().count();
            if self.group_matches
                && from <= window_end
                && let Some(window) = hits.windows.last_mut()
            {
                // Ordered, disjoint matches move both window boundaries forward.
                // Count only the gap since the last match, never a growing prefix.
                let match_start = match_end + content[previous_match_end..start].chars().count();
                match_end = match_start + length;
                window.context.push_str(&content[window_end..to]);
                hits.also.resize_with(hits.windows.len(), Vec::new);
                hits.also[hits.windows.len() - 1].push(MatchPosition {
                    line,
                    match_start,
                    match_end,
                });
            } else {
                let match_start = content[from..start].chars().count();
                match_end = match_start + length;
                hits.windows.push(SearchMatch {
                    line,
                    context: content[from..to].to_owned(),
                    match_start,
                    match_end,
                });
            }
            window_end = to;
            previous_match_end = matched.end();
        }
        Ok(hits)
    }
}

/// Match only positive literals, in query order. The ranking query has already
/// been validated. Reuse its grammar so escaped and quoted text stays intact.
pub(super) fn compile_ranked_query_regex(
    query: &str,
    fields: Option<&[SearchField]>,
) -> VaultResult<Option<regex::Regex>> {
    use tantivy::query_grammar::{Occur, UserInputAst, UserInputLeaf, parse_query};

    // Tags alone are whitespace-separated facets and bypass the text parser.
    if fields.is_some_and(|fs| fs.iter().all(|f| matches!(f, SearchField::Tags))) {
        return compile_literal_regex(query.split_whitespace());
    }

    let ast = parse_query(query).map_err(|_| {
        tantivy::TantivyError::InvalidArgument("Invalid indexed search expression".into())
    })?;
    let mut pending = vec![ast];
    let mut literals = Vec::new();
    while let Some(node) = pending.pop() {
        match node {
            UserInputAst::Clause(children) => {
                for (occur, child) in children.into_iter().rev() {
                    if occur != Some(Occur::MustNot) {
                        pending.push(child);
                    }
                }
            }
            UserInputAst::Boost(child, _) => pending.push(*child),
            UserInputAst::Leaf(leaf) => match *leaf {
                UserInputLeaf::Literal(literal) => literals.push(literal.phrase),
                UserInputLeaf::Set { elements, .. } => literals.extend(elements),
                _ => {}
            },
        }
    }
    compile_literal_regex(literals.iter().map(String::as_str))
}

pub(super) fn compile_literal_regex<'a>(
    terms: impl Iterator<Item = &'a str>,
) -> VaultResult<Option<regex::Regex>> {
    let pattern = terms
        .filter(|text| !text.trim().is_empty())
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join("|");
    if pattern.is_empty() {
        return Ok(None);
    }
    regex::Regex::new(&format!("(?i){pattern}"))
        .map(Some)
        .map_err(|source| VaultError::InvalidRegex {
            pattern: "search literals".into(),
            source,
        })
}

/// Min-max normalize BM25 scores to `[0, 1]`.
///
/// When all scores are identical, each normalized score is `1.0`.
/// Non-finite scores (NaN, infinity) are silently filtered out.
#[cfg(any(has_embeddings, test))]
pub(crate) fn normalize_bm25_scores(hits: &[(PathBuf, f32)]) -> Vec<(PathBuf, f32)> {
    if hits.is_empty() {
        return Vec::new();
    }

    let finite_hits: Vec<_> = hits.iter().filter(|(_, s)| s.is_finite()).collect();
    if finite_hits.is_empty() {
        return Vec::new();
    }

    let min = finite_hits
        .iter()
        .map(|(_, score)| *score)
        .fold(f32::INFINITY, f32::min);
    let max = finite_hits
        .iter()
        .map(|(_, score)| *score)
        .fold(f32::NEG_INFINITY, f32::max);
    let range = max - min;

    finite_hits
        .iter()
        .map(|(path, score)| {
            let normalized = if range == 0.0 {
                1.0
            } else {
                (score - min) / range
            };
            ((*path).clone(), normalized)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn ranked_snippets_match_positive_literals_in_source_order() {
        let text = "and or not badger 🪶 Rose   display, rose display, \"Delta\" [3]";
        let words = &["Rose", "display", "rose", "display"][..];
        for (query, expected) in [
            ("rose display", words),
            ("rose AND display", words),
            ("+display +rose", words),
            ("(body:rose OR display)^2 -(bad OR x)", words),
            ("body:IN [rose display]", words),
            ("display NOT bad", &["display", "display"]),
            ("and", &["and"]),
            (r#""AND""#, &["and"]),
            (r#"body:"rose display""#, &["rose display"]),
            ("'rose   display'", &["Rose   display"]),
            (r#""\"Delta\" [3]""#, &["\"Delta\" [3]"]),
            (r#"rose OR "" OR " ""#, &["Rose", "rose"]),
        ] {
            let re = compile_ranked_query_regex(query, None).unwrap().unwrap();
            let found: Vec<_> = re.find_iter(text).map(|m| m.as_str()).collect();
            assert_eq!(found, expected, "{query}");
        }
    }

    #[test]
    fn ranked_snippets_distinguish_syntax_from_facet_text() {
        for query in ["*", "* -bad", "body:[a TO z]"] {
            assert!(compile_ranked_query_regex(query, None).unwrap().is_none());
        }
        assert!(compile_ranked_query_regex("AND", None).is_err());
        let tags = compile_ranked_query_regex("AND", Some(&[SearchField::Tags]))
            .unwrap()
            .unwrap();
        assert!(tags.is_match("#and"));
    }

    #[test]
    fn match_context_counts_characters_on_both_sides() {
        let content = "x⚓安привет🌱Ωy";
        let re = regex::Regex::new("привет").unwrap();
        let matches = |len| {
            SnippetBudget::unbounded(len)
                .find_matches(content, &re)
                .unwrap()
                .windows
        };
        let hits = matches(2);
        assert_eq!(hits[0].context, "⚓安привет🌱Ω");
        assert_eq!((hits[0].match_start, hits[0].match_end), (2, 8));
        assert_eq!(matches(0)[0].context, "привет");
        assert_eq!(matches(usize::MAX)[0].context, content);
    }

    #[test]
    fn grouped_matches_use_source_boundaries_and_original_lines() {
        let find = |content: &str, pattern: &str, context| {
            let hits = SnippetBudget::bounded(context, None)
                .group_matches(true)
                .find_matches(content, &regex::Regex::new(pattern).unwrap())
                .unwrap();
            serde_json::to_value(hits).unwrap()
        };
        // The first windows touch. The third overlaps. The last two have
        // identical text but a one-character gap between their windows.
        assert_eq!(
            find("🌱a\r\nαβ石a...a...a.", "a|αβ", 1),
            serde_json::json!([
                {"line":0,"context":"🌱a\r\nαβ石a.","match_start":1,"match_end":2,"also":[
                    {"line":1,"match_start":4,"match_end":6},
                    {"line":1,"match_start":7,"match_end":8}
                ]},
                {"line":1,"context":".a.","match_start":1,"match_end":2},
                {"line":1,"context":".a.","match_start":1,"match_end":2}
            ])
        );
        assert_eq!(
            find("🌱a", "", 1),
            serde_json::json!([
                {"line":0,"context":"🌱a","match_start":0,"match_end":0,"also":[
                    {"line":0,"match_start":1,"match_end":1},
                    {"line":0,"match_start":2,"match_end":2}
                ]}
            ])
        );
        assert_eq!(
            find("🌱a", ".", 0),
            serde_json::json!([
                {"line":0,"context":"🌱","match_start":0,"match_end":1},
                {"line":0,"context":"a","match_start":0,"match_end":1}
            ])
        );
    }

    #[test]
    fn grouped_positions_reconstruct_each_original_snippet() {
        let content = "α🌱a\r\nββa⚓...a.....aa\nββa";
        for pattern in ["a|ββ", "", "a\r?\n|ββ"] {
            let regex = regex::Regex::new(pattern).unwrap();
            for context in [1, 2, 20] {
                let budget = SnippetBudget::bounded(context, None);
                let separate = budget.clone().find_matches(content, &regex).unwrap();
                let grouped = budget
                    .group_matches(true)
                    .find_matches(content, &regex)
                    .unwrap();
                let mut originals = separate.windows.iter();
                for (i, first) in grouped.windows.iter().enumerate() {
                    let chars: Vec<_> = first.context.chars().collect();
                    let positions =
                        std::iter::once((first.line, first.match_start, first.match_end)).chain(
                            grouped
                                .also
                                .get(i)
                                .into_iter()
                                .flatten()
                                .map(|m| (m.line, m.match_start, m.match_end)),
                        );
                    for (line, start, end) in positions {
                        let original = originals.next().unwrap();
                        let from = start.saturating_sub(context);
                        let to = (end + context).min(chars.len());
                        assert_eq!(original.line, line);
                        assert_eq!(original.match_start, start - from);
                        assert_eq!(original.match_end, end - from);
                        assert_eq!(original.context, chars[from..to].iter().collect::<String>());
                    }
                }
                assert!(originals.next().is_none());
            }
        }
    }

    #[test]
    fn snippet_budget_counts_repeated_context_in_utf8_bytes() {
        let regex = regex::Regex::new(".").unwrap();
        let mut budget = SnippetBudget::bounded(1024, None);
        // 1,024 overlapping snippets of 4,096 bytes each exactly fill the budget.
        let hits = budget.find_matches(&"🌱".repeat(1024), &regex).unwrap();
        assert_eq!(hits.windows.len(), 1024);
        assert!(matches!(
            budget.find_matches("x", &regex),
            Err(error) if error.is_search_result_limit()
        ));
    }

    #[test]
    fn grouped_workers_charge_original_counts_and_bytes_in_result_order() {
        let regex = regex::Regex::new(".").unwrap();
        for (context, content) in [(1, "x".repeat(16_384)), (1024, "🌱".repeat(1024))] {
            let mut budget = SnippetBudget::bounded(context, None).group_matches(true);
            let full = budget.clone().find_matches(&content, &regex).unwrap();
            let extra = budget.clone().find_matches("x", &regex).unwrap();
            assert_eq!(full.windows.len(), 1);
            budget.include(&full).unwrap();
            assert!(budget.include(&extra).unwrap_err().is_search_result_limit());
        }
    }

    #[test]
    fn match_lines_include_newlines_inside_previous_matches() {
        let source = "intro\r\nα\nβ\n\nα\nβ end\n";
        for pattern in [r"α\nβ", r"(?m)^", r"(?m)$", r"\n", "", r"\w+"] {
            let regex = regex::Regex::new(pattern).unwrap();
            let hits = SnippetBudget::unbounded(3)
                .find_matches(source, &regex)
                .unwrap()
                .windows;
            let expected: Vec<_> = regex.find_iter(source).collect();
            assert_eq!(hits.len(), expected.len());
            for (hit, matched) in hits.iter().zip(expected) {
                let prefix = &source[..matched.start()];
                assert_eq!(hit.line, prefix.matches('\n').count(), "{pattern}");
                let start = prefix.chars().count();
                assert_eq!(hit.match_start, start.min(3));
                assert_eq!(
                    hit.match_end,
                    hit.match_start + matched.as_str().chars().count()
                );
                let context: String = source
                    .chars()
                    .skip(start.saturating_sub(3))
                    .take(hit.match_end + 3)
                    .collect();
                assert_eq!(hit.context, context, "{pattern}");
            }
        }
    }

    // ── normalize_bm25_scores ───────────────────────────────────────

    #[test]
    fn normalize_empty() {
        assert!(normalize_bm25_scores(&[]).is_empty());
    }

    #[test]
    fn normalize_single_score() {
        let hits = vec![(PathBuf::from("a.md"), 5.0)];
        let norm = normalize_bm25_scores(&hits);
        assert_eq!(norm.len(), 1);
        assert!(
            (norm[0].1 - 1.0).abs() < 1e-6,
            "single item normalizes to 1.0"
        );
    }

    #[test]
    fn normalize_identical_scores() {
        let hits = vec![
            (PathBuf::from("a.md"), 3.0),
            (PathBuf::from("b.md"), 3.0),
            (PathBuf::from("c.md"), 3.0),
        ];
        let norm = normalize_bm25_scores(&hits);
        for (_, score) in &norm {
            assert!(
                (score - 1.0).abs() < 1e-6,
                "identical scores should all normalize to 1.0"
            );
        }
    }

    #[test]
    fn normalize_min_max_range() {
        let hits = vec![
            (PathBuf::from("high.md"), 10.0),
            (PathBuf::from("mid.md"), 5.0),
            (PathBuf::from("low.md"), 0.0),
        ];
        let norm = normalize_bm25_scores(&hits);

        let high = norm
            .iter()
            .find(|(p, _)| p == Path::new("high.md"))
            .unwrap()
            .1;
        let mid = norm
            .iter()
            .find(|(p, _)| p == Path::new("mid.md"))
            .unwrap()
            .1;
        let low = norm
            .iter()
            .find(|(p, _)| p == Path::new("low.md"))
            .unwrap()
            .1;

        assert!((high - 1.0).abs() < 1e-6);
        assert!((mid - 0.5).abs() < 1e-6);
        assert!(low.abs() < 1e-6);
    }

    #[test]
    fn normalize_preserves_order() {
        let hits = vec![
            (PathBuf::from("first.md"), 8.0),
            (PathBuf::from("second.md"), 4.0),
            (PathBuf::from("third.md"), 2.0),
        ];
        let norm = normalize_bm25_scores(&hits);
        assert!(norm[0].1 > norm[1].1);
        assert!(norm[1].1 > norm[2].1);
    }

    #[test]
    fn normalize_filters_non_finite_scores() {
        let hits = vec![
            (PathBuf::from("valid.md"), 10.0),
            (PathBuf::from("nan.md"), f32::NAN),
            (PathBuf::from("inf.md"), f32::INFINITY),
            (PathBuf::from("neginf.md"), f32::NEG_INFINITY),
            (PathBuf::from("low.md"), 0.0),
        ];
        let norm = normalize_bm25_scores(&hits);
        assert_eq!(norm.len(), 2);
        assert!(norm.iter().any(|(p, _)| p == Path::new("valid.md")));
        assert!(norm.iter().any(|(p, _)| p == Path::new("low.md")));
    }

    #[test]
    fn normalize_all_non_finite_returns_empty() {
        let hits = vec![
            (PathBuf::from("nan.md"), f32::NAN),
            (PathBuf::from("inf.md"), f32::INFINITY),
        ];
        assert!(normalize_bm25_scores(&hits).is_empty());
    }
}
