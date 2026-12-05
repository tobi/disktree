//! What a directory *is*, and whether its space can be had back.
//!
//! Colour in the treemap means a kind of data, and a hatch means reclaimable
//! space, so the two questions a cleanup tool exists to answer — "what is it"
//! and "can I delete it" — can be read off a tile at a glance.
//!
//! Both come from names. A short lookup of well-known directory names covers
//! most of a home directory; anything unmatched takes its parent's kind, and a
//! top-level directory with an unknown name takes the kind of its largest
//! recognisable child (`~/world` is mostly `.git`, so it is git). Reclaimable
//! space is the same idea, plus a sibling check where a name alone is too
//! common to trust: `target` is only a build directory beside a `Cargo.toml`.
//!
//! Classifications are computed once per directory (1 byte/dir in [`Tree`]) in
//! a single top-down BFS pass; leaves inherit their parent directory's
//! classification at zero bytes per leaf.

use std::borrow::Cow;

use disktree_scanner::{NodeId, TreeArena};

use crate::tree::{Node, Tree, pack_class, unpack_class};

/// A kind of data, for colour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Category {
    /// Source code and checkouts.
    Code,
    /// Space agents write into: worktrees, sandboxes, experiments.
    AgentScratch,
    /// Compilers, package managers and their installs.
    Toolchain,
    /// Folders a sync client owns.
    Synced,
    /// Version-control object stores.
    Git,
    /// Pictures, music, video, games and models.
    Media,
    /// Documents, downloads and the desktop.
    Documents,
    /// Caches and other regenerable state.
    Cache,
    /// Nothing recognisable.
    #[default]
    Other,
}

impl Category {
    /// The categories the legend lists, in its order.
    pub const LEGEND: [Self; 8] = [
        Self::Code,
        Self::AgentScratch,
        Self::Toolchain,
        Self::Synced,
        Self::Git,
        Self::Media,
        Self::Documents,
        Self::Cache,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Code => "Code",
            Self::AgentScratch => "Agent scratch",
            Self::Toolchain => "Toolchains",
            Self::Synced => "Synced",
            Self::Git => "Git",
            Self::Media => "Media",
            Self::Documents => "Documents",
            Self::Cache => "Cache",
            Self::Other => "Other",
        }
    }

    pub(crate) const fn to_u8(self) -> u8 {
        match self {
            Self::Code => 0,
            Self::AgentScratch => 1,
            Self::Toolchain => 2,
            Self::Synced => 3,
            Self::Git => 4,
            Self::Media => 5,
            Self::Documents => 6,
            Self::Cache => 7,
            Self::Other => 8,
        }
    }

    pub(crate) const fn from_u8(code: u8) -> Self {
        match code {
            0 => Self::Code,
            1 => Self::AgentScratch,
            2 => Self::Toolchain,
            3 => Self::Synced,
            4 => Self::Git,
            5 => Self::Media,
            6 => Self::Documents,
            7 => Self::Cache,
            _ => Self::Other,
        }
    }
}

/// Why a directory's space can be had back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reclaim {
    /// A cache: whatever wrote it will write it again.
    Regenerable,
    /// A sync client's old versions of files.
    SyncHistory,
    /// A package manager's content store.
    PackageStore,
    /// Compiler or bundler output beside its sources.
    BuildOutput,
    /// Installed dependencies beside their manifest.
    Reinstallable,
    /// Container or sandbox image layers.
    SandboxLayers,
    /// Sandbox or VM snapshots.
    Snapshots,
    /// Already deleted, still on disk.
    Trash,
    /// Scratch space meant to be thrown away.
    Temporary,
}

