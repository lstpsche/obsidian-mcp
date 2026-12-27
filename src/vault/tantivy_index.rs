//! Tantivy BM25 full-text index: schema, indexing, and search.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tantivy::collector::sort_key::{NaturalComparator, SortBySimilarityScore};
use tantivy::collector::{SortKeyComputer, TopNComputer};
use tantivy::query::{
    BooleanQuery, BoostQuery, EmptyQuery, EnableScoring, Explanation, Occur, Query, QueryParser,
    QueryParserError, Scorer, TermQuery, TermSetQuery, Weight,
};
use tantivy::query_grammar::{self, UserInputAst};
use tantivy::schema::{
    FAST, Facet, Field, IndexRecordOption, STORED, STRING, Schema, SchemaBuilder,
    TextFieldIndexing, TextOptions,
};
use tantivy::{
    DocId, DocSet, Index, IndexReader, IndexWriter, ReloadPolicy, Score, Searcher, SegmentReader,
    TantivyDocument, Term, doc,
};

use super::frontmatter;
use super::fs;
use crate::error::{VaultError, VaultResult};
use crate::models::{NoteMetadata, SearchField};

pub const TITLE_BOOST: f32 = 5.0;
pub const HEADINGS_BOOST: f32 = 3.0;
pub const TAGS_BOOST: f32 = 4.0;
pub const FRONTMATTER_BOOST: f32 = 2.0;

// Reject malformed wildcards before Tantivy can turn a fieldless
// existence check into a match-all clause. Probe with the strict grammar.
// The lenient parser interprets paths like /ready* as incomplete regexes.
fn invalid_wildcard(input: &str) -> bool {
    use query_grammar::{Delimiter, UserInputLeaf};

    fn any_leaf(ast: &UserInputAst, test: fn(&UserInputLeaf) -> bool) -> bool {
        match ast {
            UserInputAst::Clause(children) => {
                children.iter().any(|(_, child)| any_leaf(child, test))
            }
            UserInputAst::Boost(child, _) => any_leaf(child, test),
            UserInputAst::Leaf(inner) => test(inner),
        }
    }

    let mut probe = String::new();
    let mut start = 0;
    for (offset, _) in input.match_indices('*') {
        // A star directly after a quoted phrase marks a prefix query.
        // Otherwise an operand can start even without a separator, for
        // example immediately after a group, a range or a boost.
        if input[..offset].ends_with(['\'', '"']) {
            continue;
        }
        // Use ordinary words for the probe. Tag stars before a reserved
        // delimiter (except a closing group) with *? and all others with **.
        // This keeps literal *? distinct and lets the parser handle quotes,
        // ranges, escapes and spaces after unary operators.
        let reserved = input[offset + 1..].starts_with(|c: char| {
            matches!(
                c,
                '^' | '`' | ':' | '{' | '}' | '"' | '\'' | '[' | ']' | '(' | '\\'
            ) || c.is_whitespace() && !matches!(c, ' ' | '\n' | '\r' | '\t')
        });
        probe.push_str(&input[start..=offset]);
        probe.push(if reserved { '?' } else { '*' });
        start = offset + 1;
    }
    if probe.is_empty() {
        return false;
    }
    // Field existence queries need a fast field. Keep them unsupported for
    // all fields, including path, which is fast only for internal sorting.
    if input.contains(':')
        && let Ok(ast) = query_grammar::parse_query(input)
        && any_leaf(&ast, |leaf| matches!(leaf, UserInputLeaf::Exists { .. }))
    {
        return true;
    }
    probe.push_str(&input[start..]);
    match query_grammar::parse_query(&probe) {
        Ok(ast) => any_leaf(&ast, |leaf| {
            matches!(
                leaf,
                UserInputLeaf::Literal(lit)
                    if lit.delimiter == Delimiter::None && lit.phrase.starts_with("*?")
            )
        }),
        Err(_) => true,
    }
}

// Tantivy can check an exclusion before its first matching document.
// The 0.27 constant-score wrapper forwards seek_danger to the phrase scorer,
// which requires forward seeks. Use DocSet's default seek_danger instead:
// it checks the current document before seeking and never moves backwards.
#[derive(Clone, Debug)]
struct Exclusion<T>(T);

impl Query for Exclusion<Arc<dyn Query>> {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(Exclusion(self.0.weight(scoring)?)))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.0.query_terms(visitor);
    }
}

impl Weight for Exclusion<Box<dyn Weight>> {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(Exclusion(self.0.scorer(reader, boost)?)))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.0.explain(reader, doc)
    }
}

impl DocSet for Exclusion<Box<dyn Scorer>> {
    fn advance(&mut self) -> DocId {
        self.0.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.0.seek(target)
    }

    fn doc(&self) -> DocId {
        self.0.doc()
    }

    fn size_hint(&self) -> u32 {
        self.0.size_hint()
    }
}

impl Scorer for Exclusion<Box<dyn Scorer>> {
    fn score(&mut self) -> Score {
        self.0.score()
    }
}

