//! Wikilink, tag, and block-reference extraction and resolution.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::path::{canonical_unicode_key, logical_file_name};

/// Index the exact source spellings under normalized stems and full paths.
/// A case-sensitive vault may have multiple files under either lookup key.
#[derive(Debug, Clone)]
pub struct LinkResolver {
    by_stem: HashMap<String, Vec<PathBuf>>,
    by_path: HashMap<String, Vec<PathBuf>>,
}

/// Build a [`LinkResolver`] from a slice of vault-relative note paths.
pub fn build_link_resolver(note_paths: &[PathBuf]) -> LinkResolver {
    LinkResolver::from_paths(note_paths.iter().cloned())
}

impl LinkResolver {
    pub(super) fn from_paths(paths: impl ExactSizeIterator<Item = PathBuf>) -> Self {
        let mut resolver = Self {
            by_stem: HashMap::with_capacity(paths.len()),
            by_path: HashMap::with_capacity(paths.len()),
        };
        for path in paths {
            resolver.add_path(path);
        }
        resolver
    }

    /// Resolve a wikilink target to a file path.
    ///
    /// Bare names require a unique normalized stem across the vault. A path
    /// with a folder prefers the exact spelling (an optional `.md` may be
    /// omitted), then allows one unique NFC and case-insensitive match.
    pub fn resolve(&self, target: &str) -> Option<PathBuf> {
        self.resolve_ref(target).map(Path::to_owned)
    }

    pub(super) fn resolve_ref(&self, target: &str) -> Option<&Path> {
        let key = Self::normalize_target(target);
        let paths = self.candidates(&key);
        if let [single] = paths {
            return Some(single);
        }
        if paths.is_empty() || !key.contains('/') {
            return None;
        }

        // Only a qualified collision needs a spelling comparison. Omitting
        // the extension cannot choose between files differing only by .md case.
        let same = |name: &str| name.split(['/', '\\']).eq(target.split(['/', '\\']));
        let mut exact = paths.iter().filter(|path| {
            let Some(name) = path.to_str() else {
                return false;
            };
            same(name)
                || name
                    .rsplit_once('.')
                    .is_some_and(|(stem, ext)| ext.eq_ignore_ascii_case("md") && same(stem))
        });
        let path = exact.next()?;
        exact.next().is_none().then_some(path.as_path())
    }

    /// Return all paths matching the normalized target, including collisions.
    pub fn resolve_candidates(&self, target: &str) -> Vec<PathBuf> {
        self.candidates(&Self::normalize_target(target)).to_vec()
    }

    fn candidates(&self, key: &str) -> &[PathBuf] {
        let table = if key.is_empty() {
            return &[];
        } else if key.contains('/') {
            &self.by_path
        } else {
            &self.by_stem
        };
        table.get(key).map_or(&[], Vec::as_slice)
    }

    /// Check if a wikilink target resolves to any existing note.
    pub fn is_resolved(&self, target: &str) -> bool {
        self.resolve_ref(target).is_some()
    }

    /// Register a file path once, preserving distinct native spellings.
    pub fn add_path(&mut self, path: PathBuf) {
        let paths = self
            .by_path
            .entry(Self::path_key(&path))
            .or_insert_with(|| Vec::with_capacity(1));
        if paths.iter().any(|p| p.as_os_str() == path.as_os_str()) {
            return;
        }
        paths.push(path.clone());
        self.by_stem
            .entry(Self::stem_key(&path))
            .or_insert_with(|| Vec::with_capacity(1))
            .push(path);
    }

    /// Remove a file path from the resolver.
    pub fn remove_path(&mut self, path: &Path) {
        for (table, key) in [
            (&mut self.by_stem, Self::stem_key(path)),
            (&mut self.by_path, Self::path_key(path)),
        ] {
            if let Some(paths) = table.get_mut(&key) {
                paths.retain(|p| p.as_os_str() != path.as_os_str());
                if paths.is_empty() {
                    table.remove(&key);
                }
            }
        }
    }

    /// Atomically move a path from `old` to `new` in both maps.
    pub fn rename_path(&mut self, old: &Path, new: PathBuf) {
        self.remove_path(old);
        self.add_path(new);
    }

