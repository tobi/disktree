//! "Worth a look": the biggest things in a scan that could plausibly go.
//!
//! Three kinds of finding, each one a directory a person can judge in a
//! second: reclaimable space ([`crate::classify::Reclaim`]), agent worktrees,
//! and experiments nobody has written to in a month. Shared cache roots such
//! as `~/.cache` and `~/Library/Caches` are expanded into their large tool
//! sub-caches so a bloated Bazel or uv cache surfaces by name instead of
//! hiding behind one opaque `.cache` entry. Findings never nest, so their
//! total is space that really exists once.

use crate::classify::{Category, Reclaim, dev_cache_info, is_cache_umbrella};
use crate::tree::Node;

/// Seconds in a day.
const DAY: i64 = 86_400;

/// An experiment or build output untouched this long is worth a look.
pub const STALE_DAYS: i64 = 30;

/// Maximum findings shown by either interface.
pub const INSIGHT_LIMIT: usize = 6;

/// Smaller than this is not worth a line.
const MIN_BYTES: u64 = 64 * 1024 * 1024;

/// Fallback size above which an unrecognised cache is flagged as bloated.
const DEFAULT_BLOAT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Minimum size for share-of-scan (>= 5%) or staleness bloat flags so a
/// small project scan never flags a tiny cache.
const SHARE_BLOAT_MIN_BYTES: u64 = 256 * 1024 * 1024;

/// Why a directory is on the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finding {
    /// Its space can be had back, for this reason.
    Reclaimable {
        reason: Reclaim,
        /// Recognised ecosystem/tool name when known (e.g. `"Bazel"`,
        /// `"Cargo registry"`).
        tool: Option<&'static str>,
        /// True when this cache or build directory is unusually large for its
        /// kind, dominates the scanned tree, or is a large stale build output.
        bloated: bool,
        /// Days since last modification for stale build outputs / reinstallable
        /// dependency directories untouched longer than [`STALE_DAYS`].
        stale_days: Option<i64>,
    },
    /// A directory of agent worktrees: how many, and the oldest one's age.
    Worktrees { count: usize, oldest_days: i64 },
    /// Experiments untouched for [`STALE_DAYS`]: only those are counted.
    StaleExperiments { count: usize },
}

impl Finding {
    /// True when this finding represents an especially bloated cache or
    /// stale build directory.
    pub const fn is_bloated(&self) -> bool {
        matches!(self, Self::Reclaimable { bloated: true, .. })
    }
}

/// One line of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// Where it is, from the scanned root.
    pub crumbs: Vec<usize>,
    /// What clearing it frees. For stale experiments, only the stale ones.
    pub bytes: u64,
    pub finding: Finding,
}

/// The `limit` largest findings beneath `root`, largest first. `now` is Unix
/// seconds, passed in so the answer is testable.
pub fn worth_a_look(root: Node<'_>, now: i64, limit: usize) -> Vec<Candidate> {
    let mut found = Vec::new();
    let mut crumbs = Vec::new();
    let mut names = vec![root.name()];
    let root_bytes = root.bytes();
    for (index, child) in root.children().enumerate() {
        crumbs.push(index);
        visit(child, &mut crumbs, &mut names, root_bytes, now, &mut found);
        crumbs.pop();
    }
    found.retain(|candidate| candidate.bytes >= MIN_BYTES);
    found.sort_by_key(|candidate| std::cmp::Reverse(candidate.bytes));
    found.truncate(limit);
    found
}

fn push_reclaimable(
    node: Node<'_>,
    crumbs: &[usize],
    ancestors: &[&str],
    root_bytes: u64,
    now: i64,
    found: &mut Vec<Candidate>,
) {
    let Some(reason) = node.reclaim() else {
        return;
    };
    let parent_name = ancestors.last().copied();
    let grandparent_name = ancestors
        .len()
        .checked_sub(2)
        .and_then(|idx| ancestors.get(idx).copied());
    let info =
        dev_cache_info(node.name(), parent_name, grandparent_name, reason);
    let stale_days =
        matches!(reason, Reclaim::BuildOutput | Reclaim::Reinstallable)
            .then(|| {
                (node.modified() > 0)
                    .then(|| (now - node.modified()).max(0) / DAY)
                    .filter(|&days| days > STALE_DAYS)
            })
            .flatten();
    let threshold = info.map_or(DEFAULT_BLOAT_BYTES, |i| i.bloat_bytes);
    let huge_absolute = node.bytes() >= threshold;
    let huge_share = root_bytes > 0
        && node.bytes() >= SHARE_BLOAT_MIN_BYTES
        && node.bytes().saturating_mul(20) >= root_bytes;
    let stale_bloat =
        stale_days.is_some() && node.bytes() >= SHARE_BLOAT_MIN_BYTES;
    let bloated = huge_absolute || huge_share || stale_bloat;
    found.push(Candidate {
        crumbs: crumbs.to_vec(),
        bytes: node.bytes(),
        finding: Finding::Reclaimable {
            reason,
            tool: info.map(|i| i.label),
            bloated,
            stale_days,
        },
    });
}

