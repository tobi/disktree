//! The set of paths marked for removal.
//!
//! Marks are keyed by absolute path, not by tree position: the tree is
//! re-scanned after a removal, and a mark must survive that (or be reported as
//! gone) rather than silently pointing at a different node.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::ops::Bound::{Excluded, Unbounded};
use std::path::Path;

use disktree_core::path_style::PathStyle;
use disktree_core::removal::Target;
use disktree_core::tree::{Metric, Node};
use rustc_hash::{FxHashMap, FxHashSet};

/// Marked paths, in the order they were marked.
///
/// The index holds the exact text of each path. `PathBuf` equality on
/// Windows compares components and treats `\` as a separator, so a Unix
/// host's `/a/b\c` would equal `/a/b/c` there.
#[derive(Debug, Default)]
pub struct Marks {
    items: Vec<Target>,
    index: BTreeSet<OsString>,
    /// Bumped whenever the marks, or the tree they were last read from,
    /// change: what a cache derived from them is keyed by.
    generation: u64,
}

#[derive(Clone, Copy)]
enum Lookup {
    Refresh,
    Crumbs,
}

#[derive(Default)]
struct Wanted<'a> {
    found: Option<(usize, Node<'a>)>,
    marks: Vec<usize>,
}

impl Marks {
    pub fn contains(&self, path: &Path) -> bool {
        self.index.contains(path.as_os_str())
    }

    pub fn items(&self) -> &[Target] {
        &self.items
    }

    pub const fn len(&self) -> usize {
        self.items.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// See the field: differs whenever the marks may have.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Mark `target`, or unmark it when it is already marked.
    ///
    /// Returns `true` when the path ended up marked.
    pub fn toggle(&mut self, target: Target) -> bool {
        self.generation += 1;
        if self.index.remove(target.path.as_os_str()) {
            self.items.retain(|item| {
                item.path.as_os_str() != target.path.as_os_str()
            });
            false
        } else {
            self.index.insert(target.path.clone().into_os_string());
            self.items.push(target);
            true
        }
    }

    pub fn remove(&mut self, path: &Path) {
        self.generation += 1;
        if self.index.remove(path.as_os_str()) {
            self.items
                .retain(|item| item.path.as_os_str() != path.as_os_str());
        }
    }

    pub fn clear(&mut self) {
        self.generation += 1;
        self.items.clear();
        self.index.clear();
    }

    pub fn ancestor<'a>(
        &self,
        path: &'a Path,
        style: PathStyle,
    ) -> Option<&'a Path> {
        style.ancestors(path).skip(1).find(|parent| {
            #[cfg(test)]
            WORK.set(WORK.get() + 1);
            self.contains(parent)
        })
    }

    /// Paths built by `PathStyle` use the same separator after each parent.
    /// Include it in the prefix so "a-" cannot hide "a/b" in lexical order.
    /// Exclude the prefix itself, which can be the marked root.
    pub fn absorb(&mut self, path: &Path, style: PathStyle) -> usize {
        let prefix = style.join(path, "").into_os_string();
        #[cfg(test)]
        WORK.set(WORK.get() + 1);
        if !self
            .index
            .range((Excluded(prefix), Unbounded))
            .next()
            .is_some_and(|next| style.is_below(Path::new(next), path))
        {
            return 0;
        }
        let before = self.items.len();
        self.items.retain(|item| {
            #[cfg(test)]
            WORK.set(WORK.get() + 1);
            if style.is_below(&item.path, path) {
                self.index.remove(item.path.as_os_str());
                false
            } else {
                true
            }
        });
        self.generation += 1;
        before - self.items.len()
    }

    pub fn crumbs(
        &self,
        root_path: &Path,
        root: Node<'_>,
        style: PathStyle,
    ) -> FxHashSet<Vec<usize>> {
        self.resolve(root_path, root, style, Lookup::Crumbs)
            .into_iter()
            .flatten()
            .map(|(_, crumbs)| crumbs)
            .collect()
    }

    /// Group requests by the next name before walking a directory. Each
    /// visible entry is visited at most once, and scratch space depends on
    /// the requested paths even when a directory has millions of children.
    fn resolve<'a>(
        &self,
        root_path: &Path,
        root: Node<'a>,
        style: PathStyle,
        lookup: Lookup,
    ) -> Vec<Option<(Node<'a>, Vec<usize>)>> {
        let mut result = vec![None; self.len()];
        let mut paths = Vec::new();
        let mut requests = Vec::new();
        for (i, item) in self.items.iter().enumerate() {
            if let Some(names) = style.relative(root_path, &item.path) {
                requests.push(paths.len());
                paths.push((i, names.into_iter(), Vec::new()));
            }
        }
        let mut pending = vec![(root, requests)];
        while let Some((parent, requests)) = pending.pop() {
            let mut wanted = FxHashMap::default();
            for request in requests {
                let (i, names, crumbs) = &mut paths[request];
                if let Some(name) = names.next() {
                    let group =
                        wanted.entry(name).or_insert_with(Wanted::default);
                    group.marks.push(request);
                } else {
                    result[*i] = Some((parent, std::mem::take(crumbs)));
                }
            }
            if wanted.is_empty() {
                continue;
            }
            let mut remaining = wanted.len();
            // Lossy names can collide. Take the first match in the
            // consumer's order: display order for crumbs, directories
            // first for refresh, just like a single child_named lookup.
            let mut record = |index, name: &str, node: Node<'a>| {
                #[cfg(test)]
                WORK.set(WORK.get() + 1);
                if let Some(group) = wanted.get_mut(name)
                    && group.found.is_none()
                {
                    group.found = Some((index, node));
                    remaining -= 1;
                }
                remaining == 0
            };
            match lookup {
                Lookup::Crumbs => {
                    for (index, child) in parent.child_entries().enumerate() {
                        if record(index, child.name(), child.node()) {
                            break;
                        }
                    }
                }
                Lookup::Refresh => {
                    for (index, (name, node)) in
                        parent.children_for_lookup().enumerate()
                    {
                        if record(index, name, node) {
                            break;
                        }
                    }
                }
            }
            for group in wanted.into_values() {
                let Some((index, child)) = group.found else {
                    continue;
                };
                if matches!(lookup, Lookup::Crumbs) {
                    for &request in &group.marks {
                        paths[request].2.push(index);
                    }
                }
                pending.push((child, group.marks));
            }
        }
        result
    }

    /// Missing paths stay in Review but contribute no bytes.
    pub fn refresh(
        &mut self,
        root_path: &Path,
        root: Node<'_>,
        _metric: Metric,
        style: PathStyle,
    ) {
        if let [item] = self.items.as_mut_slice() {
            update(item, find(root_path, root, &item.path, style), style);
        } else if !self.is_empty() {
            let nodes = self.resolve(root_path, root, style, Lookup::Refresh);
            for (item, resolved) in self.items.iter_mut().zip(nodes) {
                update(item, resolved.map(|(node, _)| node), style);
            }
        }
        self.generation += 1;
    }
}