fn parse_text_query(parser: &QueryParser, input: &str) -> tantivy::Result<Box<dyn Query>> {
    fn uses_positions(query: &dyn Query) -> bool {
        let mut positions = false;
        query.query_terms(&mut |_, needed| positions |= needed);
        positions
    }

    // Keep only the outer group open. Tantivy flattens matching positive
    // groups before it trims empty clauses. Even an empty negation can
    // keep the surrounding terms together and affect the order of addition.
    enum Part {
        Query(Box<dyn Query>),
        Group(Vec<(Occur, Box<dyn Query>)>),
    }

    impl Part {
        fn finish(self) -> Box<dyn Query> {
            match self {
                Self::Query(q) => q,
                Self::Group(mut children) => {
                    children.retain(|(_, q)| !q.is::<EmptyQuery>());
                    if children.is_empty() {
                        Box::new(EmptyQuery)
                    } else {
                        Box::new(BooleanQuery::new(children))
                    }
                }
            }
        }
    }

    fn build(
        parser: &QueryParser,
        ast: UserInputAst,
        simplify: bool,
        guarded: &mut bool,
    ) -> tantivy::Result<Part> {
        match ast {
            UserInputAst::Clause(clauses) => {
                let mut children = Vec::with_capacity(clauses.len());
                for (occur, clause) in clauses {
                    let op = occur.unwrap_or(Occur::Should);
                    let mut child = match build(parser, clause, simplify, guarded)? {
                        Part::Group(group)
                            if simplify
                                && op != Occur::MustNot
                                && group.iter().all(|(inner, _)| *inner == op) =>
                        {
                            children.extend(group);
                            continue;
                        }
                        part => part.finish(),
                    };
                    if op == Occur::MustNot && uses_positions(child.as_ref()) {
                        *guarded = true;
                        child = Box::new(Exclusion(Arc::from(child)));
                    }
                    children.push((op, child));
                }
                Ok(Part::Group(children))
            }
            UserInputAst::Boost(child, boost) => {
                // Tantivy discards unit boosts at score precision, then
                // simplifies clauses only outside the remaining boosts.
                let boost = boost.into_inner() as f32;
                if (boost - 1.0).abs() < f32::EPSILON {
                    return build(parser, *child, simplify, guarded);
                }
                Ok(Part::Query(Box::new(BoostQuery::new(
                    build(parser, *child, false, guarded)?.finish(),
                    boost,
                ))))
            }
            leaf => {
                // A single literal can expand into a group of default fields.
                let query = parser.build_query_from_user_input_ast(leaf)?;
                if query.is::<EmptyQuery>() {
                    return Ok(Part::Group(Vec::new()));
                }
                if let Some(group) = query.downcast_ref::<BooleanQuery>() {
                    return Ok(Part::Group(
                        group
                            .clauses()
                            .iter()
                            .map(|(op, q)| (*op, q.box_clone()))
                            .collect(),
                    ));
                }
                Ok(Part::Query(query))
            }
        }
    }

    if invalid_wildcard(input) {
        return Err(QueryParserError::SyntaxError(input.to_owned()).into());
    }
    let query = parser.parse_query(input)?;
    if !input.contains('-') && !input.contains("NOT") {
        return Ok(query);
    }
    // Punctuation alone can create a multi-position phrase.
    if !uses_positions(query.as_ref()) {
        return Ok(query);
    }
    let ast = query_grammar::parse_query(input)
        .map_err(|_| QueryParserError::SyntaxError(input.to_owned()))?;
    // Build the filters inside the groups. Compiled boosts have opaque children.
    // Keep native scoring if only positive clauses require positions.
    let mut guarded = false;
    let filtered = build(parser, ast, true, &mut guarded)?;
    Ok(if guarded { filtered.finish() } else { query })
}

/// Pre-built Tantivy schema with cached field handles for fast document construction.
///
/// Rust callers that use these fields or convert Tantivy errors directly
/// must use the same Tantivy minor version as this crate (0.27).
pub struct TantivySchema {
    pub schema: Schema,
    /// Exact vault-relative path, used as the document key and to break score ties.
    pub f_path: Field,
    /// Note title / filename stem (stored, indexed with `en_stem`, high boost).
    pub f_title: Field,
    /// Concatenated headings (not stored, indexed with `en_stem`, medium boost).
    pub f_headings: Field,
    /// Tags as facets (stored, indexed).
    pub f_tags: Field,
    /// Full note body (not stored, indexed with `en_stem`, base boost).
    pub f_body: Field,
    /// Stringified frontmatter values (not stored, indexed with `en_stem`).
    pub f_frontmatter_text: Field,
}

impl TantivySchema {
    /// Build the Tantivy schema for vault note indexing.
    ///
    /// Paths retain their raw spelling. Other text fields use `en_stem` with
    /// `WithFreqsAndPositions` to support phrase queries and proximity scoring.
    pub fn build() -> Self {
        let mut builder = SchemaBuilder::new();

        let f_path = builder.add_text_field("path", STRING | STORED | FAST);

        let stemmed_indexing = TextFieldIndexing::default()
            .set_tokenizer("en_stem")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions);

        let f_title = builder.add_text_field(
            "title",
            TextOptions::default()
                .set_indexing_options(stemmed_indexing.clone())
                .set_stored(),
        );

        let f_headings = builder.add_text_field(
            "headings",
            TextOptions::default().set_indexing_options(stemmed_indexing.clone()),
        );

        let f_tags = builder.add_facet_field("tags", STORED);

        let f_body = builder.add_text_field(
            "body",
            TextOptions::default().set_indexing_options(stemmed_indexing.clone()),
        );

        let f_frontmatter_text = builder.add_text_field(
            "frontmatter_text",
            TextOptions::default().set_indexing_options(stemmed_indexing),
        );

        let schema = builder.build();

        Self {
            schema,
            f_path,
            f_title,
            f_headings,
            f_tags,
            f_body,
            f_frontmatter_text,
        }
    }
}

const WRITER_HEAP_BYTES: usize = 50_000_000;

/// BM25 full-text index backed by Tantivy with an in-RAM directory.
///
/// The index rebuilds from vault source on startup, so no
/// disk persistence is needed. The `IndexReader` uses `Manual` reload policy;
/// mutations call `reader.reload()` explicitly after each commit.
pub struct TantivyIndex {
    ts: TantivySchema,
    reader: IndexReader,
    writer: Mutex<IndexWriter>,
    publication: Mutex<()>,
}