impl Reclaim {
    /// The reason, as the "Worth a look" list says it.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Regenerable => "regenerable",
            Self::SyncHistory => "sync history",
            Self::PackageStore => "package store",
            Self::BuildOutput => "build output",
            Self::Reinstallable => "reinstallable",
            Self::SandboxLayers => "sandbox layers",
            Self::Snapshots => "snapshots",
            Self::Trash => "trash",
            Self::Temporary => "temporary",
        }
    }

    pub(crate) const fn to_u8(self) -> u8 {
        match self {
            Self::Regenerable => 0,
            Self::SyncHistory => 1,
            Self::PackageStore => 2,
            Self::BuildOutput => 3,
            Self::Reinstallable => 4,
            Self::SandboxLayers => 5,
            Self::Snapshots => 6,
            Self::Trash => 7,
            Self::Temporary => 8,
        }
    }

    pub(crate) const fn from_u8(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Regenerable,
            1 => Self::SyncHistory,
            2 => Self::PackageStore,
            3 => Self::BuildOutput,
            4 => Self::Reinstallable,
            5 => Self::SandboxLayers,
            6 => Self::Snapshots,
            7 => Self::Trash,
            8 => Self::Temporary,
            _ => return None,
        })
    }
}

/// Bytes of a name lowercased on the stack.
const LOWERED: usize = 32;

fn lowered<'a>(name: &str, buffer: &'a mut [u8; LOWERED]) -> Cow<'a, str> {
    let Some(bytes) = buffer.get_mut(..name.len()) else {
        return Cow::Owned(name.to_ascii_lowercase());
    };
    bytes.copy_from_slice(name.as_bytes());
    bytes.make_ascii_lowercase();
    Cow::Borrowed(std::str::from_utf8(bytes).unwrap_or_default())
}

/// The kind a directory name announces on its own, if any.
pub fn category_of_name(name: &str) -> Option<Category> {
    let mut buffer = [0; LOWERED];
    let lower = lowered(name, &mut buffer);
    if lower.starts_with("onedrive - ") || lower.starts_with("dropbox (") {
        return Some(Category::Synced);
    }
    let category = match &*lower {
        "src" | "code" | "projects" | "repos" | "dev" | "work"
        | "workspace" | "workspaces" | "github.com" | "gitlab.com"
        | "sites" | "development" => Category::Code,
        ".codex" | ".claude" | ".herdr" | ".pi" | ".cursor" | ".aider"
        | ".gemini" | ".continue" | ".windsurf" | ".microsandbox" | ".omp"
        | ".agents" | ".openai" | "tries" | "worktrees" | "experiments"
        | "scratch" | "playground" => Category::AgentScratch,
        ".cargo" | ".rustup" | ".local" | ".npm" | ".pnpm-store" | "pnpm"
        | ".bun" | ".deno" | "go" | ".gradle" | ".m2" | ".platformio"
        | "mise" | ".mise" | ".pyenv" | ".nvm" | ".gem" | "gem" | ".rbenv"
        | ".espressif" | ".arduino15" | ".config" | ".vscode" | ".zig"
        | ".rye" | ".conda" | "anaconda3" | "miniconda3" | ".opam"
        | ".ghcup" | ".stack" | ".julia" | ".dotnet" | ".android"
        | ".sdkman" | ".volta" | ".yarn" | ".java" | ".nuget" | "xcode"
        | "coresimulator" => Category::Toolchain,
        "sync" | "dropbox" | "nextcloud" | "google drive" | "onedrive"
        | "pclouddrive" | "mega" | ".stversions" | "mobile documents"
        | "cloudstorage" | "iclouddrive" => Category::Synced,
        ".git" => Category::Git,
        "pictures" | "photos" | "music" | "videos" | "movies" | "steam"
        | "steamlibrary" | "steamapps" | "emulation" | "models" | ".ollama"
        | ".lmstudio" | "games" | "wineprefix" => Category::Media,
        "documents" | "desktop" | "downloads" | "books" | "notes"
        | "obsidian" | "public" | "templates" => Category::Documents,
        ".cache"
        | "cache"
        | "caches"
        | ".ccache"
        | ".sccache"
        | "_cacache"
        | "__pycache__"
        | "node_modules"
        | "trash"
        | ".trash"
        | "tmp"
        | ".tmp"
        | "deriveddata"
        | "ios devicesupport"
        | "watchos devicesupport"
        | "temp"
        | "$recycle.bin"
        | "npm-cache"
        | "v3-cache"
        | "inetcache"
        | "d3dscache"
        | "dxcache"
        | "glcache"
        | "crashdumps" => Category::Cache,
        _ => return None,
    };
    Some(category)
}