    /// Fold separators, normalize to NFC, lowercase and strip one optional `.md`.
    fn normalize_target(target: &str) -> String {
        let mut key = target.replace('\\', "/");
        if key.is_ascii() {
            key.make_ascii_lowercase();
        } else {
            key = canonical_unicode_key(&key).to_lowercase();
        }
        if key.ends_with(".md") {
            key.truncate(key.len() - 3);
        }
        key
    }

    /// Compute the path-based lookup key for a vault-relative path.
    /// `.md` files: path without `.md`, lowercased.
    /// Other files: full path, lowercased.
    fn path_key(path: &Path) -> String {
        Self::normalize_target(&path.to_string_lossy())
    }

    /// Compute the stem-based lookup key for a vault-relative path.
    /// `.md` files: filename without `.md`, lowercased.
    /// Other files: full filename with extension, lowercased.
    fn stem_key(path: &Path) -> String {
        Self::normalize_target(logical_file_name(path).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_normalization::UnicodeNormalization;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn paths(strs: &[&str]) -> Vec<PathBuf> {
        strs.iter().map(|s| p(s)).collect()
    }

    // -- stem resolution --

    #[test]
    fn unique_stem_resolves() {
        let r = build_link_resolver(&paths(&["notes/hello.md"]));
        assert_eq!(r.resolve("hello"), Some(p("notes/hello.md")));
    }

    #[test]
    fn registering_the_same_path_twice_keeps_both_lookups_unique() {
        let mut r = build_link_resolver(&paths(&["notes/a.md", "notes/a.md"]));
        for target in ["a", "notes/a"] {
            assert_eq!(r.resolve(target), Some(p("notes/a.md")));
            assert_eq!(r.resolve_candidates(target), paths(&["notes/a.md"]));
        }
        r.add_path(p("notes/A.md"));
        assert_eq!(r.resolve("a"), None);
        assert_eq!(r.resolve("notes/A"), Some(p("notes/A.md")));
        r.remove_path(&p("notes/a.md"));
        assert_eq!(r.resolve("a"), Some(p("notes/A.md")));
    }

    #[test]
    fn ambiguous_stem_returns_none() {
        let r = build_link_resolver(&paths(&["notes/hello.md", "archive/hello.md"]));
        assert_eq!(r.resolve("hello"), None);
    }

    #[test]
    fn ambiguous_stem_lists_all_candidates() {
        let r = build_link_resolver(&paths(&["notes/hello.md", "archive/hello.md"]));
        let mut c = r.resolve_candidates("hello");
        c.sort();
        assert_eq!(c, paths(&["archive/hello.md", "notes/hello.md"]));
    }

    #[test]
    fn nonexistent_stem_returns_none() {
        let r = build_link_resolver(&paths(&["notes/hello.md"]));
        assert_eq!(r.resolve("missing"), None);
        assert!(r.resolve_candidates("missing").is_empty());
    }

    // -- path resolution --

    #[test]
    fn path_resolves_without_md() {
        let r = build_link_resolver(&paths(&["notes/hello.md", "archive/hello.md"]));
        assert_eq!(r.resolve("notes/hello"), Some(p("notes/hello.md")));
        assert_eq!(r.resolve("archive/hello"), Some(p("archive/hello.md")));
    }

    #[test]
    fn path_resolves_with_md() {
        let r = build_link_resolver(&paths(&["notes/hello.md"]));
        assert_eq!(r.resolve("notes/hello.md"), Some(p("notes/hello.md")));
    }

    #[test]
    fn path_miss_returns_none() {
        let r = build_link_resolver(&paths(&["notes/hello.md"]));
        assert_eq!(r.resolve("wrong/hello"), None);
    }

    #[test]
    fn stem_resolves_across_unicode_normalization_forms() {
        let composed = "знаний.md";
        let decomposed: String = composed.nfd().collect();
        let decomposed_path = PathBuf::from(format!("notes/{decomposed}"));
        let r = build_link_resolver(std::slice::from_ref(&decomposed_path));

        assert_eq!(r.resolve("знаний"), Some(decomposed_path));
    }

    #[test]
    fn stem_resolves_from_decomposed_target_to_composed_path() {
        let composed_path = p("notes/знаний.md");
        let decomposed_target: String = "знаний".nfd().collect();
        let r = build_link_resolver(std::slice::from_ref(&composed_path));

        assert_eq!(r.resolve(&decomposed_target), Some(composed_path));
    }

    #[test]
    fn normalized_stem_ambiguity_returns_none() {
        let composed_path = p("notes/café.md");
        let decomposed: String = "café.md".nfd().collect();
        let decomposed_path = PathBuf::from(format!("archive/{decomposed}"));
        let r = build_link_resolver(&[composed_path, decomposed_path]);

        assert_eq!(r.resolve("café"), None);
    }

    #[test]
    fn path_resolves_across_unicode_normalization_forms() {
        let composed = "02_База-знаний/Сущности/lic1c.md";
        let decomposed: String = composed.nfd().collect();
        let decomposed_path = PathBuf::from(&decomposed);
        let r = build_link_resolver(std::slice::from_ref(&decomposed_path));

        assert_eq!(
            r.resolve("02_База-знаний/Сущности/lic1c"),
            Some(decomposed_path)
        );
    }

    #[test]
    fn colliding_paths_prefer_exact_spelling_and_restore_the_survivor() {
        for (one, other) in [
            ("Notes/Hello.md", "notes/hello.md"),
            ("Notes/Café.md", "Notes/Cafe\u{301}.md"),
        ] {
            for (first, second) in [(one, other), (other, one)] {
                let mut resolver = build_link_resolver(&paths(&[first, second]));
                let bare = first.strip_suffix(".md").unwrap();
                let folded = bare.to_uppercase();
                assert_eq!(resolver.resolve(first), Some(p(first)));
                assert_eq!(resolver.resolve(second), Some(p(second)));
                assert_eq!(resolver.resolve(&bare.replace('/', "\\")), Some(p(first)));
                assert_eq!(resolver.resolve(&folded), None);
                assert_eq!(
                    resolver.resolve_candidates(&folded),
                    paths(&[first, second])
                );
                assert_eq!(
                    resolver.resolve(logical_file_name(Path::new(first)).unwrap()),
                    None
                );
                resolver.remove_path(Path::new(first));
                assert_eq!(resolver.resolve(&folded), Some(p(second)));
                resolver.add_path(p(first));
                assert_eq!(resolver.resolve(&folded), None);
                assert_eq!(resolver.resolve(second), Some(p(second)));
            }
        }
    }

    #[test]
    fn omitted_extension_cannot_choose_between_case_variants() {
        let resolver = build_link_resolver(&paths(&["notes/file.md", "notes/file.MD"]));
        assert_eq!(resolver.resolve("notes/file"), None);
        assert_eq!(resolver.resolve("notes/file.Md"), None);
        assert_eq!(resolver.resolve("notes/file.md"), Some(p("notes/file.md")));
        assert_eq!(resolver.resolve("notes/file.MD"), Some(p("notes/file.MD")));
    }

    // -- case insensitivity --

    #[test]
    fn stem_case_insensitive() {
        let r = build_link_resolver(&paths(&["Notes/Hello World.md"]));
        assert_eq!(r.resolve("hello world"), Some(p("Notes/Hello World.md")));
        assert_eq!(r.resolve("HELLO WORLD"), Some(p("Notes/Hello World.md")));
        assert_eq!(r.resolve("Hello World"), Some(p("Notes/Hello World.md")));
    }

    #[test]
    fn path_case_insensitive() {
        let r = build_link_resolver(&paths(&["Notes/Hello.md"]));
        assert_eq!(r.resolve("notes/hello"), Some(p("Notes/Hello.md")));
        assert_eq!(r.resolve("NOTES/HELLO"), Some(p("Notes/Hello.md")));
    }

    // -- .md extension handling --

    #[test]
    fn md_extension_stripped_from_target() {
        let r = build_link_resolver(&paths(&["hello.md"]));
        assert_eq!(r.resolve("hello"), Some(p("hello.md")));
        assert_eq!(r.resolve("hello.md"), Some(p("hello.md")));
    }

    // -- non-markdown files --

    #[test]
    fn non_md_requires_extension_in_stem_lookup() {
        let r = build_link_resolver(&paths(&["assets/image.png"]));
        assert_eq!(r.resolve("image.png"), Some(p("assets/image.png")));
        assert_eq!(r.resolve("image"), None);
    }

    #[test]
    fn non_md_path_lookup() {
        let r = build_link_resolver(&paths(&["assets/image.png"]));
        assert_eq!(r.resolve("assets/image.png"), Some(p("assets/image.png")));
    }

    // -- edge cases --

    #[test]
    fn empty_target_returns_none() {
        let r = build_link_resolver(&paths(&["notes/hello.md"]));
        assert_eq!(r.resolve(""), None);
        assert!(r.resolve_candidates("").is_empty());
    }

    #[test]
    fn empty_resolver() {
        let r = build_link_resolver(&[]);
        assert_eq!(r.resolve("anything"), None);
        assert!(!r.is_resolved("anything"));
    }

    #[test]
    fn root_level_note() {
        let r = build_link_resolver(&paths(&["note.md"]));
        assert_eq!(r.resolve("note"), Some(p("note.md")));
    }

    #[test]
    fn server_names_resolve_without_native_drive_interpretation() {
        let r = build_link_resolver(&paths(&["a:b.md", "notes/CON.md"]));
        assert_eq!(r.resolve("a:b"), Some(p("a:b.md")));
        assert_eq!(r.resolve("CON"), Some(p("notes/CON.md")));
        assert_eq!(r.resolve("notes/CON"), Some(p("notes/CON.md")));
    }

    #[test]
    fn deeply_nested_note() {
        let r = build_link_resolver(&paths(&["a/b/c/d/note.md"]));
        assert_eq!(r.resolve("note"), Some(p("a/b/c/d/note.md")));
        assert_eq!(r.resolve("a/b/c/d/note"), Some(p("a/b/c/d/note.md")));
    }

    // -- is_resolved --

    #[test]
    fn is_resolved_delegates_to_resolve() {
        let r = build_link_resolver(&paths(&["notes/hello.md"]));
        assert!(r.is_resolved("hello"));
        assert!(!r.is_resolved("missing"));
    }

    // -- mutations --

    #[test]
    fn add_path_makes_resolvable() {
        let mut r = build_link_resolver(&[]);
        assert!(!r.is_resolved("hello"));

        r.add_path(p("notes/hello.md"));
        assert_eq!(r.resolve("hello"), Some(p("notes/hello.md")));
        assert_eq!(r.resolve("notes/hello"), Some(p("notes/hello.md")));
    }

    #[test]
    fn remove_path_clears_both_maps() {
        let mut r = build_link_resolver(&paths(&["notes/hello.md"]));
        assert!(r.is_resolved("hello"));

        r.remove_path(&p("notes/hello.md"));
        assert!(!r.is_resolved("hello"));
        assert_eq!(r.resolve("notes/hello"), None);
    }

    #[test]
    fn remove_from_ambiguous_restores_unique() {
        let mut r = build_link_resolver(&paths(&["notes/hello.md", "archive/hello.md"]));
        assert_eq!(r.resolve("hello"), None);

        r.remove_path(&p("archive/hello.md"));
        assert_eq!(r.resolve("hello"), Some(p("notes/hello.md")));
    }

    #[test]
    fn rename_updates_both_lookups() {
        let mut r = build_link_resolver(&paths(&["old/note.md"]));
        assert_eq!(r.resolve("old/note"), Some(p("old/note.md")));

        r.rename_path(&p("old/note.md"), p("new/note.md"));

        assert_eq!(r.resolve("old/note"), None);
        assert_eq!(r.resolve("new/note"), Some(p("new/note.md")));
        assert_eq!(r.resolve("note"), Some(p("new/note.md")));
    }

    #[test]
    fn rename_into_ambiguous() {
        let mut r = build_link_resolver(&paths(&["a/note.md"]));
        r.add_path(p("b/note.md"));
        assert_eq!(r.resolve("note"), None);

        r.rename_path(&p("b/note.md"), p("b/other.md"));
        assert_eq!(r.resolve("note"), Some(p("a/note.md")));
        assert_eq!(r.resolve("other"), Some(p("b/other.md")));
    }

    #[test]
    fn remove_nonexistent_is_harmless() {
        let mut r = build_link_resolver(&paths(&["notes/hello.md"]));
        r.remove_path(&p("does/not/exist.md"));
        assert!(r.is_resolved("hello"));
    }

    #[test]
    fn backslash_normalized_in_target() {
        let r = build_link_resolver(&paths(&["notes/hello.md"]));
        assert_eq!(r.resolve("notes\\hello"), Some(p("notes/hello.md")));
    }
}