/// Streams complete documents into one commit while the metadata index is built.
pub(super) struct TantivyBuilder {
    schema: TantivySchema,
    index: Index,
    writer: IndexWriter,
}

impl TantivyBuilder {
    pub(super) fn new() -> VaultResult<Self> {
        Self::with_writer(|index| index.writer(WRITER_HEAP_BYTES))
    }

    /// Short-lived audience views need a single, deterministic document order
    /// and one writer arena per query.
    pub(super) fn for_read_view() -> VaultResult<Self> {
        Self::with_writer(|index| index.writer_with_num_threads(1, 16_000_000))
    }

    fn with_writer(
        writer: impl FnOnce(&Index) -> tantivy::Result<IndexWriter>,
    ) -> VaultResult<Self> {
        let schema = TantivySchema::build();
        let index = Index::create_in_ram(schema.schema.clone());
        let writer = writer(&index)?;
        Ok(Self {
            schema,
            index,
            writer,
        })
    }

    pub(super) fn add(
        &mut self,
        path: &Path,
        note: &NoteMetadata,
        content: &str,
    ) -> VaultResult<()> {
        self.writer
            .add_document(build_document(&self.schema, path, note, content))?;
        Ok(())
    }

    pub(super) fn finish(mut self) -> VaultResult<TantivyIndex> {
        self.writer.commit()?;
        let reader = self
            .index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        Ok(TantivyIndex {
            ts: self.schema,
            reader,
            writer: Mutex::new(self.writer),
            publication: Mutex::new(()),
        })
    }
}

impl TantivyIndex {
    /// Create a published empty lexical index for streamed source observations.
    pub(crate) fn empty() -> VaultResult<Self> {
        TantivyBuilder::new()?.finish()
    }