fn visit<'a>(
    node: Node<'a>,
    crumbs: &mut Vec<usize>,
    ancestors: &mut Vec<&'a str>,
    root_bytes: u64,
    now: i64,
    found: &mut Vec<Candidate>,
) {
    // Nothing beneath a small directory can reach `MIN_BYTES` either, so a
    // scan of millions of files looks at a few thousand directories.
    if !node.is_dir() || node.bytes() < MIN_BYTES {
        return;
    }
    let name = node.name();
    let parent_name = ancestors.last().copied();
    // Expand shared multi-tool cache roots (~/.cache, ~/Library/Caches) into
    // their large sub-caches when those children account for at least half
    // the umbrella's size, so a bloated Bazel/uv/Go cache shows up by name.
    if node.reclaim().is_some() && is_cache_umbrella(name, parent_name) {
        let mut sub_bytes = 0_u64;
        let mut sub_dirs = Vec::new();
        for (index, child) in node.child_entries().enumerate() {
            if child.is_dir() && child.bytes() >= MIN_BYTES {
                sub_bytes = sub_bytes.saturating_add(child.bytes());
                sub_dirs.push((index, child.node()));
            }
        }
        if !sub_dirs.is_empty() && sub_bytes.saturating_mul(2) >= node.bytes() {
            ancestors.push(name);
            for (index, child) in sub_dirs {
                crumbs.push(index);
                push_reclaimable(
                    child, crumbs, ancestors, root_bytes, now, found,
                );
                crumbs.pop();
            }
            ancestors.pop();
            return;
        }
    }
    // Topmost only: everything beneath a reclaimable directory goes with it.
    if node.reclaim().is_some() {
        push_reclaimable(node, crumbs, ancestors, root_bytes, now, found);
        return;
    }
    let scratch = node.category() == Category::AgentScratch;
    if scratch && name.eq_ignore_ascii_case("worktrees") {
        let trees: Vec<Node<'_>> = node.child_dirs().collect();
        if !trees.is_empty() {
            let oldest = trees
                .iter()
                .map(|tree| tree.modified())
                .filter(|&time| time > 0)
                .min()
                .unwrap_or(now);
            found.push(Candidate {
                crumbs: crumbs.clone(),
                bytes: node.bytes(),
                finding: Finding::Worktrees {
                    count: trees.len(),
                    oldest_days: (now - oldest).max(0) / DAY,
                },
            });
            return;
        }
    }
    let experiments = scratch
        && (name.eq_ignore_ascii_case("tries")
            || name.eq_ignore_ascii_case("experiments"));
    let mut stale = (0_usize, 0_u64);
    ancestors.push(name);
    for (index, child) in node.child_entries().enumerate() {
        if !child.is_dir() {
            continue;
        }
        let is_stale = experiments
            && child.modified() > 0
            && now - child.modified() > STALE_DAYS * DAY;
        if is_stale {
            stale.0 += 1;
            stale.1 = child.bytes().saturating_add(stale.1);
            continue;
        }
        crumbs.push(index);
        visit(child.node(), crumbs, ancestors, root_bytes, now, found);
        crumbs.pop();
    }
    ancestors.pop();
    if stale.0 > 0 {
        found.push(Candidate {
            crumbs: crumbs.clone(),
            bytes: stale.1,
            finding: Finding::StaleExperiments { count: stale.0 },
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Draft, Metric, NodeKind, Tree};

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    const NOW: i64 = 1_800_000_000;

    fn file(name: &str, bytes: u64, days_old: i64) -> Draft {
        let mut node = Draft::entry(name, NodeKind::File, bytes);
        node.modified = NOW - days_old * DAY;
        node
    }

    fn dir(name: &str, children: Vec<Draft>) -> Draft {
        let mut node = Draft::directory(name);
        node.children = children;
        node
    }

    fn home() -> Tree {
        let root = dir(
            "tobi",
            vec![
                dir(
                    ".cache",
                    vec![dir("kache", vec![file("blob", 5 * GIB, 1)])],
                ),
                dir(
                    ".codex",
                    vec![dir(
                        "worktrees",
                        vec![
                            dir("a1", vec![file("x", 3 * GIB, 41)]),
                            dir("b2", vec![file("y", 2 * GIB, 3)]),
                        ],
                    )],
                ),
                dir(
                    "src",
                    vec![dir(
                        "tries",
                        vec![
                            dir("old", vec![file("z", 4 * GIB, 90)]),
                            dir(
                                "fresh",
                                vec![
                                    file("Cargo.toml", 1, 1),
                                    dir("target", vec![file("o", GIB, 1)]),
                                ],
                            ),
                        ],
                    )],
                ),
                dir("Documents", vec![file("tax.pdf", 9 * GIB, 400)]),
                dir("tiny", vec![dir(".cache", vec![file("t", 1024, 1)])]),
            ],
        );
        Tree::from_draft(&root, Metric::Bytes)
    }

    #[test]
    fn ranks_findings_largest_first_and_skips_the_tiny() {
        let tree = home();
        let found = worth_a_look(tree.root(), NOW, 10);
        let kinds: Vec<&Finding> = found.iter().map(|c| &c.finding).collect();
        assert_eq!(
            kinds,
            vec![
                &Finding::Reclaimable {
                    reason: Reclaim::Regenerable,
                    tool: None,
                    bloated: true,
                    stale_days: None,
                },
                &Finding::Worktrees {
                    count: 2,
                    oldest_days: 41
                },
                &Finding::StaleExperiments { count: 1 },
                &Finding::Reclaimable {
                    reason: Reclaim::BuildOutput,
                    tool: Some("Build target"),
                    bloated: true,
                    stale_days: None,
                },
            ]
        );
        assert_eq!(found[0].bytes, 5 * GIB);
        assert_eq!(found[2].bytes, 4 * GIB, "only the stale experiment counts");
    }

    #[test]
    fn documents_are_never_suggested() {
        let tree = home();
        let found = worth_a_look(tree.root(), NOW, 10);
        assert!(found.iter().all(|c| c.crumbs != vec![3]));
    }

    #[test]
    fn crumbs_address_the_finding_from_the_root() {
        let tree = home();
        let root = tree.root();
        for candidate in worth_a_look(root, NOW, 10) {
            let node = root.resolve(&candidate.crumbs).expect("resolves");
            assert!(node.is_dir());
        }
    }

    #[test]
    fn the_limit_keeps_the_largest() {
        let tree = home();
        let found = worth_a_look(tree.root(), NOW, 2);
        assert_eq!(found.len(), 2);
        assert_eq!(
            found[1].finding,
            Finding::Worktrees {
                count: 2,
                oldest_days: 41
            }
        );
    }

    #[test]
    fn expands_dot_cache_and_flags_bloated_dev_caches() {
        let root = dir(
            "tobi",
            vec![
                dir(
                    ".cache",
                    vec![
                        dir("bazel", vec![file("cas", 24 * GIB, 2)]),
                        dir("uv", vec![file("wheels", 4 * GIB, 2)]),
                        dir("pip", vec![file("http", 120 * MIB, 2)]),
                    ],
                ),
                dir(
                    ".cargo",
                    vec![
                        dir("registry", vec![file("crates", 8 * GIB, 3)]),
                        dir("bin", vec![file("tools", 2 * GIB, 3)]),
                    ],
                ),
                dir(
                    "src",
                    vec![dir(
                        "old-rust",
                        vec![
                            file("Cargo.toml", 1, 90),
                            dir("target", vec![file("debug", 400 * MIB, 60)]),
                        ],
                    )],
                ),
                // Large non-cache payload so 120 MiB pip stays well under 5%.
                dir("Media", vec![file("archive.mkv", 80 * GIB, 10)]),
            ],
        );
        let tree = Tree::from_draft(&root, Metric::Bytes);
        let found = worth_a_look(tree.root(), NOW, 10);
        let names: Vec<String> = found
            .iter()
            .map(|c| {
                tree.resolve_chain(&c.crumbs)
                    .iter()
                    .skip(1)
                    .map(|n| n.name())
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .collect();
        assert_eq!(
            names,
            vec![
                ".cache/bazel",
                ".cargo/registry",
                ".cache/uv",
                "src/old-rust/target",
                ".cache/pip",
            ]
        );
        assert_eq!(
            found[0].finding,
            Finding::Reclaimable {
                reason: Reclaim::Regenerable,
                tool: Some("Bazel"),
                bloated: true,
                stale_days: None,
            }
        );
        assert_eq!(
            found[1].finding,
            Finding::Reclaimable {
                reason: Reclaim::Regenerable,
                tool: Some("Cargo registry"),
                bloated: true,
                stale_days: None,
            }
        );
        assert_eq!(
            found[2].finding,
            Finding::Reclaimable {
                reason: Reclaim::Regenerable,
                tool: Some("uv"),
                bloated: true,
                stale_days: None,
            }
        );
        // Stale Cargo target: 400 MiB is under 1 GiB absolute threshold, but
        // untouched for 60 days so it is still flagged bloated.
        assert_eq!(
            found[3].finding,
            Finding::Reclaimable {
                reason: Reclaim::BuildOutput,
                tool: Some("Build target"),
                bloated: true,
                stale_days: Some(60),
            }
        );
        // Small 120 MiB pip cache is normal, not bloated.
        assert_eq!(
            found[4].finding,
            Finding::Reclaimable {
                reason: Reclaim::Regenerable,
                tool: Some("pip"),
                bloated: false,
                stale_days: None,
            }
        );
    }

    #[test]
    fn falls_back_to_cache_umbrella_when_only_small_entries_live_inside() {
        let mut children = Vec::new();
        for i in 0..20 {
            children.push(dir(
                &format!("app-{i}"),
                vec![file("blob", 20 * MIB, 1)],
            ));
        }
        let root = dir("tobi", vec![dir(".cache", children)]);
        let tree = Tree::from_draft(&root, Metric::Bytes);
        let found = worth_a_look(tree.root(), NOW, 10);
        assert_eq!(found.len(), 1);
        assert_eq!(
            tree.root().resolve(&found[0].crumbs).unwrap().name(),
            ".cache"
        );
        assert_eq!(found[0].bytes, 400 * MIB);
    }
}
