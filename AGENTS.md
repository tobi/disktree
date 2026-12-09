# disktree — agent guide

A GPUI + gpui-omarchy treemap explorer for disk usage on Omarchy. Read
`README.md` for the product; this file is the working contract.

## What this is

Find what is eating a volume, mark paths for removal, review the list, and
remove it — with the volume's free space live on screen the whole time. Two
phases after choosing a local/SSH source and root: explore (treemap,
breadcrumbs, selection and status) and review (the marked list,
the removal mode, the confirmation). Marking is never destructive.

## Commands

```sh
make build                      # release build
make run                        # build and scan your home directory
make install                    # ~/.local: binary, desktop entry, icon
make install PREFIX=/usr/local  # system-wide (needs root)
make uninstall
make bundle                     # macOS: target/bundle/disktree.app and its zip
make lint                       # rustfmt --check, then clippy --all-targets -D warnings
make test                       # core and window-harness tests
make ci                         # lint, then test
make fmt                        # format in place
```

`make install` is the supported way to put this on a machine: it installs the
release binary, `packaging/disktree.desktop.in` (rendered with the real install
prefix and the crate version) and `assets/disktree.svg`. Keep the desktop
entry's `Categories` to a single main category plus additional ones, or
`desktop-file-validate` complains.

On macOS `make install` installs `target/bundle/disktree.app` into
`~/Applications` instead, built by `cargo xtask bundle` from
`packaging/macos/` (the `Info.plist` template and the icon's SVG). The bundle
identifier there keys every macOS permission grant; do not change it lightly.

On Windows the release also ships a setup program, compiled by Inno Setup 7
from `packaging/windows/disktree.iss` after `cargo build --release`:
`ISCC.exe /DAppVersion=<version> /DArch=x86_64 packaging\windows\disktree.iss`
writes `target\bundle\disktree-<version>-x86_64-windows-setup.exe`. Its
`AppId` is how upgrades and the uninstaller find an existing install; never
change it (`check-setup.ps1` names it too). CI installs the pinned Inno Setup
with `install-inno.ps1`, then compiles the setup on x64 and Arm64 and runs
`check-setup.ps1`, which installs, upgrades and uninstalls it.

`cargo xtask lint` is the gate. It must be green before anything is called
done, and it must not fix anything: a red local run is the same signal CI gives.
On Windows, where there is no make, run `cargo xtask lint`, `cargo xtask test`
and `cargo build --release` directly; CI runs the gate on both systems.

## House rules

* **Strict lints from omatrack's style.** `clippy::all` and `clippy::pedantic`
  are errors, `clippy::nursery` warns, and `-D warnings` promotes the rest. Every
  deliberate exception is listed with its reason in the workspace `Cargo.toml`
  or as an `#[allow(..., reason = "...")]` on the item — never silently.
* **80 columns**, 4-space indent, by `rustfmt.toml`. Only stable rustfmt
  options, because the gate runs on stable; unstable options would be ignored
  with a warning instead of applying.
* **Comments say why.** The code says what. Any non-obvious number, ordering or
  boundary deserves the reason next to it.
* **Tests live beside the promise they make.** `disktree-core` tests size
  accounting, layout and deletion guards against real temporary trees;
  `disktree-app/src/tests.rs` drives the real window harness — draw a frame,
  press keys — so a screen that panics while painting fails a test.
* **Never delete anything outside a marked path.** See `removal.rs`; the guards
  are load-bearing and are covered by tests.

## Invariants

1. **Sizes come from `st_blocks * 512` unless apparent size was asked for.**
   That is the number that comes back when a file is deleted. On macOS the
   directory listing reports it and `st_size` for a whole buffer of entries:
   every fork's allocation, and the data fork's length; see `macos.rs`. On
   Windows it is the allocation the directory listing reports; see
   `windows.rs`. An
   elevated scan of a whole NTFS drive reads it from the master file table
   instead, keeping the walk's rules for hidden entries, links, cloud
   folders and depth; see `mft.rs`. That path counts every stream's
   allocation, alternate data streams included since they go when the file
   goes, so for a file with alternate streams it can exceed the walk's
   number.
2. **Totals are derived, never tracked.** A leaf's `bytes` is the only
   input: `tree::aggregate` computes every directory's `bytes`, `files` and
   `dirs` from its children, and `own_bytes()`/`own_files()` read the direct
   children when asked. Hardlink de-duplication zeroes a duplicate leaf's
   `bytes` while that pass runs; anything that patches a directory's `bytes`
   directly will be overwritten. `Node` is paid for tens of millions of
   times, so `a_node_stays_small` holds its size.
3. **A directory is only built when its own scan *and* every subdirectory task
   has finished.** That is the `+1` sentinel in `PendingDir::pending`. Building
   early silently drops whole subtrees — it has happened once.
4. **Only paths under the scanned root may be removed**, and mount points, the
   root, the home directory, any directory holding it, and symlink targets are
   refused. On Windows so is every directory directly in the profiles folder
   Windows reports (`FOLDERID_UserProfiles`, usually `C:\Users`); what is
   inside a profile stays removable.
5. **Marks are keyed by absolute path**, not tree position, so they survive a
   re-scan; `Marks::refresh` re-reads their sizes and drops what is gone.
6. **The treemap is painted, not composed from elements.** Thousands of
   rectangles belong in one canvas callback; labels are shaped there too so they
   clip to their own tile. The list is composed, because its rows have to be
   individually clickable and hoverable — but it is **virtualized**: opening
   rows makes a list as long as the tree is deep, and `list_view.rs` builds only
   the rows the viewport can show. `Disktree::flat_rows` is the row index, and
   `Disktree::list_rows` builds the rows a frame asks for — once, from one
   index. A frame must never build the whole list.
7. **Mosaic and list are two drawings of one state.** `ViewMode` changes what
   is drawn and nothing else — the same crumbs, the same selection, the same
   marks, the same figures from the same `Node` fields, the same filter
   verdict and the same age bucket. Anything one view shows and the other does
   not is a bug, not a feature. The list nests by opening a row
   (`Disktree::expanded`); the mosaic nests by drawing depth. A click is one
   rule in both: it selects, and a click on what is already selected opens it —
   the mosaic enters the directory, the list opens the row the way its own
   arrow does.
8. **Tile crumbs are absolute.** `treemap::layout` takes the drawn node's
   crumbs and every tile extends them, so a tile resolves from the scanned
   root at any depth. Relative crumbs look right at `~` and silently point
   at other directories after descending — including for marks, and for the
   list's rows. Any code that turns a path into crumbs walks from the scanned
   root, too.
9. **The view transform is the only thing zoom changes.** Layout runs in
   base-space pixels and is cached; `screen = (base - origin) * scale`.
10. **The status bar never claims a saving it cannot measure.** Projections
    come from marked bytes *on the volume the meter measures*, which is the
    scan's own notion of a volume — the mount *source* — so a mark on a disk
    mounted inside the tree, which `-X` and the media exception allow, is
    reported and never added to this volume's free space; see
    `space::attribution`. The final number comes from `statvfs` before and
    after.

10. **Discovery is not a scan.** Local launch scans `$HOME` directly, while
    bare `disktree ssh HOST` and the location dialog list mounts in the
    selected machine's namespace without probing them. Local scans include
    distinct same-filesystem Btrfs subvolumes, but exclude overlapping mount
    views, snapshots, other disks and network mounts; remote scans stop at
    every nested mount. Switching machines clears marks and identity. The Unix
    SSH helper streams records
    and never retains the tree. SSH hosts are Unix, so remote paths
    are POSIX on every client: join, split and compare them through
    `PathStyle`, never `std::path`, which uses `\` on Windows.

11. **A live overview is not an actionable tree.** Keep provisional,
    bounded display summaries separate from `Disktree::tree` and all path,
    mark and removal APIs. Only a complete scan may replace the real tree.
    Counters and sampled paths belong in fixed, monospace progress lanes.

## Where changes belong

| change | where |
| --- | --- |
| parallel scan, arena, Protobuf cache DB, SWR | `crates/disktree-scanner/src/` (`walk.rs`, `tree.rs`, `db.rs`, `session.rs`) |
| bounded-memory streaming walk | `crates/disktree-scanner/src/stream.rs` (wired into `disktree-core/src/remote_walk.rs`) |
| terminal TUI and `--json` / `--ndjson` CLI | `crates/disktree-cli/src/` |
| SSH protocol, discovery and transport | `crates/disktree-core/src/remote.rs` |
| joining, splitting or comparing a scanned path | `crates/disktree-core/src/path_style.rs` |
| arena-to-treemap projection and `ScanHandle` | `crates/disktree-core/src/scan.rs` |
| what a node is, or a derived total | `crates/disktree-core/src/tree.rs` |
| tile geometry, nesting, the merged tail | `crates/disktree-core/src/treemap.rs` |
| anything that deletes, or refuses to | `crates/disktree-core/src/removal.rs` |
| free space and projections | `crates/disktree-core/src/space.rs` |
| what macOS lists and measures in bulk | `crates/disktree-scanner/src/macos.rs` — `unsafe` for `getattrlistbulk` |
| what Windows lists, measures and compares differently | `crates/disktree-scanner/src/windows.rs` — `unsafe` for Win32 |
| reading a whole NTFS drive from its file table | `crates/disktree-scanner/src/mft.rs` |
| a key, a screen transition, a mark | `crates/disktree-app/src/state.rs` |
| spacing, type and size | `crates/disktree-app/src/ui.rs` — tokens only, no `px` in layout |
| the mosaic's painting or labels | `crates/disktree-app/src/treemap_view.rs` |
| the list's rows and their columns | `crates/disktree-app/src/list_view.rs` |
| layout of a screen | `crates/disktree-app/src/views.rs` |
| colours derived from the theme | `crates/disktree-app/src/palette.rs` |

## Verification expectations

* Size accounting, hardlinks, symlinks, hidden entries, depth limits, the
  removal guards and squarified layout are covered by `disktree-core` tests
  against real temporary trees.
* The screens are covered by window-harness tests that draw frames and press
  keys, including one that marks a directory, confirms the removal and checks
  the files are gone while unmarked neighbours are untouched, and ones that
  switch between the mosaic and the list, open and close its rows, step them
  with the arrows, click a row without leaving the directory it is in, mark
  from one, and filter it.
* Rendering was verified by those tests and by running the app against a real
  home directory; it has not been eyeballed in every theme and font size. The
  list is virtualized, and a test asserts that a row far below the window is
  never composed — composing the whole list was what made it lag.