    /// Build a lexical index from an existing set of note metadata.
    pub fn build<K: AsRef<std::ffi::OsStr>>(
        vault_root: &Path,
        notes: &HashMap<K, NoteMetadata>,
    ) -> VaultResult<Self> {
        let filesystem = fs::VaultRoot::open(vault_root)?;
        let mut builder = TantivyBuilder::new()?;
        for (key, note) in notes {
            let path = Path::new(key.as_ref());
            match filesystem.read_observed(path) {
                Ok(content) => builder.add(path, note, &content)?,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "skipping note during tantivy index build")
                }
            }
        }
        builder.finish()
    }

    /// Replace a complete admitted corpus without reopening source paths. Used
    /// for first publication and recovery after a failed derived-state update.
    pub(crate) fn replace_all_documents(
        &self,
        notes: &HashMap<OsString, NoteMetadata>,
        contents: &HashMap<OsString, Arc<str>>,
    ) -> VaultResult<()> {
        if notes.keys().any(|path| !contents.contains_key(path)) {
            return Err(VaultError::Other(
                "lexical corpus is missing source content".into(),
            ));
        }
        let writer = self
            .writer
            .lock()
            .map_err(|e| VaultError::Other(format!("tantivy writer lock poisoned: {e}")))?;
        writer.delete_all_documents()?;
        let mut paths = notes.keys().collect::<Vec<_>>();
        paths.sort_unstable();
        for path in paths {
            writer.add_document(build_document(
                &self.ts,
                Path::new(path),
                &notes[path],
                &contents[path],
            ))?;
        }
        drop(writer);
        self.flush()
    }

    /// Re-index a single file after create or modify (commits immediately).
    pub fn reindex_file(
        &self,
        vault_root: &Path,
        path: &Path,
        meta: &NoteMetadata,
    ) -> VaultResult<()> {
        self.reindex_file_batch(vault_root, path, meta)?;
        self.flush()
    }

    /// Re-index a single file without committing.
    /// Call [`Self::flush`] after processing a batch of updates.
    pub fn reindex_file_batch(
        &self,
        vault_root: &Path,
        path: &Path,
        meta: &NoteMetadata,
    ) -> VaultResult<()> {
        let content = fs::read_file(vault_root, path)?;
        self.replace_document(path, meta, &content).map(|_| ())
    }

    pub(crate) fn replace_document(
        &self,
        path: &Path,
        meta: &NoteMetadata,
        content: &str,
    ) -> VaultResult<tantivy::Opstamp> {
        let path_str = path.to_string_lossy();

        let writer = self
            .writer
            .lock()
            .map_err(|e| VaultError::Other(format!("tantivy writer lock poisoned: {e}")))?;

        writer.delete_term(Term::from_field_text(self.ts.f_path, &path_str));
        let doc = build_document(&self.ts, path, meta, content);
        Ok(writer.add_document(doc)?)
    }

    /// Remove a file from the index (commits immediately).
    pub fn remove_file(&self, path: &Path) -> VaultResult<()> {
        self.remove_file_batch(path)?;
        self.flush()
    }

    /// Remove a file from the index without committing.
    /// Call [`Self::flush`] after processing a batch of updates.
    pub fn remove_file_batch(&self, path: &Path) -> VaultResult<()> {
        let path_str = path.to_string_lossy();

        let writer = self
            .writer
            .lock()
            .map_err(|e| VaultError::Other(format!("tantivy writer lock poisoned: {e}")))?;

        writer.delete_term(Term::from_field_text(self.ts.f_path, &path_str));

        Ok(())
    }

    /// Commit pending writes and reload the reader.
    pub fn flush(&self) -> VaultResult<()> {
        self.publish().map(|_| ())
    }

    /// Return the last operation covered by the newly published reader.
    pub(super) fn publish(&self) -> VaultResult<tantivy::Opstamp> {
        // Reload constructs a searcher and publishes it separately. Serialize
        // commits through publication so a slower reload cannot restore an older
        // snapshot. Writers can stage new documents while the reader reloads.
        let _publication = self
            .publication
            .lock()
            .map_err(|e| VaultError::Other(format!("tantivy publication lock poisoned: {e}")))?;
        let mut writer = self
            .writer
            .lock()
            .map_err(|e| VaultError::Other(format!("tantivy writer lock poisoned: {e}")))?;
        let committed = writer.commit()?;
        drop(writer);
        self.reader.reload()?;
        Ok(committed)
    }

    /// BM25-ranked full-text search across title, headings, body, and frontmatter.
    ///
    /// Returns `(path, score)` pairs by descending BM25 relevance, then
    /// ascending path spelling for equal scores.
    pub fn search(&self, query: &str, top_k: usize) -> VaultResult<Vec<(PathBuf, f32)>> {
        self.search_for_paths(query, top_k, None::<&[OsString]>)
    }

    pub(crate) fn search_for_paths<'a>(
        &self,
        query: &str,
        top_k: usize,
        allowed_paths: Option<impl IntoIterator<Item = &'a OsString>>,
    ) -> VaultResult<Vec<(PathBuf, f32)>> {
        if query.is_empty() {
            return Ok(Vec::new());
        }

        let parsed = self.parse_default_query(query)?;
        self.ranked_paths(&self.reader.searcher(), parsed, top_k, allowed_paths)
    }

    fn ranked_paths<'a>(
        &self,
        searcher: &Searcher,
        query: Box<dyn Query>,
        top_k: usize,
        allowed_paths: Option<impl IntoIterator<Item = &'a OsString>>,
    ) -> VaultResult<Vec<(PathBuf, f32)>> {
        if top_k == 0 {
            return Ok(Vec::new());
        }

        let query: Box<dyn Query> = if let Some(paths) = allowed_paths {
            let terms = paths
                .into_iter()
                .map(|path| Term::from_field_text(self.ts.f_path, &path.to_string_lossy()));
            Box::new(BooleanQuery::intersection(vec![
                query,
                Box::new(TermSetQuery::new(terms)),
            ]))
        } else {
            query
        };

        // Document addresses change across rebuilds and edits. Break ties by
        // path before each segment drops hits at the cutoff. Path ordinals
        // preserve spelling order within one segment only.
        let weight = query.weight(EnableScoring::enabled_from_searcher(searcher))?;
        let limit = top_k.min(usize::try_from(searcher.num_docs()).unwrap_or(usize::MAX));
        let path_name = self.ts.schema.get_field_name(self.ts.f_path);
        let mut results = TopNComputer::new_with_comparator(limit, NaturalComparator);
        for (segment, reader) in searcher.segment_readers().iter().enumerate() {
            let paths = reader.fast_fields().str(path_name)?.ok_or_else(|| {
                VaultError::Other("Tantivy segment is missing its path field".into())
            })?;
            let ords = paths.ords().clone();
            let by_path = move |_: &SegmentReader| {
                let ords = ords.clone();
                move |doc| Reverse(ords.first(doc))
            };
            let mut winners = (SortBySimilarityScore, by_path).collect_segment_top_k(
                limit.min(reader.num_docs() as usize),
                &*weight,
                reader,
                segment as u32,
            )?;

            // Decode only the winning paths, in order, so a shared dictionary
            // block is decompressed just once. Merge on full spellings.
            winners.sort_unstable_by_key(|((_, Reverse(ord)), _)| *ord);
            let ords: Vec<_> = winners
                .iter()
                .filter_map(|((_, Reverse(ord)), _)| *ord)
                .collect();
            let mut spellings = Vec::with_capacity(winners.len());
            let complete = paths.dictionary().sorted_ords_to_term_cb(&ords, |bytes| {
                spellings.push(bytes.to_vec());
            })?;
            if !complete || spellings.len() != winners.len() {
                return Err(VaultError::Other("Tantivy hit is missing its path".into()));
            }
            for (((score, _), _), bytes) in winners.into_iter().zip(spellings) {
                let path = String::from_utf8(bytes).map_err(std::io::Error::other)?;
                results.push((score, Reverse(path)), ());
            }
        }
        Ok(results
            .into_sorted_vec()
            .into_iter()
            .map(|hit| {
                let (score, Reverse(path)) = hit.sort_key;
                (PathBuf::from(path), score)
            })
            .collect())
    }

    pub(crate) fn parse_default_query(&self, query: &str) -> VaultResult<Box<dyn Query>> {
        let searcher = self.reader.searcher();
        let mut query_parser = QueryParser::for_index(
            searcher.index(),
            vec![
                self.ts.f_title,
                self.ts.f_headings,
                self.ts.f_body,
                self.ts.f_frontmatter_text,
            ],
        );
        query_parser.set_field_boost(self.ts.f_title, TITLE_BOOST);
        query_parser.set_field_boost(self.ts.f_headings, HEADINGS_BOOST);
        query_parser.set_field_boost(self.ts.f_body, 1.0);
        query_parser.set_field_boost(self.ts.f_frontmatter_text, FRONTMATTER_BOOST);

        Ok(parse_text_query(&query_parser, query)?)
    }

    /// BM25-ranked search with optional fuzzy matching and default fields.
    ///
    /// - `fuzzy`: when true, enables edit-distance-1 fuzzy matching on selected text fields
    ///   via `QueryParser::set_field_fuzzy`.
    /// - `fields`: selects default text fields for unqualified terms.
    ///   Explicit query field qualifiers still select their own fields.
    ///   `Tags` field creates exact facet term queries (not stemmed).
    ///
    /// Delegates to `search()` when neither option is active.
    pub fn search_with_options(
        &self,
        query: &str,
        top_k: usize,
        fuzzy: bool,
        fields: Option<&[SearchField]>,
    ) -> VaultResult<Vec<(PathBuf, f32)>> {
        self.search_with_options_for_paths(query, top_k, fuzzy, fields, None::<&[OsString]>)
    }

    pub(crate) fn search_with_options_for_paths<'a>(
        &self,
        query: &str,
        top_k: usize,
        fuzzy: bool,
        fields: Option<&[SearchField]>,
        allowed_paths: Option<impl IntoIterator<Item = &'a OsString>>,
    ) -> VaultResult<Vec<(PathBuf, f32)>> {
        if query.is_empty() || top_k == 0 {
            return Ok(Vec::new());
        }

        if !fuzzy && fields.is_none() {
            return self.search_for_paths(query, top_k, allowed_paths);
        }

        let searcher = self.reader.searcher();

        let (text_fields, include_tags) = match fields {
            Some(fs) => {
                let mut tf = Vec::new();
                let mut tags = false;
                for f in fs {
                    match f {
                        SearchField::Title => tf.push((self.ts.f_title, TITLE_BOOST)),
                        SearchField::Headings => tf.push((self.ts.f_headings, HEADINGS_BOOST)),
                        SearchField::Body => tf.push((self.ts.f_body, 1.0)),
                        SearchField::Frontmatter => {
                            tf.push((self.ts.f_frontmatter_text, FRONTMATTER_BOOST));
                        }
                        SearchField::Tags => tags = true,
                    }
                }
                (tf, tags)
            }
            // Tags are not included as facet queries here because they're already
            // covered by `frontmatter_text` (which contains stringified tag values).
            None => (
                vec![
                    (self.ts.f_title, TITLE_BOOST),
                    (self.ts.f_headings, HEADINGS_BOOST),
                    (self.ts.f_body, 1.0),
                    (self.ts.f_frontmatter_text, FRONTMATTER_BOOST),
                ],
                false,
            ),
        };

        let mut subqueries: Vec<(Occur, Box<dyn Query>)> = Vec::new();

        if !text_fields.is_empty() {
            let field_list: Vec<Field> = text_fields.iter().map(|(f, _)| *f).collect();
            let mut qp = QueryParser::for_index(searcher.index(), field_list);
            for &(field, boost) in &text_fields {
                qp.set_field_boost(field, boost);
                if fuzzy {
                    qp.set_field_fuzzy(field, false, 1, true);
                }
            }
            let parsed = parse_text_query(&qp, query)?;
            subqueries.push((Occur::Should, parsed));
        }

        if include_tags {
            for word in query.split_whitespace() {
                let word = word.to_lowercase();
                let components: Vec<&str> = word.split('/').collect();
                let facet = Facet::from_path(components);
                let term = Term::from_facet(self.ts.f_tags, &facet);
                let tq = TermQuery::new(term, IndexRecordOption::Basic);
                let boosted = BoostQuery::new(Box::new(tq), TAGS_BOOST);
                subqueries.push((Occur::Should, Box::new(boosted)));
            }
        }

        if subqueries.is_empty() {
            return Ok(Vec::new());
        }

        let final_query: Box<dyn Query> = match subqueries.len() {
            1 => subqueries.pop().expect("len checked above").1,
            _ => Box::new(BooleanQuery::new(subqueries)),
        };

        self.ranked_paths(&searcher, final_query, top_k, allowed_paths)
    }
}