/// Whether a directory's space can be had back, judged from its name, the
/// kind of the directory holding it, and its siblings' names.
pub fn reclaim_of(
    name: &str,
    parent: Category,
    has_sibling: impl Fn(&str) -> bool,
) -> Option<Reclaim> {
    let mut buffer = [0; LOWERED];
    let lower = lowered(name, &mut buffer);
    let reclaim = match &*lower {
        ".cache"
        | "cache"
        | "caches"
        | ".ccache"
        | ".sccache"
        | "_cacache"
        | "npm-cache"
        | "v3-cache"
        | "inetcache"
        | "d3dscache"
        | "dxcache"
        | "glcache"
        | "ios devicesupport"
        | "watchos devicesupport" => Reclaim::Regenerable,
        ".stversions" => Reclaim::SyncHistory,
        ".pnpm-store" | "pnpm" => Reclaim::PackageStore,
        "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache"
        | ".next" | ".turbo" | ".parcel-cache" | "deriveddata" => {
            Reclaim::BuildOutput
        }
        "logs" if has_sibling("Application Support") => Reclaim::Temporary,
        "target" if has_sibling("Cargo.toml") => Reclaim::BuildOutput,
        "node_modules" if has_sibling("package.json") => Reclaim::Reinstallable,
        "layers" if parent == Category::AgentScratch => Reclaim::SandboxLayers,
        "snapshots" if parent == Category::AgentScratch => Reclaim::Snapshots,
        "trash" | ".trash" | "$recycle.bin" => Reclaim::Trash,
        "tmp" | ".tmp" | "temp" | "crashdumps" => Reclaim::Temporary,
        _ => return None,
    };
    Some(reclaim)
}

/// Assign a category and a reclaim reason to every directory in `tree`.
///
/// Top-down in BFS directory order (`parent < child`): a directory's own name
/// wins, otherwise it inherits from its parent. Because leaves always inherit
/// their parent directory's classification, this touches only directories and
/// never reads leaf blocks unless a directory is named `target`, `node_modules`,
/// `logs`, or checked as a bare git store.
pub fn classify(tree: &mut Tree) {
    let arena = tree.arena();
    let dir_count = arena.dir_count();
    let include_hidden = tree.include_hidden();
    let mut classes = vec![pack_class(Category::Other, None); dir_count];
    if dir_count == 0 {
        tree.set_classes(classes);
        return;
    }

    let root = arena.root();
    // Depth 1 (direct child directories of root): unknown names take their
    // largest recognisable child's category.
    for child_id in arena.child_dirs(root) {
        if !include_hidden && arena.node(child_id).hidden() {
            continue;
        }
        let name = arena.name(child_id);
        let category = category_of_name(name)
            .or_else(|| {
                is_git_store_in_arena(arena, child_id, include_hidden)
                    .then_some(Category::Git)
            })
            .or_else(|| {
                dominant_child_category(arena, child_id, include_hidden)
            })
            .unwrap_or(Category::Other);
        let reclaim = reclaim_of(name, Category::Other, |wanted| {
            arena_has_child_named(arena, root, wanted, include_hidden)
        });
        classes[child_id.dir_index() as usize] = pack_class(category, reclaim);
    }

    // Depth 2+: BFS order guarantees `parent_idx < dir_idx`, so every parent
    // is already classified before any of its children are visited.
    for dir_idx in 1..dir_count as u32 {
        let dir_id = NodeId::dir(dir_idx);
        let (parent_cat, parent_rec) = unpack_class(classes[dir_idx as usize]);
        let mut child_iter = arena.child_dirs(dir_id).peekable();
        if child_iter.peek().is_none() {
            continue;
        }
        for child_id in child_iter {
            if !include_hidden && arena.node(child_id).hidden() {
                continue;
            }
            let name = arena.name(child_id);
            let child_cat = category_of_name(name)
                .or_else(|| {
                    is_git_store_in_arena(arena, child_id, include_hidden)
                        .then_some(Category::Git)
                })
                .unwrap_or(parent_cat);
            let child_rec = parent_rec.or_else(|| {
                reclaim_of(name, parent_cat, |wanted| {
                    arena_has_child_named(arena, dir_id, wanted, include_hidden)
                })
            });
            classes[child_id.dir_index() as usize] =
                pack_class(child_cat, child_rec);
        }
    }

    tree.set_classes(classes);
}

