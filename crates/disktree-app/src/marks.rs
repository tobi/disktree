//! The set of paths marked for removal.
//!
//! Marks are keyed by absolute path, not by tree position: the tree is
//! re-scanned after a removal, and a mark must survive that (or be reported as
//! gone) rather than silently pointing at a different node.

use std::ffi::OsString;
use std::path::Path;

use disktree_core::path_style::PathStyle;
use disktree_core::removal::{Target, plan};
use disktree_core::tree::{Metric, Node, Tree};
use rustc_hash::FxHashSet;

/// Marked paths, in the order they were marked.
///
/// The index holds the exact text of each path. `PathBuf` equality on
/// Windows compares components and treats `\` as a separator, so a Unix
/// host's `/a/b\c` would equal `/a/b/c` there.
#[derive(Debug, Default)]
pub struct Marks {
    items: Vec<Target>,
    index: FxHashSet<OsString>,
    /// Bumped whenever the marks, or the tree they were last read from,
    /// change: what a cache derived from them is keyed by.
    generation: u64,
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

    /// Re-read sizes from a freshly scanned tree and drop marks whose path no
    /// longer exists, so the tally never claims space that is already gone.
    pub fn refresh(
        &mut self,
        root_path: &Path,
        root: Node<'_>,
        _metric: Metric,
        style: PathStyle,
    ) {
        let mut resolved = Vec::with_capacity(self.items.len());
        for item in &self.items {
            match find(root_path, root, &item.path, style) {
                Some(node) => resolved.push(Target {
                    bytes: node.bytes(),
                    held: 0,
                    is_dir: node.is_dir(),
                    hidden: is_hidden(&item.path, style),
                    path: item.path.clone(),
                }),
                None => resolved.push(Target {
                    bytes: 0,
                    held: 0,
                    ..item.clone()
                }),
            }
        }
        self.items = resolved;
        self.generation += 1;
    }

    /// Work out what each mark leaves on disk through a hardlink that stays.
    /// That depends on the marks together, so it is asked again whenever one
    /// comes or goes.
    pub fn settle_links(
        &mut self,
        root_path: &Path,
        tree: &Tree,
        style: PathStyle,
    ) {
        let arena = tree.arena();
        // Also every tree of another machine, whose links are not kept: its
        // paths are not for this machine's guards to judge.
        if arena.hardlinks().is_empty() {
            return;
        }
        self.generation += 1;
        // A mark the plan refuses stays, and holds what it shares.
        let blocked = plan(&self.items, root_path).blocked;
        let (found, picked): (Vec<usize>, Vec<_>) = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                blocked.iter().all(|refused| refused.path != item.path)
            })
            .filter_map(|(index, item)| {
                // Not `find`: a marked entry that is hidden from view goes
                // with the rest.
                let names = style.relative(root_path, &item.path)?;
                let id =
                    arena.find_relative(names.iter().map(AsRef::as_ref))?;
                Some((index, id))
            })
            .unzip();
        for item in &mut self.items {
            item.held = 0;
        }
        for (index, held) in
            found.into_iter().zip(tree.bytes_held_by_links(&picked))
        {
            self.items[index].held = held;
        }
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
    use disktree_core::tree::{Draft, NodeKind};
    use std::num::NonZeroU64;
    use std::path::PathBuf;
    use std::sync::Arc;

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
            held: 0,
            is_dir: false,
            hidden: false,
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

    /// Two directories with one file between them, charged to the first, and
    /// a byte each of their own. They are on disk too, where the plan looks
    /// before it lets a mark go.
    fn linked(first: &str, second: &str) -> (tempfile::TempDir, Tree) {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let mut root = Draft::directory("root");
        for name in [first, second] {
            std::fs::create_dir(temp.path().join(name)).expect("mkdir");
            let mut directory = Draft::directory(name);
            directory.children.push(Draft {
                inode: NonZeroU64::new(7).map(|number| (1, number)),
                ..file("shared.bin", 300)
            });
            directory.children.push(file("own.bin", 1));
            root.children.push(directory);
        }
        (temp, Tree::from_draft_deduped(&root, Metric::Bytes))
    }

    /// What each of `names` gives back when they are marked together.
    fn frees(root_path: &Path, tree: &Tree, names: &[&str]) -> Vec<u64> {
        let mut marks = Marks::default();
        for name in names {
            marks.toggle(Target {
                path: root_path.join(name),
                ..target("", 0)
            });
        }
        marks.refresh(root_path, tree.root(), Metric::Bytes, NATIVE);
        marks.settle_links(root_path, tree, NATIVE);
        marks.items().iter().map(Target::frees).collect()
    }

    #[test]
    fn a_shared_file_comes_back_with_the_last_of_its_marks() {
        let (temp, tree) = linked("store", "project");
        assert_eq!(frees(temp.path(), &tree, &["store"]), [1]);
        assert_eq!(frees(temp.path(), &tree, &["project"]), [1]);
        assert_eq!(frees(temp.path(), &tree, &["project", "store"]), [1, 301]);
    }

    #[test]
    fn a_mark_the_plan_refuses_holds_what_it_shares() {
        // A name with U+FFFD may stand for another one, so it is not removed.
        let refused = "project\u{fffd}";
        let (temp, tree) = linked("store", refused);
        assert_eq!(frees(temp.path(), &tree, &["store", refused]), [1, 1]);
    }

    #[test]
    fn a_mark_hidden_from_view_still_goes() {
        let (temp, tree) = linked("store", ".project");
        let shown = Tree::from_arena(
            Arc::clone(tree.arena()),
            false,
            false,
            true,
            Metric::Bytes,
        );
        assert_eq!(
            frees(temp.path(), &shown, &["store", ".project"]),
            [301, 0]
        );
        assert_eq!(frees(temp.path(), &shown, &["store"]), [1]);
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