fn update(item: &mut Target, node: Option<Node<'_>>, style: PathStyle) {
    if let Some(node) = node {
        item.bytes = node.bytes();
        item.is_dir = node.is_dir();
        item.hidden = is_hidden(&item.path, style);
    } else {
        item.bytes = 0;
    }
}

/// Walk the tree to the node at an absolute path. Names are compared one at a
/// time, split by the scanned machine's rules, so a name containing another
/// platform's separator cannot confuse it.
pub fn find<'a>(
    root_path: &Path,
    root: Node<'a>,
    path: &Path,
    style: PathStyle,
) -> Option<Node<'a>> {
    let mut node = root;
    for name in style.relative(root_path, path)? {
        node = node.child_named(&name)?;
    }
    Some(node)
}

/// A dotfile or dot-directory by name.
pub fn is_hidden(path: &Path, style: PathStyle) -> bool {
    style
        .file_name(path)
        .is_some_and(|name| name.to_string_lossy().starts_with('.'))
}

/// Shorten a path for display: `~` for the home directory, and the path with
/// the home prefix replaced when it is below it. The separator is the scanned
/// machine's, so Windows shows `~\AppData\Local`, not `~/AppData\Local`, and
/// a Unix host shows `~/.cache` on every client.
pub fn display_path(
    path: &Path,
    home: Option<&Path>,
    style: PathStyle,
) -> String {
    let separator = style.separator();
    match home.and_then(|home| style.relative(home, path)) {
        Some(names) if names.is_empty() => "~".to_string(),
        Some(names) => names.iter().fold("~".to_string(), |mut text, name| {
            text.push(separator);
            text.push_str(name);
            text
        }),
        None => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use disktree_core::tree::{Draft, NodeKind, Tree};
    use std::path::PathBuf;

    const NATIVE: PathStyle = PathStyle::Native;

    fn file(name: &str, bytes: u64) -> Draft {
        Draft::entry(name, NodeKind::File, bytes)
    }

    fn tree() -> Tree {
        let mut root = Draft::directory("home");
        let mut cache = Draft::directory(".cache");
        cache.children.push(file("blob.bin", 900));
        root.children.push(cache);
        root.children.push(file("notes.bin", 100));
        Tree::from_draft(&root, Metric::Bytes)
    }

    fn target(path: &str, bytes: u64) -> Target {
        Target {
            path: PathBuf::from(path),
            bytes,
            is_dir: false,
            hidden: false,
        }
    }

    #[test]
    fn a_mark_ending_in_a_separator_covers_its_children() {
        let mut marks = Marks::default();
        marks.toggle(target("/child", 1));
        marks.toggle(target("/", 1));
        assert_eq!(marks.absorb(Path::new("/"), PathStyle::Posix), 1);
        assert_eq!(marks.len(), 1);
    }

    #[test]
    fn posix_mark_sequences_match_a_flat_queue() {
        // All four-step histories include re-adds after absorption, a
        // separator from another platform and a near-prefix neighbour.
        let paths = ["/a", "/a/b", "/a/b/c", "/a-", r"/a\b", "/z"];
        let style = PathStyle::Posix;
        for mut code in 0..paths.len().pow(4) {
            let mut marks = Marks::default();
            let mut model: Vec<&str> = Vec::new();
            for _ in 0..4 {
                let name = paths[code % paths.len()];
                code /= paths.len();
                let path = Path::new(name);
                let covered =
                    model.iter().any(|p| name.starts_with(&format!("{p}/")));
                assert_eq!(marks.ancestor(path, style).is_some(), covered);
                if !covered {
                    if model.contains(&name) {
                        model.retain(|p| *p != name);
                        assert!(!marks.toggle(target(name, 1)));
                    } else {
                        let before = model.len();
                        model.retain(|p| !p.starts_with(&format!("{name}/")));
                        assert!(marks.toggle(target(name, 1)));
                        assert_eq!(
                            marks.absorb(path, style),
                            before - model.len()
                        );
                        model.push(name);
                    }
                }
                assert!(
                    marks
                        .items()
                        .iter()
                        .map(|item| item.path.to_str().expect("fixture"))
                        .eq(model.iter().copied())
                );
                for candidate in paths {
                    assert_eq!(
                        marks.contains(Path::new(candidate)),
                        model.contains(&candidate)
                    );
                }
            }
        }
    }

    #[test]
    fn refreshing_directory_marks_skips_larger_sibling_files() {
        let mut visits = Vec::new();
        for width in [64, 128, 256] {
            let mut draft = Draft::directory("srv");
            for (name, bytes) in [("a", 1), ("b", 2)] {
                let mut dir = Draft::directory(name);
                dir.children.push(file("data", bytes));
                draft.children.push(dir);
            }
            // Size order puts every file before either marked directory.
            for i in 0..width {
                draft.children.push(file(&format!("large-{i}"), 100));
            }
            let tree = Tree::from_draft(&draft, Metric::Bytes);
            let mut marks = Marks::default();
            marks.toggle(target("/srv/a", 0));
            marks.toggle(target("/srv/b", 0));
            WORK.set(0);
            marks.refresh(
                Path::new("/srv"),
                tree.root(),
                Metric::Bytes,
                PathStyle::Posix,
            );
            visits.push(WORK.get());
            assert!(marks.items().iter().all(|item| item.is_dir));
            assert!(marks.items().iter().map(|item| item.bytes).eq([1, 2]));
        }
        assert_eq!(visits, [2, 2, 2]);
    }

    #[test]
    fn batched_marks_follow_names_across_reordered_and_missing_entries() {
        let style = PathStyle::Posix;
        let base = Path::new("/srv");
        let mut marks = Marks::default();
        for name in ["/srv/a/b", r"/srv/a\b", "/srv/absent"] {
            marks.toggle(target(name, 99));
        }
        for bytes in [1, 0, 20] {
            let mut draft = Draft::directory("srv");
            let mut dir = Draft::directory("a");
            if bytes != 0 {
                dir.children.push(file("b", bytes));
            }
            draft.children.extend([dir, file(r"a\b", 10)]);
            let tree = Tree::from_draft(&draft, Metric::Bytes);
            let root = tree.root();
            marks.refresh(base, root, Metric::Bytes, style);
            assert!(
                marks
                    .items()
                    .iter()
                    .map(|item| item.bytes)
                    .eq([bytes, 10, 0])
            );
            let crumbs = marks.crumbs(base, root, style);
            let mut sizes: Vec<_> = crumbs
                .iter()
                .map(|c| root.resolve(c).expect("visible").bytes())
                .collect();
            sizes.sort_unstable();
            let mut expected = vec![10];
            if bytes != 0 {
                expected.push(bytes);
            }
            expected.sort_unstable();
            assert_eq!(sizes, expected);
        }
    }

    #[test]
    fn toggling_marks_and_unmarks() {
        let mut marks = Marks::default();
        assert!(marks.toggle(target("/home/tobi/a", 1)));
        assert!(marks.contains(Path::new("/home/tobi/a")));
        assert_eq!(marks.len(), 1);
        assert!(!marks.toggle(target("/home/tobi/a", 1)));
        assert!(marks.is_empty());
    }

    #[test]
    fn marking_the_same_path_twice_keeps_one_entry() {
        let mut marks = Marks::default();
        marks.toggle(target("/home/tobi/a", 1));
        marks.toggle(target("/home/tobi/a", 1));
        marks.toggle(target("/home/tobi/a", 1));
        assert_eq!(marks.len(), 1);
    }

    #[test]
    fn refresh_re_reads_sizes_from_a_new_tree() {
        let root_path = Path::new("/home/tobi");
        let root = tree();
        let mut marks = Marks::default();
        marks.toggle(target("/home/tobi/.cache", 0));
        marks.toggle(target("/home/tobi/gone", 500));

        marks.refresh(root_path, root.root(), Metric::Bytes, NATIVE);
        assert_eq!(marks.items()[0].bytes, 900);
        assert!(marks.items()[0].is_dir);
        assert!(marks.items()[0].hidden, "the .cache mark is hidden");
        assert_eq!(marks.items()[1].bytes, 0, "a path that no longer exists");
    }

    #[test]
    fn find_matches_whole_components_only() {
        let tree = tree();
        let root = tree.root();
        assert!(
            find(
                Path::new("/home/tobi"),
                root,
                Path::new("/home/tobi/.cache"),
                NATIVE
            )
            .is_some()
        );
        assert!(
            find(
                Path::new("/home/tobi"),
                root,
                Path::new("/home/tobi/.cache/blob.bin"),
                NATIVE
            )
            .is_some()
        );
        assert!(
            find(
                Path::new("/home/tobi"),
                root,
                Path::new("/home/tobi/cache"),
                NATIVE
            )
            .is_none()
        );
        assert!(
            find(
                Path::new("/elsewhere"),
                root,
                Path::new("/home/tobi/notes.bin"),
                NATIVE
            )
            .is_none()
        );
    }

    #[test]
    fn display_path_shortens_the_home_prefix() {
        let home = Path::new("/home/tobi");
        let separator = std::path::MAIN_SEPARATOR;
        assert_eq!(
            display_path(&home.join(".cache").join("npm"), Some(home), NATIVE),
            format!("~{separator}.cache{separator}npm")
        );
        assert_eq!(display_path(home, Some(home), NATIVE), "~");
        assert_eq!(
            display_path(Path::new("/var/log"), Some(home), NATIVE),
            "/var/log"
        );
        assert_eq!(
            display_path(Path::new("/var/log"), None, NATIVE),
            "/var/log"
        );
    }

    /// A Unix host's paths read the same on every client: `/` after `~`, and
    /// a name holding `\` is one name, not two.
    #[test]
    fn remote_paths_display_and_resolve_by_posix_rules() {
        let posix = PathStyle::Posix;
        let home = Path::new("/home/tobi");
        assert_eq!(
            display_path(Path::new("/home/tobi/.cache/npm"), Some(home), posix),
            "~/.cache/npm"
        );
        assert_eq!(
            display_path(Path::new("/home/tobix"), Some(home), posix),
            "/home/tobix"
        );
        let mut draft = Draft::directory("home");
        draft.children.push(file(r"a\b", 7));
        let built = Tree::from_draft(&draft, Metric::Bytes);
        assert!(
            find(home, built.root(), Path::new(r"/home/tobi/a\b"), posix)
                .is_some()
        );
        assert!(
            find(home, built.root(), Path::new("/home/tobi/a/b"), posix)
                .is_none()
        );
        assert!(!is_hidden(Path::new(r"/srv/x\.hidden"), posix));
        assert!(is_hidden(Path::new("/srv/.cache"), posix));
    }

    /// Marks are keyed by the exact path text, so `/a/b\c` and `/a/b/c`
    /// stay two marks even where `PathBuf` would call them equal.
    #[test]
    fn marks_compare_the_exact_path() {
        let mut marks = Marks::default();
        marks.toggle(target(r"/srv/b\c", 1));
        assert!(!marks.contains(Path::new("/srv/b/c")));
        assert!(marks.toggle(target("/srv/b/c", 1)));
        assert_eq!(marks.len(), 2);
        marks.remove(Path::new("/srv/b/c"));
        assert!(marks.contains(Path::new(r"/srv/b\c")));
    }
}

#[cfg(test)]
thread_local! {
    pub static WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