fn arena_has_child_named(
    arena: &TreeArena,
    parent: NodeId,
    wanted: &str,
    include_hidden: bool,
) -> bool {
    for kid in arena.child_dirs(parent) {
        if !include_hidden && arena.node(kid).hidden() {
            continue;
        }
        if arena.name(kid) == wanted {
            return true;
        }
    }
    for (_, an, name) in arena.direct_leaves(parent) {
        if !include_hidden && an.hidden() {
            continue;
        }
        if name == wanted {
            return true;
        }
    }
    false
}

fn dominant_child_category(
    arena: &TreeArena,
    mut dir_id: NodeId,
    include_hidden: bool,
) -> Option<Category> {
    for _ in 0..3 {
        let mut largest_dir = None;
        for child in arena.child_dirs(dir_id) {
            if !include_hidden && arena.node(child).hidden() {
                continue;
            }
            if largest_dir.is_none() {
                largest_dir = Some(child);
            }
            if let Some(cat) =
                category_of_name(arena.name(child)).or_else(|| {
                    is_git_store_in_arena(arena, child, include_hidden)
                        .then_some(Category::Git)
                })
            {
                return Some(cat);
            }
        }
        dir_id = largest_dir?;
    }
    None
}

fn is_git_store_in_arena(
    arena: &TreeArena,
    dir_id: NodeId,
    include_hidden: bool,
) -> bool {
    if !dir_id.is_dir() {
        return false;
    }
    // Check `objects` and `refs` in child dirs first so non-git directories
    // never decode their leaf block for `HEAD`.
    let mut has_objects = false;
    let mut has_refs = false;
    for kid in arena.child_dirs(dir_id) {
        if !include_hidden && arena.node(kid).hidden() {
            continue;
        }
        match arena.name(kid) {
            "objects" => has_objects = true,
            "refs" => has_refs = true,
            _ => {}
        }
        if has_objects && has_refs {
            break;
        }
    }
    if !(has_objects && has_refs) {
        return false;
    }
    arena_has_child_named(arena, dir_id, "HEAD", include_hidden)
}

