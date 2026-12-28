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

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// Recognised development cache metadata used to name a finding and flag
/// when it has grown unusually large.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevCacheInfo {
    /// Short ecosystem/tool name (never repeats the [`Reclaim`] reason).
    pub label: &'static str,
    /// Size at or above which this cache is considered especially bloated.
    pub bloat_bytes: u64,
}

fn lowered<'a>(name: &str, buffer: &'a mut [u8; LOWERED]) -> Cow<'a, str> {
    let Some(bytes) = buffer.get_mut(..name.len()) else {
        return Cow::Owned(name.to_ascii_lowercase());
    };
    bytes.copy_from_slice(name.as_bytes());
    bytes.make_ascii_lowercase();
    Cow::Borrowed(std::str::from_utf8(bytes).unwrap_or_default())
}

fn lowered_opt<'a>(
    name: Option<&str>,
    buffer: &'a mut [u8; LOWERED],
) -> Option<Cow<'a, str>> {
    name.map(|n| lowered(n, buffer))
}

/// True when `parent` names a specific tool or runtime rather than a shared
/// cache root such as `~` or `~/Library`.
fn is_tool_parent(parent: &str) -> bool {
    matches!(
        parent,
        ".cargo"
            | ".rustup"
            | ".gradle"
            | ".m2"
            | ".ivy2"
            | ".npm"
            | ".yarn"
            | ".bun"
            | ".deno"
            | ".nvm"
            | ".pyenv"
            | ".rbenv"
            | ".gem"
            | ".bundle"
            | ".composer"
            | ".android"
            | ".nuget"
            | ".cabal"
            | ".opam"
            | ".conda"
            | "anaconda3"
            | "miniconda3"
            | "miniforge3"
            | "mambaforge"
            | ".microsandbox"
            | "coresimulator"
            | "xcode"
            | "go"
            | ".go"
    )
}

/// Shared multi-tool cache roots (`~/.cache`, `~/Library/Caches`, `/var/cache`)
/// whose direct children are individual tool caches worth surfacing separately.
pub fn is_cache_umbrella(name: &str, parent: Option<&str>) -> bool {
    let mut name_buf = [0; LOWERED];
    let lower = lowered(name, &mut name_buf);
    let mut parent_buf = [0; LOWERED];
    let parent_lower = lowered_opt(parent, &mut parent_buf);
    let parent_str = parent_lower.as_deref();
    match &*lower {
        ".cache" | "caches" => !parent_str.is_some_and(is_tool_parent),
        "cache" => matches!(parent_str, Some("var")),
        _ => false,
    }
}

