//! Shared search utility functions used by both MCP tools and the semantic daemon.

#[cfg(any(has_embeddings, test))]
use std::path::PathBuf;

use crate::models::SearchMatch;

/// Regex matches arrive in source order. Count each newline only once, including
/// those inside the previous match. MCP context lengths and offsets use chars.
pub(crate) fn find_matches(
    content: &str,
    regex: &regex::Regex,
    context_len: usize,
) -> Vec<SearchMatch> {
    let mut lines = super::parser::LineCursor::new(content);
    regex
        .find_iter(content)
        .map(|matched| {
            let start = matched.start();
            let line = lines.line_at(start);
            let from = content[..start]
                .char_indices()
                .rev()
                .nth(context_len)
                .map_or(0, |(offset, ch)| offset + ch.len_utf8());
            let to = content[matched.end()..]
                .char_indices()
                .nth(context_len)
                .map_or(content.len(), |(offset, _)| matched.end() + offset);
            let match_start = content[from..start].chars().count();
            SearchMatch {
                line,
                context: content[from..to].to_owned(),
                match_start,
                match_end: match_start + matched.as_str().chars().count(),
            }
        })
        .collect()
}

/// Build a case-insensitive regex matching any query word.
///
/// Returns `None` for empty queries.
pub(crate) fn compile_query_word_regex(query: &str) -> Option<regex::Regex> {
    let pattern: String = query
        .split_whitespace()
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join("|");
    if pattern.is_empty() {
        return None;
    }
    regex::Regex::new(&format!("(?i){pattern}")).ok()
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
    fn match_context_counts_characters_on_both_sides() {
        let content = "x⚓安привет🌱Ωy";
        let re = regex::Regex::new("привет").unwrap();
        let hits = find_matches(content, &re, 2);
        assert_eq!(hits[0].context, "⚓安привет🌱Ω");
        assert_eq!((hits[0].match_start, hits[0].match_end), (2, 8));
        assert_eq!(find_matches(content, &re, 0)[0].context, "привет");
        assert_eq!(find_matches(content, &re, usize::MAX)[0].context, content);
    }

    #[test]
    fn match_lines_include_newlines_inside_previous_matches() {
        let source = "intro\r\nα\nβ\n\nα\nβ end\n";
        for pattern in [r"α\nβ", r"(?m)^", r"(?m)$", r"\n", "", r"\w+"] {
            let regex = regex::Regex::new(pattern).unwrap();
            let hits = find_matches(source, &regex, 3);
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