/// A git object store by its shape, whatever it is called: a bare
/// repository, or a `.git` directory, has `objects`, `refs` and `HEAD`.
pub fn is_git_store(node: Node<'_>) -> bool {
    is_git_store_in_arena(
        node.tree().arena(),
        node.id(),
        node.tree().include_hidden(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Draft, Metric, NodeKind};

    fn file(name: &str, bytes: u64) -> Draft {
        Draft::entry(name, NodeKind::File, bytes)
    }

    fn dir(name: &str, children: Vec<Draft>) -> Draft {
        let mut node = Draft::directory(name);
        node.children = children;
        node
    }

    fn home() -> Tree {
        let home = dir(
            "tobi",
            vec![
                dir(
                    "src",
                    vec![dir(
                        "tries",
                        vec![dir("2026-09-01", vec![file("a", 1)])],
                    )],
                ),
                dir(
                    ".cache",
                    vec![dir("kache", vec![dir("store", vec![file("b", 1)])])],
                ),
                dir(
                    "world",
                    vec![
                        dir(".git", vec![dir("objects", vec![file("c", 9)])]),
                        file("README", 1),
                    ],
                ),
                dir(
                    "rust-thing",
                    vec![
                        file("Cargo.toml", 1),
                        dir("target", vec![file("d", 5)]),
                    ],
                ),
                dir("js-thing", vec![dir("target", vec![file("e", 5)])]),
                dir(
                    ".microsandbox",
                    vec![
                        dir("cache", vec![dir("layers", vec![file("f", 1)])]),
                        dir("snapshots", vec![file("g", 1)]),
                    ],
                ),
                dir("Sync", vec![dir(".stversions", vec![file("h", 1)])]),
                dir("mystery", vec![file("i", 1)]),
                dir(
                    "monorepo",
                    vec![dir(
                        "git",
                        vec![
                            file("HEAD", 1),
                            dir("refs", vec![]),
                            dir("objects", vec![file("pack", 50)]),
                        ],
                    )],
                ),
            ],
        );
        Tree::from_draft(&home, Metric::Bytes)
    }

    fn named<'a>(tree: &'a Tree, path: &[&str]) -> Node<'a> {
        let mut node = tree.root();
        for part in path {
            node = node
                .child_named(part)
                .unwrap_or_else(|| panic!("no {part}"));
        }
        node
    }

    #[test]
    fn a_steam_library_on_another_drive_is_media_not_its_temp_folder() {
        let root = dir(
            "data",
            vec![dir(
                "SteamLibrary",
                vec![dir(
                    "steamapps",
                    vec![
                        dir("temp", vec![file("partial", 1)]),
                        dir("common", vec![file("game.pak", 1_000)]),
                    ],
                )],
            )],
        );
        let tree = Tree::from_draft(&root, Metric::Bytes);
        let library = tree.root().child(0).expect("library");
        assert_eq!(library.category(), Category::Media);
        let common = library
            .child(0)
            .expect("steamapps")
            .child_named("common")
            .expect("common");
        assert_eq!(common.category(), Category::Media);
        assert_eq!(common.reclaim(), None, "installed games are not hatched");
    }

    #[test]
    fn steam_libraries_and_emulation_are_media_not_disposable_caches() {
        for name in ["SteamLibrary", "steamapps", "Emulation"] {
            assert_eq!(category_of_name(name), Some(Category::Media));
            assert_eq!(reclaim_of(name, Category::Other, |_| false), None);
        }
    }

    #[test]
    fn names_announce_their_kind_and_children_inherit_it() {
        let home = home();
        assert_eq!(named(&home, &["src"]).category(), Category::Code);
        assert_eq!(
            named(&home, &["src", "tries"]).category(),
            Category::AgentScratch
        );
        assert_eq!(
            named(&home, &["src", "tries", "2026-09-01"]).category(),
            Category::AgentScratch,
            "an unknown name inherits"
        );
        assert_eq!(
            named(&home, &["src", "tries", "2026-09-01", "a"]).category(),
            Category::AgentScratch,
            "files inherit too"
        );
    }

    #[test]
    fn an_unknown_top_level_directory_takes_its_largest_known_child() {
        let home = home();
        assert_eq!(named(&home, &["world"]).category(), Category::Git);
        assert_eq!(named(&home, &["mystery"]).category(), Category::Other);
        assert_eq!(named(&home, &["monorepo"]).category(), Category::Git);
        assert_eq!(
            named(&home, &["monorepo", "git"]).category(),
            Category::Git
        );
    }

    #[test]
    fn caches_are_reclaimable_all_the_way_down() {
        let home = home();
        assert_eq!(
            named(&home, &[".cache"]).reclaim(),
            Some(Reclaim::Regenerable)
        );
        assert_eq!(
            named(&home, &[".cache", "kache", "store"]).reclaim(),
            Some(Reclaim::Regenerable)
        );
        assert_eq!(
            named(&home, &["Sync", ".stversions"]).reclaim(),
            Some(Reclaim::SyncHistory)
        );
        assert_eq!(named(&home, &["src"]).reclaim(), None);
    }

    #[test]
    fn target_is_build_output_only_beside_a_cargo_manifest() {
        let home = home();
        assert_eq!(
            named(&home, &["rust-thing", "target"]).reclaim(),
            Some(Reclaim::BuildOutput)
        );
        assert_eq!(named(&home, &["js-thing", "target"]).reclaim(), None);
    }

    #[test]
    fn sandbox_layers_and_snapshots_are_reclaimable_only_in_sandbox_state() {
        let home = home();
        assert!(
            named(&home, &[".microsandbox", "cache", "layers"])
                .reclaim()
                .is_some()
        );
        assert_eq!(
            named(&home, &[".microsandbox", "snapshots"]).reclaim(),
            Some(Reclaim::Snapshots)
        );
        assert_eq!(
            reclaim_of("snapshots", Category::Documents, |_| false),
            None
        );
    }

    #[test]
    fn macos_developer_leftovers_are_reclaimable_and_its_risks_are_not() {
        let none = |_: &str| false;
        assert_eq!(
            reclaim_of("DerivedData", Category::Toolchain, none),
            Some(Reclaim::BuildOutput)
        );
        assert_eq!(
            reclaim_of("iOS DeviceSupport", Category::Toolchain, none),
            Some(Reclaim::Regenerable)
        );
        let library = |name: &str| name == "Application Support";
        assert_eq!(
            reclaim_of("Logs", Category::Other, library),
            Some(Reclaim::Temporary)
        );
        assert_eq!(reclaim_of("logs", Category::Code, none), None);
        assert_eq!(reclaim_of("Archives", Category::Toolchain, none), None);
        assert_eq!(reclaim_of("Backup", Category::Other, none), None);
        assert_eq!(
            category_of_name("Mobile Documents"),
            Some(Category::Synced)
        );
        assert_eq!(category_of_name("Developer"), None);
        assert_eq!(category_of_name("Xcode"), Some(Category::Toolchain));
    }

    #[test]
    fn windows_caches_and_sync_folders_are_recognized() {
        let none = |_: &str| false;
        for (name, reclaim) in [
            ("Temp", Reclaim::Temporary),
            ("CrashDumps", Reclaim::Temporary),
            ("npm-cache", Reclaim::Regenerable),
            ("v3-cache", Reclaim::Regenerable),
            ("INetCache", Reclaim::Regenerable),
            ("D3DSCache", Reclaim::Regenerable),
            ("DXCache", Reclaim::Regenerable),
            ("$Recycle.Bin", Reclaim::Trash),
        ] {
            assert_eq!(
                reclaim_of(name, Category::Other, none),
                Some(reclaim),
                "{name}"
            );
            assert_eq!(category_of_name(name), Some(Category::Cache), "{name}");
        }
        for name in [
            "OneDrive - Contoso",
            "OneDrive - Contoso Pharmaceuticals International",
            "Dropbox (Contoso)",
            "iCloudDrive",
        ] {
            assert_eq!(
                category_of_name(name),
                Some(Category::Synced),
                "{name}"
            );
        }
        assert_eq!(category_of_name(".nuget"), Some(Category::Toolchain));
        assert_eq!(category_of_name("OneDriveSetup"), None);
    }

    #[test]
    fn the_legend_lists_every_named_category_once() {
        let mut seen = std::collections::HashSet::new();
        for category in Category::LEGEND {
            assert!(seen.insert(category));
            assert_ne!(category, Category::Other);
            assert!(!category.label().is_empty());
        }
    }
}