/// Construct a Tantivy document from note metadata and raw file content.
fn build_document(
    ts: &TantivySchema,
    path: &Path,
    meta: &NoteMetadata,
    content: &str,
) -> TantivyDocument {
    let path_str = path.to_string_lossy();

    let headings_text: String = meta
        .headings
        .iter()
        .map(|h| h.text.as_str())
        .collect::<Vec<_>>()
        .join(" | ");

    let body = frontmatter::get_body(content);

    let fm_text = meta
        .frontmatter
        .as_ref()
        .map(stringify_frontmatter)
        .unwrap_or_default();

    let mut doc = doc!(
        ts.f_path => path_str.as_ref(),
        ts.f_title => meta.title.as_str(),
        ts.f_headings => headings_text,
        ts.f_body => body,
        ts.f_frontmatter_text => fm_text,
    );

    for tag in &meta.tags {
        let tag = tag.to_lowercase();
        let components: Vec<&str> = tag.split('/').collect();
        doc.add_facet(ts.f_tags, Facet::from_path(components));
    }

    doc
}

/// Flatten a frontmatter JSON value into a space-separated string of keys and values.
fn stringify_frontmatter(value: &serde_json::Value) -> String {
    let mut parts = Vec::new();
    collect_json_strings(value, &mut parts);
    parts.join(" ")
}