/// The kind a directory name announces on its own, if any.
pub fn category_of_name(name: &str) -> Option<Category> {
    let mut buffer = [0; LOWERED];
    let lower = lowered(name, &mut buffer);
    if lower.starts_with("onedrive - ") || lower.starts_with("dropbox (") {
        return Some(Category::Synced);
    }
    if lower.starts_with("_bazel_") {
        return Some(Category::Cache);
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
        | ".bun" | ".deno" | "go" | ".go" | ".gradle" | ".m2" | ".ivy2"
        | ".platformio" | "mise" | ".mise" | ".pyenv" | ".nvm" | ".gem"
        | "gem" | ".rbenv" | ".espressif" | ".arduino15" | ".config"
        | ".vscode" | ".zig" | ".rye" | ".conda" | "anaconda3"
        | "miniconda3" | "miniforge3" | "mambaforge" | ".opam" | ".ghcup"
        | ".stack" | ".cabal" | ".julia" | ".dotnet" | ".android"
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
        | ".ccls-cache"
        | "_cacache"
        | "_npx"
        | "__pycache__"
        | ".pytest_cache"
        | ".mypy_cache"
        | ".ruff_cache"
        | ".tox"
        | ".nox"
        | ".hypothesis"
        | ".pytype"
        | ".next"
        | ".nuxt"
        | ".svelte-kit"
        | ".astro"
        | ".vite"
        | ".turbo"
        | ".nx"
        | ".angular"
        | ".docusaurus"
        | ".webpack"
        | ".rollup.cache"
        | ".swc"
        | ".esbuild"
        | ".parcel-cache"
        | "node_modules"
        | "bazel-cache"
        | "bazel_cache"
        | ".bazel-cache"
        | ".bazel_cache"
        | "bazel-disk-cache"
        | "bazel-repo-cache"
        | "bazel-repository-cache"
        | "bazelisk"
        | "bazel-out"
        | ".cargo-cache"
        | "go-build"
        | ".coursier"
        | ".pub-cache"
        | ".stack-work"
        | "zig-cache"
        | ".zig-cache"
        | "zig-out"
        | "cmake-build-debug"
        | "cmake-build-release"
        | "cmake-build-relwithdebinfo"
        | "cmake-build-minsizerel"
        | "ms-playwright"
        | "trash"
        | ".trash"
        | "tmp"
        | ".tmp"
        | "deriveddata"
        | "ios devicesupport"
        | "watchos devicesupport"
        | "tvos devicesupport"
        | "visionos devicesupport"
        | "xcode previews"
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

/// Category with parent/grandparent context for nested toolchain caches
/// (e.g. `~/.cargo/registry`, `~/go/pkg/mod`, `~/.m2/repository`).
fn category_of_in(
    name: &str,
    parent: Option<&str>,
    grandparent: Option<&str>,
) -> Option<Category> {
    if let Some(cat) = category_of_name(name) {
        return Some(cat);
    }
    if is_contextual_dev_cache(name, parent, grandparent).is_some() {
        return Some(Category::Cache);
    }
    None
}

/// Reclaim reason for a nested toolchain cache identified by its parent
/// (and optional grandparent) directory names.
fn is_contextual_dev_cache(
    name: &str,
    parent: Option<&str>,
    grandparent: Option<&str>,
) -> Option<Reclaim> {
    let mut name_buf = [0; LOWERED];
    let lower = lowered(name, &mut name_buf);
    let mut parent_buf = [0; LOWERED];
    let parent_lower = lowered_opt(parent, &mut parent_buf);
    let mut gp_buf = [0; LOWERED];
    let gp_lower = lowered_opt(grandparent, &mut gp_buf);

    match (parent_lower.as_deref(), &*lower) {
        // Regenerable toolchain caches (never sibling `bin/`, `toolchains/`,
        // `envs/`, or `avd/`).
        (Some(".cargo"), "registry" | "git")
        | (Some(".rustup"), "downloads" | "tmp")
        | (Some(".gradle"), "daemon" | "wrapper" | "native")
        | (
            Some(".deno"),
            "deps" | "gen" | "npm" | "registries" | "v8_code_cache",
        )
        | (Some(".yarn"), "berry")
        | (Some(".nuget"), "http-cache" | "plugins-cache")
        | (Some(".android"), "build-cache")
        | (Some(".opam"), "download-cache") => Some(Reclaim::Regenerable),
        // Package manager download stores.
        (Some(".m2"), "repository")
        | (
            Some(
                ".conda" | "anaconda3" | "miniconda3" | "miniforge3"
                | "mambaforge",
            ),
            "pkgs",
        )
        | (Some(".nuget"), "packages")
        | (Some(".cabal"), "packages" | "store") => Some(Reclaim::PackageStore),
        // Go module & sumdb caches under ~/go/pkg/.
        (Some("pkg"), "mod")
            if matches!(gp_lower.as_deref(), Some("go" | ".go")) =>
        {
            Some(Reclaim::PackageStore)
        }
        (Some("pkg"), "sumdb")
            if matches!(gp_lower.as_deref(), Some("go" | ".go")) =>
        {
            Some(Reclaim::Regenerable)
        }
        // Bazel disk/repo caches under a bazel directory.
        (Some(p), "repository_cache" | "disk_cache" | "output_base")
            if p.contains("bazel") =>
        {
            Some(Reclaim::Regenerable)
        }
        _ => None,
    }
}

/// Whether a directory's space can be had back, judged from its name, the
/// kind of the directory holding it, and its siblings' names.
pub fn reclaim_of(
    name: &str,
    parent: Category,
    has_sibling: impl Fn(&str) -> bool,
) -> Option<Reclaim> {
    reclaim_of_in(name, None, None, parent, has_sibling)
}

/// Like [`reclaim_of`], with parent and grandparent directory names.
///
/// Lets nested toolchain caches (`~/.cargo/registry`, `~/go/pkg/mod`, etc.) be
/// recognised without false positives on sibling directories such as `bin`.
pub fn reclaim_of_in(
    name: &str,
    parent_name: Option<&str>,
    grandparent_name: Option<&str>,
    parent: Category,
    has_sibling: impl Fn(&str) -> bool,
) -> Option<Reclaim> {
    let mut buffer = [0; LOWERED];
    let lower = lowered(name, &mut buffer);
    if lower.starts_with("_bazel_") {
        return Some(Reclaim::Regenerable);
    }
    if let Some(reason) =
        is_contextual_dev_cache(name, parent_name, grandparent_name)
    {
        return Some(reason);
    }
    let reclaim = match &*lower {
        ".cache"
        | "cache"
        | "caches"
        | ".ccache"
        | ".sccache"
        | ".ccls-cache"
        | "_cacache"
        | "_npx"
        | "npm-cache"
        | "v3-cache"
        | "inetcache"
        | "d3dscache"
        | "dxcache"
        | "glcache"
        | "bazel-cache"
        | "bazel_cache"
        | ".bazel-cache"
        | ".bazel_cache"
        | "bazel-disk-cache"
        | "bazel-repo-cache"
        | "bazel-repository-cache"
        | "bazelisk"
        | ".cargo-cache"
        | "go-build"
        | ".coursier"
        | ".tox"
        | ".nox"
        | ".hypothesis"
        | ".pytype"
        | "ms-playwright"
        | "ios devicesupport"
        | "watchos devicesupport"
        | "tvos devicesupport"
        | "visionos devicesupport"
        | "xcode previews" => Reclaim::Regenerable,
        ".stversions" => Reclaim::SyncHistory,
        ".pnpm-store" | "pnpm" | ".pub-cache" => Reclaim::PackageStore,
        "__pycache__"
        | ".pytest_cache"
        | ".mypy_cache"
        | ".ruff_cache"
        | ".next"
        | ".nuxt"
        | ".svelte-kit"
        | ".astro"
        | ".vite"
        | ".turbo"
        | ".nx"
        | ".angular"
        | ".docusaurus"
        | ".webpack"
        | ".rollup.cache"
        | ".swc"
        | ".esbuild"
        | ".parcel-cache"
        | "bazel-out"
        | "zig-cache"
        | ".zig-cache"
        | "zig-out"
        | "cmake-build-debug"
        | "cmake-build-release"
        | "cmake-build-relwithdebinfo"
        | "cmake-build-minsizerel"
        | ".stack-work"
        | "deriveddata" => Reclaim::BuildOutput,
        "logs" if has_sibling("Application Support") => Reclaim::Temporary,
        "target"
            if has_sibling("Cargo.toml")
                || has_sibling("pom.xml")
                || has_sibling("build.sbt") =>
        {
            Reclaim::BuildOutput
        }
        "build"
            if has_sibling("build.gradle")
                || has_sibling("build.gradle.kts") =>
        {
            Reclaim::BuildOutput
        }
        ".gradle"
            if has_sibling("build.gradle")
                || has_sibling("build.gradle.kts")
                || has_sibling("settings.gradle")
                || has_sibling("settings.gradle.kts") =>
        {
            Reclaim::Regenerable
        }
        "dist-newstyle" if has_sibling("cabal.project") => Reclaim::BuildOutput,
        "_build" if has_sibling("mix.exs") || has_sibling("dune-project") => {
            Reclaim::BuildOutput
        }
        "deps" if has_sibling("mix.exs") => Reclaim::Reinstallable,
        "node_modules" if has_sibling("package.json") => Reclaim::Reinstallable,
        ".venv" | "venv"
            if has_sibling("pyproject.toml")
                || has_sibling("requirements.txt")
                || has_sibling("setup.py") =>
        {
            Reclaim::Reinstallable
        }
        ".terraform" if has_sibling(".terraform.lock.hcl") => {
            Reclaim::Reinstallable
        }
        // Custom GOPATH not named `go`: `pkg/mod` still sits beside `sumdb`.
        "mod" if has_sibling("sumdb") => Reclaim::PackageStore,
        "layers" if parent == Category::AgentScratch => Reclaim::SandboxLayers,
        "snapshots" if parent == Category::AgentScratch => Reclaim::Snapshots,
        "trash" | ".trash" | "$recycle.bin" => Reclaim::Trash,
        "tmp" | ".tmp" | "temp" | "crashdumps" => Reclaim::Temporary,
        _ => return None,
    };
    Some(reclaim)
}

/// Identify a recognised developer cache and the size above which it is
/// considered especially bloated.
pub fn dev_cache_info(
    name: &str,
    parent: Option<&str>,
    grandparent: Option<&str>,
    reason: Reclaim,
) -> Option<DevCacheInfo> {
    let mut name_buf = [0; LOWERED];
    let lower = lowered(name, &mut name_buf);
    let mut parent_buf = [0; LOWERED];
    let parent_lower = lowered_opt(parent, &mut parent_buf);
    let mut gp_buf = [0; LOWERED];
    let gp_lower = lowered_opt(grandparent, &mut gp_buf);

    let info = |label, bloat_bytes| Some(DevCacheInfo { label, bloat_bytes });

    if lower.starts_with("_bazel_") {
        return info("Bazel", 4 * GIB);
    }

    // Contextual tool caches (including named sub-caches inside ~/.cache or
    // ~/Library/Caches).
    match (parent_lower.as_deref(), &*lower) {
        (Some(".cargo"), "registry") => return info("Cargo registry", 2 * GIB),
        (Some(".cargo"), "git") => return info("Cargo git", GIB),
        (Some(".rustup"), "downloads" | "tmp") => return info("Rustup", GIB),
        (Some(".gradle"), "caches" | "daemon" | "wrapper" | "native") => {
            return info("Gradle", 2 * GIB);
        }
        (Some(".m2"), "repository") => return info("Maven", 2 * GIB),
        (Some("pkg"), "mod" | "sumdb")
            if matches!(gp_lower.as_deref(), Some("go" | ".go")) =>
        {
            return info("Go modules", 2 * GIB);
        }
        (Some(".npm"), "_cacache" | "_npx") => return info("npm", GIB),
        (Some(".yarn"), "cache" | "berry") => return info("Yarn", GIB),
        (Some(".bun" | "install"), "cache")
            if matches!(
                (gp_lower.as_deref(), parent_lower.as_deref()),
                (Some(".bun"), Some("install")) | (_, Some(".bun"))
            ) =>
        {
            return info("Bun", GIB);
        }
        (
            Some(".deno"),
            "deps" | "gen" | "npm" | "registries" | "v8_code_cache",
        ) => return info("Deno", GIB),
        (
            Some(
                ".conda" | "anaconda3" | "miniconda3" | "miniforge3"
                | "mambaforge",
            ),
            "pkgs",
        ) => return info("Conda", 2 * GIB),
        (Some(".nuget"), "packages" | "http-cache" | "plugins-cache") => {
            return info("NuGet", 2 * GIB);
        }
        (Some(".android"), "build-cache" | "cache") => {
            return info("Android", 2 * GIB);
        }
        (Some(".cabal"), "packages" | "store") => {
            return info("Cabal", 2 * GIB);
        }
        (Some(".opam"), "download-cache") => return info("OPAM", GIB),
        (Some(p), "repository_cache" | "disk_cache" | "output_base")
            if p.contains("bazel") =>
        {
            return info("Bazel", 4 * GIB);
        }
        // Individual tool caches sitting directly inside ~/.cache or
        // ~/Library/Caches.
        (Some(".cache" | "caches" | "cache"), child) => match child {
            "bazel" | "bazelisk" => return info("Bazel", 4 * GIB),
            "cargo" => return info("Cargo", 2 * GIB),
            "go-build" => return info("Go build", 2 * GIB),
            "uv" => return info("uv", 2 * GIB),
            "pip" | "pip-tools" => return info("pip", GIB),
            "pypoetry" | "poetry" => return info("Poetry", GIB),
            "pdm" => return info("PDM", GIB),
            "npm" | "node-gyp" => return info("npm", GIB),
            "yarn" => return info("Yarn", GIB),
            "pnpm" => return info("pnpm", 2 * GIB),
            "bun" => return info("Bun", GIB),
            "deno" => return info("Deno", GIB),
            "homebrew" => return info("Homebrew", 2 * GIB),
            "ccache" => return info("ccache", 2 * GIB),
            "sccache" => return info("sccache", 2 * GIB),
            "zig" => return info("Zig", 2 * GIB),
            "ms-playwright" | "playwright" => return info("Playwright", GIB),
            "cypress" => return info("Cypress", GIB),
            "puppeteer" => return info("Puppeteer", GIB),
            "electron" => return info("Electron", GIB),
            "huggingface" => return info("Hugging Face", 4 * GIB),
            "torch" => return info("PyTorch", 4 * GIB),
            "nix" => return info("Nix", 2 * GIB),
            "coursier" => return info("Coursier", 2 * GIB),
            "pre-commit" => return info("pre-commit", GIB),
            "mise" => return info("mise", GIB),
            "yay" | "paru" => return info("AUR", 2 * GIB),
            "mesa_shader_cache" | "mesa_shader_cache_db" | "nvidia" => {
                return info("GPU shader", GIB);
            }
            _ => {}
        },
        _ => {}
    }

    match &*lower {
        "bazel-cache"
        | "bazel_cache"
        | ".bazel-cache"
        | ".bazel_cache"
        | "bazel-disk-cache"
        | "bazel-repo-cache"
        | "bazel-repository-cache"
        | "bazelisk"
        | "bazel-out" => info("Bazel", 4 * GIB),
        ".cargo-cache" => info("Cargo", 2 * GIB),
        "go-build" => info("Go build", 2 * GIB),
        "mod" if reason == Reclaim::PackageStore => info("Go modules", 2 * GIB),
        ".gradle" => info("Gradle", 2 * GIB),
        ".coursier" => info("Coursier", 2 * GIB),
        "_cacache" | "npm-cache" | "_npx" => info("npm", GIB),
        ".pnpm-store" | "pnpm" => info("pnpm", 2 * GIB),
        ".ccache" => info("ccache", 2 * GIB),
        ".sccache" => info("sccache", 2 * GIB),
        ".ccls-cache" => info("ccls", GIB),
        "zig-cache" | ".zig-cache" | "zig-out" => info("Zig", 2 * GIB),
        "cmake-build-debug"
        | "cmake-build-release"
        | "cmake-build-relwithdebinfo"
        | "cmake-build-minsizerel" => info("CMake", GIB),
        "deriveddata" => info("Xcode DerivedData", 4 * GIB),
        "ios devicesupport"
        | "watchos devicesupport"
        | "tvos devicesupport"
        | "visionos devicesupport" => info("Apple DeviceSupport", 2 * GIB),
        "xcode previews" => info("Xcode Previews", 2 * GIB),
        "ms-playwright" => info("Playwright", GIB),
        ".pub-cache" => info("Dart Pub", 2 * GIB),
        "v3-cache" => info("NuGet", 2 * GIB),
        ".stack-work" => info("Haskell Stack", GIB),
        "dist-newstyle" => info("Cabal", GIB),
        ".next" => info("Next.js", 512 * MIB),
        ".nuxt" => info("Nuxt", 512 * MIB),
        ".svelte-kit" => info("SvelteKit", 512 * MIB),
        ".turbo" => info("Turborepo", GIB),
        ".nx" => info("Nx", GIB),
        ".vite" | ".parcel-cache" | ".webpack" | ".rollup.cache" => {
            info("Bundler", 512 * MIB)
        }
        ".terraform" => info("Terraform", 512 * MIB),
        ".tox" | ".nox" => info("Python test env", GIB),
        "target" if reason == Reclaim::BuildOutput => info("Build target", GIB),
        "node_modules" if reason == Reclaim::Reinstallable => {
            info("Node", 512 * MIB)
        }
        ".venv" | "venv" if reason == Reclaim::Reinstallable => {
            info("Python venv", 512 * MIB)
        }
        _ => None,
    }
}

/// Assign a category and a reclaim reason to every directory in `tree`.
///
/// Top-down in BFS directory order (`parent < child`): a directory's own name
/// wins, otherwise it inherits from its parent. Because leaves always inherit
/// their parent directory's classification, this touches only directories and
/// never reads leaf blocks unless a directory needs a manifest sibling check
/// or is checked as a bare git store.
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
    let root_name = arena.name(root);
    let root_is_umbrella = is_cache_umbrella(root_name, None);
    let root_cat = category_of_name(root_name).unwrap_or(Category::Other);
    let root_rec = root_is_umbrella.then_some(Reclaim::Regenerable);

    // Depth 1 (direct child directories of root): unknown names take their
    // largest recognisable child's category unless root itself is a cache root.
    for child_id in arena.child_dirs(root) {
        if !include_hidden && arena.node(child_id).hidden() {
            continue;
        }
        let name = arena.name(child_id);
        let reclaim = root_rec.or_else(|| {
            reclaim_of_in(name, Some(root_name), None, root_cat, |wanted| {
                arena_has_child_named(arena, root, wanted, include_hidden)
            })
        });
        let category = category_of_in(name, Some(root_name), None)
            .or_else(|| {
                is_git_store_in_arena(arena, child_id, include_hidden)
                    .then_some(Category::Git)
            })
            .or_else(|| root_is_umbrella.then_some(Category::Cache))
            .or_else(|| {
                dominant_child_category(arena, child_id, include_hidden)
            })
            .unwrap_or(Category::Other);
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
        let parent_name = arena.name(dir_id);
        let grandparent_name =
            arena.node(dir_id).parent.map(|gp_id| arena.name(gp_id));
        for child_id in child_iter {
            if !include_hidden && arena.node(child_id).hidden() {
                continue;
            }
            let name = arena.name(child_id);
            let child_cat =
                category_of_in(name, Some(parent_name), grandparent_name)
                    .or_else(|| {
                        is_git_store_in_arena(arena, child_id, include_hidden)
                            .then_some(Category::Git)
                    })
                    .unwrap_or(parent_cat);
            let child_rec = parent_rec.or_else(|| {
                reclaim_of_in(
                    name,
                    Some(parent_name),
                    grandparent_name,
                    parent_cat,
                    |wanted| {
                        arena_has_child_named(
                            arena,
                            dir_id,
                            wanted,
                            include_hidden,
                        )
                    },
                )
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

    #[test]
    fn developer_caches_are_classified_without_touching_installed_tools() {
        let root = dir(
            "tobi",
            vec![
                dir(
                    ".cargo",
                    vec![
                        dir("registry", vec![file("index.crate", 100)]),
                        dir("git", vec![file("db.pack", 50)]),
                        dir("bin", vec![file("rg", 20)]),
                    ],
                ),
                dir(
                    ".rustup",
                    vec![
                        dir("downloads", vec![file("dl", 10)]),
                        dir("toolchains", vec![file("rustc", 100)]),
                    ],
                ),
                dir(
                    "go",
                    vec![
                        dir(
                            "pkg",
                            vec![
                                dir("mod", vec![file("m", 80)]),
                                dir("sumdb", vec![file("s", 5)]),
                            ],
                        ),
                        dir("bin", vec![file("gopls", 20)]),
                    ],
                ),
                dir(
                    ".gradle",
                    vec![
                        dir("caches", vec![file("g", 90)]),
                        dir("wrapper", vec![file("w", 10)]),
                    ],
                ),
                dir(".m2", vec![dir("repository", vec![file("jar", 70)])]),
                dir(
                    ".deno",
                    vec![
                        dir("deps", vec![file("d", 40)]),
                        dir("bin", vec![file("tool", 10)]),
                    ],
                ),
                dir(
                    "var_tmp",
                    vec![dir("_bazel_tobi", vec![file("execroot", 500)])],
                ),
                dir("bazel-cache", vec![file("cas", 400)]),
                dir(
                    "src",
                    vec![
                        dir("bazel", vec![file("BUILD", 10)]),
                        dir(
                            "py-app",
                            vec![
                                file("pyproject.toml", 1),
                                dir(".venv", vec![file("python", 30)]),
                            ],
                        ),
                    ],
                ),
            ],
        );
        let tree = Tree::from_draft(&root, Metric::Bytes);

        // Cargo: registry & git are regenerable caches; bin is untouched.
        assert_eq!(
            named(&tree, &[".cargo", "registry"]).reclaim(),
            Some(Reclaim::Regenerable)
        );
        assert_eq!(
            named(&tree, &[".cargo", "registry"]).category(),
            Category::Cache
        );
        assert_eq!(
            named(&tree, &[".cargo", "git"]).reclaim(),
            Some(Reclaim::Regenerable)
        );
        assert_eq!(named(&tree, &[".cargo", "bin"]).reclaim(), None);

        // Rustup: downloads is regenerable; toolchains is untouched.
        assert_eq!(
            named(&tree, &[".rustup", "downloads"]).reclaim(),
            Some(Reclaim::Regenerable)
        );
        assert_eq!(named(&tree, &[".rustup", "toolchains"]).reclaim(), None);

        // Go: pkg/mod & pkg/sumdb are reclaimable; bin is untouched.
        assert_eq!(
            named(&tree, &["go", "pkg", "mod"]).reclaim(),
            Some(Reclaim::PackageStore)
        );
        assert_eq!(
            named(&tree, &["go", "pkg", "sumdb"]).reclaim(),
            Some(Reclaim::Regenerable)
        );
        assert_eq!(named(&tree, &["go", "bin"]).reclaim(), None);

        // Gradle, Maven, Deno.
        assert_eq!(
            named(&tree, &[".gradle", "wrapper"]).reclaim(),
            Some(Reclaim::Regenerable)
        );
        assert_eq!(
            named(&tree, &[".m2", "repository"]).reclaim(),
            Some(Reclaim::PackageStore)
        );
        assert_eq!(
            named(&tree, &[".deno", "deps"]).reclaim(),
            Some(Reclaim::Regenerable)
        );
        assert_eq!(named(&tree, &[".deno", "bin"]).reclaim(), None);

        // Bazel: output_user_root & bazel-cache are regenerable; a source
        // checkout named `src/bazel` is NOT.
        assert_eq!(
            named(&tree, &["var_tmp", "_bazel_tobi"]).reclaim(),
            Some(Reclaim::Regenerable)
        );
        assert_eq!(
            named(&tree, &["bazel-cache"]).reclaim(),
            Some(Reclaim::Regenerable)
        );
        assert_eq!(named(&tree, &["src", "bazel"]).reclaim(), None);

        // Python venv beside pyproject.toml.
        assert_eq!(
            named(&tree, &["src", "py-app", ".venv"]).reclaim(),
            Some(Reclaim::Reinstallable)
        );
    }

    #[test]
    fn scanning_dot_cache_directly_marks_its_subcaches_regenerable() {
        let root = dir(
            ".cache",
            vec![
                dir("bazel", vec![file("cas", 100)]),
                dir("uv", vec![file("wheel", 50)]),
            ],
        );
        let tree = Tree::from_draft(&root, Metric::Bytes);
        assert_eq!(
            named(&tree, &["bazel"]).reclaim(),
            Some(Reclaim::Regenerable)
        );
        assert_eq!(named(&tree, &["bazel"]).category(), Category::Cache);
        assert_eq!(named(&tree, &["uv"]).reclaim(), Some(Reclaim::Regenerable));
    }
}