fn collect_json_strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_json_strings(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                out.push(k.clone());
                collect_json_strings(v, out);
            }
        }
        serde_json::Value::Number(n) => out.push(n.to_string()),
        serde_json::Value::Bool(b) => out.push(b.to_string()),
        serde_json::Value::Null => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{FileStat, Heading};
    use std::collections::HashSet;
    use tantivy::collector::TopDocs;

    // ── schema tests ────────────────────────────────────────────────

    #[test]
    fn schema_has_expected_fields() {
        let ts = TantivySchema::build();

        assert_eq!(ts.schema.get_field_name(ts.f_path), "path");
        assert_eq!(ts.schema.get_field_name(ts.f_title), "title");
        assert_eq!(ts.schema.get_field_name(ts.f_headings), "headings");
        assert_eq!(ts.schema.get_field_name(ts.f_tags), "tags");
        assert_eq!(ts.schema.get_field_name(ts.f_body), "body");
        assert_eq!(
            ts.schema.get_field_name(ts.f_frontmatter_text),
            "frontmatter_text"
        );
    }

    #[test]
    fn path_field_is_stored_indexed_and_fast() {
        let ts = TantivySchema::build();
        let entry = ts.schema.get_field_entry(ts.f_path);

        assert!(entry.is_stored());
        assert!(entry.is_indexed());
        assert!(entry.is_fast());
    }

    #[test]
    fn title_field_is_stored_and_stemmed() {
        let ts = TantivySchema::build();
        let entry = ts.schema.get_field_entry(ts.f_title);

        assert!(entry.is_stored());
        assert!(entry.is_indexed());
    }

    #[test]
    fn body_field_is_not_stored() {
        let ts = TantivySchema::build();
        let entry = ts.schema.get_field_entry(ts.f_body);

        assert!(!entry.is_stored());
        assert!(entry.is_indexed());
    }

    #[test]
    fn headings_field_is_not_stored() {
        let ts = TantivySchema::build();
        let entry = ts.schema.get_field_entry(ts.f_headings);

        assert!(!entry.is_stored());
        assert!(entry.is_indexed());
    }

    #[test]
    fn tags_field_is_facet_and_stored() {
        let ts = TantivySchema::build();
        let entry = ts.schema.get_field_entry(ts.f_tags);

        assert!(entry.is_stored());
    }

    #[test]
    fn schema_field_count() {
        let ts = TantivySchema::build();

        assert_eq!(ts.schema.num_fields(), 6);
    }

    // ── TantivyIndex tests ──────────────────────────────────────────

    fn dummy_stat() -> FileStat {
        FileStat {
            size: 100,
            created: None,
            modified: None,
        }
    }

    fn make_meta(path: &str, title: &str, tags: &[&str], headings: &[&str]) -> NoteMetadata {
        NoteMetadata {
            path: PathBuf::from(path),
            title: title.to_string(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
            frontmatter: None,
            headings: headings
                .iter()
                .enumerate()
                .map(|(i, t)| Heading {
                    level: 1,
                    text: t.to_string(),
                    line: i,
                })
                .collect(),
            links: vec![],
            block_refs: vec![],
            stat: dummy_stat(),
        }
    }

    fn setup_vault() -> (tempfile::TempDir, HashMap<PathBuf, NoteMetadata>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::fs::write(
            root.join("rust.md"),
            "---\ntags: [programming, rust]\n---\n# Rust Language\n\nRust is a systems programming language.\n",
        )
        .unwrap();

        std::fs::write(
            root.join("python.md"),
            "# Python\n\nPython is a dynamic programming language.\nGreat for scripting.\n",
        )
        .unwrap();

        std::fs::write(
            root.join("cooking.md"),
            "# Cooking Tips\n\nHow to make a great pasta dish.\n",
        )
        .unwrap();

        let mut notes = HashMap::new();
        notes.insert(
            PathBuf::from("rust.md"),
            NoteMetadata {
                path: PathBuf::from("rust.md"),
                title: "rust".to_string(),
                tags: vec!["programming".to_string(), "rust".to_string()],
                frontmatter: Some(serde_json::json!({"tags": ["programming", "rust"]})),
                headings: vec![Heading {
                    level: 1,
                    text: "Rust Language".to_string(),
                    line: 3,
                }],
                links: vec![],
                block_refs: vec![],
                stat: dummy_stat(),
            },
        );
        notes.insert(
            PathBuf::from("python.md"),
            make_meta("python.md", "python", &[], &["Python"]),
        );
        notes.insert(
            PathBuf::from("cooking.md"),
            make_meta("cooking.md", "cooking", &[], &["Cooking Tips"]),
        );

        (dir, notes)
    }

    #[test]
    fn build_indexes_notes() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        let searcher = idx.reader.searcher();
        assert_eq!(searcher.num_docs(), 3);
    }

    #[test]
    fn equal_scores_use_exact_paths_before_the_cutoff_across_commits() {
        let index = TantivyIndex::empty().unwrap();
        let mut paths: Vec<_> = (0..40).map(|i| format!("zgroup/{i:02}.md")).collect();
        paths.extend(
            [
                "A-/Note.md",
                "A/Note.md",
                "Cafe\u{301}.md",
                "Café.md",
                "a/Note.md",
            ]
            .map(str::to_owned),
        );
        paths.sort_unstable();
        let put = |path: &str, body: &str| {
            let note = make_meta(path, "memo", &["planned"], &[]);
            index
                .replace_document(Path::new(path), &note, body)
                .unwrap();
        };
        // The lexically first paths arrive last and span separate segments.
        for batch in paths.rchunks(11) {
            for path in batch.iter().rev() {
                put(path, "quokka one");
            }
            index.flush().unwrap();
        }

        let check = |paths: &[String]| {
            let allowed = paths
                .iter()
                .skip(1)
                .step_by(2)
                .map(OsString::from)
                .collect::<HashSet<_>>();
            let empty = HashSet::new();
            for scope in [None, Some(&allowed), Some(&empty)] {
                let expected = paths
                    .iter()
                    .filter(|path| scope.is_none_or(|set| set.contains(std::ffi::OsStr::new(path))))
                    .take(5)
                    .map(PathBuf::from)
                    .collect::<Vec<_>>();
                for (query, fuzzy, fields) in [
                    ("quokka", false, None),
                    ("quokkb", true, None),
                    ("quokka", false, Some(&[SearchField::Body][..])),
                    ("planned", false, Some(&[SearchField::Tags][..])),
                ] {
                    let hits = index
                        .search_with_options_for_paths(query, 5, fuzzy, fields, scope)
                        .unwrap();
                    assert!(hits.windows(2).all(|pair| pair[0].1 == pair[1].1));
                    assert_eq!(
                        hits.into_iter().map(|(path, _)| path).collect::<Vec<_>>(),
                        expected
                    );
                }
            }
        };
        check(&paths);
        put(&paths[0], "quokka two");
        index.flush().unwrap();
        check(&paths);
        index.remove_file(Path::new(&paths[0])).unwrap();
        check(&paths[1..]);
    }

    #[test]
    fn relevance_precedes_path_and_retains_tantivy_scores() {
        let index = TantivyIndex::empty().unwrap();
        for (path, title) in [("A.md", "note"), ("B.md", "note"), ("Z.md", "quokka")] {
            let note = make_meta(path, title, &[], &[]);
            index
                .replace_document(Path::new(path), &note, "quokka")
                .unwrap();
        }
        index.flush().unwrap();
        let query = index.parse_default_query("quokka").unwrap();
        let scores = index
            .reader
            .searcher()
            .search(&*query, &TopDocs::with_limit(3).order_by_score())
            .unwrap();
        assert_eq!(index.search("quokka", usize::MAX).unwrap().len(), 3);
        let results = index.search("quokka", 2).unwrap();
        assert!(scores[0].0 > scores[1].0);
        assert_eq!(scores[1].0, scores[2].0);
        assert_eq!(
            results,
            [
                (PathBuf::from("Z.md"), scores[0].0),
                (PathBuf::from("A.md"), scores[1].0)
            ]
        );
    }

    #[test]
    fn search_finds_by_title() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        let results = idx.search("rust", 10).unwrap();
        assert!(!results.is_empty());
        assert!(results.iter().any(|(p, _)| p == Path::new("rust.md")));
    }

    #[test]
    fn search_finds_by_body() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        let results = idx.search("pasta", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, PathBuf::from("cooking.md"));
    }

    #[test]
    fn search_stemming_works() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        // "programming" is in content; "programs" stems to the same root
        let results = idx.search("programs", 10).unwrap();
        assert!(
            !results.is_empty(),
            "stemming should match 'programs' to 'programming'"
        );
    }

    #[test]
    fn search_empty_query_returns_empty() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        assert!(idx.search("", 10).unwrap().is_empty());
    }

    #[test]
    fn search_scores_title_higher_than_body() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        // "python" appears as title for python.md and in body of both python.md and rust.md
        let results = idx.search("python", 10).unwrap();
        assert!(!results.is_empty());
        // python.md should rank first due to title boost
        assert_eq!(results[0].0, PathBuf::from("python.md"));
    }

    #[test]
    fn reindex_file_updates_results() {
        let (dir, mut notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        // Initially "pasta" only in cooking.md
        assert_eq!(idx.search("pasta", 10).unwrap().len(), 1);

        // Rewrite python.md to mention pasta
        std::fs::write(
            dir.path().join("python.md"),
            "# Python\n\nPython and pasta recipes.\n",
        )
        .unwrap();

        let meta = make_meta("python.md", "python", &[], &["Python"]);
        notes.insert(PathBuf::from("python.md"), meta.clone());
        idx.reindex_file(dir.path(), Path::new("python.md"), &meta)
            .unwrap();

        let results = idx.search("pasta", 10).unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn remove_file_removes_from_results() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        assert_eq!(idx.search("pasta", 10).unwrap().len(), 1);

        idx.remove_file(Path::new("cooking.md")).unwrap();

        assert!(idx.search("pasta", 10).unwrap().is_empty());
    }

    #[test]
    fn stringify_frontmatter_extracts_text() {
        let fm = serde_json::json!({
            "tags": ["rust", "mcp"],
            "status": "draft",
            "priority": 1
        });
        let text = stringify_frontmatter(&fm);
        assert!(text.contains("rust"));
        assert!(text.contains("mcp"));
        assert!(text.contains("draft"));
        assert!(text.contains("1"));
    }

    // ── search_with_options tests ──────────────────────────────────────

    #[test]
    fn excluding_a_missing_word_preserves_positive_phrase_ranking() {
        let (dir, notes) = setup_vault();
        let index = TantivyIndex::build(dir.path(), &notes).unwrap();
        for input in [
            r#"rust systems "programming language""#,
            r#"rust systems "rust language""#,
        ] {
            let expected = index.search(input, 10).unwrap();
            assert!(!expected.is_empty());
            assert_eq!(
                index.search(&format!("{input} -draft"), 10).unwrap(),
                expected,
                "{input}"
            );
        }
    }

    #[test]
    fn excluding_an_absent_phrase_preserves_exact_multifield_scores() {
        let index = TantivyIndex::empty().unwrap();
        for (i, body) in [
            "apple banana",
            "banana banana apple",
            "apple grape banana orange",
            "orange apple",
            "banana",
        ]
        .iter()
        .enumerate()
        {
            let path = format!("{i}.md");
            let meta = make_meta(&path, "apple banana", &[], &["banana", body]);
            index
                .replace_document(Path::new(&path), &meta, body)
                .unwrap();
        }
        index.flush().unwrap();
        for input in [
            "apple banana",
            "banana apple",
            "apple banana orange",
            "(apple banana)^2",
            r#"+apple +""^1.00000001"#,
            r#"apple (banana apple +"!")"#,
            r#"apple (banana apple -"")"#,
        ] {
            let expected = index.search(input, 10).unwrap();
            assert_eq!(expected.len(), 5);
            assert_eq!(
                index
                    .search(&format!(r#"{input} -"missing phrase""#), 10)
                    .unwrap(),
                expected,
                "{input}"
            );
        }
    }

    #[test]
    fn exclusions_filter_later_documents_without_changing_scores() {
        let index = TantivyIndex::empty().unwrap();
        for (path, body) in [
            ("a.md", "apple only"),
            ("b.md", "apple banana orange"),
            ("c.md", "apple orange banana"),
            ("d.md", "apple banana orange"),
        ] {
            index
                .replace_document(Path::new(path), &make_meta(path, path, &[], &[]), body)
                .unwrap();
        }
        index.flush().unwrap();

        for fields in [Some(&[SearchField::Body][..]), None] {
            let mut expected = index
                .search_with_options("apple", 10, false, fields)
                .unwrap();
            let first = expected
                .iter()
                .find(|(path, _)| path == Path::new("a.md"))
                .unwrap();
            assert_eq!(
                index
                    .search_with_options("+apple -path:[b.md TO d.md]", 10, false, fields)
                    .unwrap(),
                std::slice::from_ref(first),
            );
            let mut complement = expected.clone();
            expected.retain(|(path, _)| path == Path::new("a.md") || path == Path::new("c.md"));
            complement.retain(|hit| !expected.contains(hit));
            assert_eq!(expected.len(), 2);
            assert!(
                index
                    .search_with_options(r#"-"banana orange""#, 10, false, fields)
                    .is_err()
            );
            assert_eq!(
                index
                    .search_with_options(r#"+apple -(+apple -"banana orange")"#, 10, false, fields)
                    .unwrap(),
                complement,
            );
            let boosted = index
                .search_with_options(r#"(+apple -"banana orange")^2"#, 10, false, fields)
                .unwrap();
            let doubled: Vec<_> = expected.iter().map(|(p, s)| (p.clone(), 2.0 * s)).collect();
            assert_eq!(boosted, doubled);
            for query in [
                r#"+apple -"banana orange""#,
                r#"apple NOT "banana orange""#,
                "+apple -banana-orange",
                r#"(+apple -"banana orange") OR absent"#,
                r#"+apple -"banana orange" -absent"#,
            ] {
                assert_eq!(
                    index.search_with_options(query, 10, false, fields).unwrap(),
                    expected,
                    "{query}"
                );
            }
        }
    }

    #[test]
    fn zero_limit_validates_text_query_before_short_circuiting() {
        let index = TantivyIndex::empty().unwrap();
        let allowed = HashSet::new();
        assert!(index.search_for_paths("\"", 0, Some(&allowed)).is_err());
        assert!(
            index
                .search_for_paths("quokka", 0, Some(&allowed))
                .unwrap()
                .is_empty()
        );
        for fuzzy in [false, true] {
            for fields in [None, Some(&[SearchField::Title][..])] {
                assert!(
                    index
                        .search_with_options("\"", 0, fuzzy, fields)
                        .unwrap()
                        .is_empty()
                );
                assert!(
                    index
                        .search_with_options("quokka", 0, fuzzy, fields)
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn search_with_options_delegates_to_search_when_no_options() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        let plain = idx.search("rust", 10).unwrap();
        let via_opts = idx.search_with_options("rust", 10, false, None).unwrap();
        assert_eq!(plain.len(), via_opts.len());
    }

    #[test]
    fn search_fuzzy_tolerates_typo() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        // "rast" is one edit away from "rust"
        let strict = idx.search("rast", 10).unwrap();
        let fuzzy = idx.search_with_options("rast", 10, true, None).unwrap();
        assert!(
            fuzzy.len() > strict.len(),
            "fuzzy should find more results than strict for a typo query"
        );
        assert!(fuzzy.iter().any(|(p, _)| p == Path::new("rust.md")));
    }

    #[test]
    fn search_with_field_filter_title_only() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        let results = idx
            .search_with_options("rust", 10, false, Some(&[SearchField::Title]))
            .unwrap();
        assert!(results.iter().any(|(p, _)| p == Path::new("rust.md")));
        // "cooking" has no title relation to "rust"
        assert!(!results.iter().any(|(p, _)| p == Path::new("cooking.md")));
    }

    #[test]
    fn search_with_field_filter_body_only() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        // "pasta" appears only in cooking.md body
        let results = idx
            .search_with_options("pasta", 10, false, Some(&[SearchField::Body]))
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, PathBuf::from("cooking.md"));
    }

    #[test]
    fn facet_term_query_roundtrip() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        let searcher = idx.reader.searcher();
        let facet = Facet::from_path(["programming"]);
        let term = Term::from_facet(idx.ts.f_tags, &facet);
        let tq = TermQuery::new(term, IndexRecordOption::Basic);
        let top_docs = searcher
            .search(&tq, &TopDocs::with_limit(10).order_by_score())
            .unwrap();
        assert!(
            !top_docs.is_empty(),
            "direct facet TermQuery should find rust.md"
        );
    }

    #[test]
    fn search_with_field_filter_tags() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        // "programming" is a tag on rust.md
        let results = idx
            .search_with_options("programming", 10, false, Some(&[SearchField::Tags]))
            .unwrap();
        assert!(
            results.iter().any(|(p, _)| p == Path::new("rust.md")),
            "tag search should find rust.md tagged 'programming'"
        );
    }

    #[test]
    fn search_with_options_empty_query() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        assert!(
            idx.search_with_options("", 10, true, None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn search_fuzzy_and_field_combined() {
        let (dir, notes) = setup_vault();
        let idx = TantivyIndex::build(dir.path(), &notes).unwrap();

        // "pythn" is a typo for "python", search only in titles
        let results = idx
            .search_with_options("pythn", 10, true, Some(&[SearchField::Title]))
            .unwrap();
        assert!(
            results.iter().any(|(p, _)| p == Path::new("python.md")),
            "fuzzy + title filter should find python.md for 'pythn'"
        );
    }
}
