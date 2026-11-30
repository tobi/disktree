//! What git knows about a checkout, for the selection panel.
//!
//! Before deleting an agent worktree the question is "would anything be
//! lost": uncommitted changes, stashes, commits nobody pushed. That is three
//! cheap git calls, run off the UI thread when a checkout is selected and
//! remembered per path.

use std::path::Path;
use std::process::{Command, Stdio};

/// A checkout's state, as far as losing work is concerned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitState {
    /// Paths `git status --porcelain` lists: changed, staged or untracked.
    /// `None` when asking would run a program the checkout names; see
    /// [`names_its_own_filters`].
    pub changed: Option<usize>,
    pub stashes: usize,
    /// Commits ahead of the upstream; `None` when there is no upstream.
    pub unpushed: Option<usize>,
}

impl GitState {
    /// Nothing would be lost by deleting it.
    pub const fn is_clean(&self) -> bool {
        matches!(self.changed, Some(0))
            && self.stashes == 0
            && matches!(self.unpushed, Some(0))
    }

    /// One short line: `clean, no stash`, `3 changed, 1 stash, 2 unpushed`.
    pub fn summary(&self, language: crate::i18n::Language) -> String {
        let mut parts = Vec::new();
        parts.push(match self.changed {
            Some(0) => language.text("clean").to_string(),
            Some(count) => crate::i18n::format(
                language.text("{0} changed"),
                &[count.to_string()],
            ),
            None => language.text("changes unknown").to_string(),
        });
        parts.push(match self.stashes {
            0 => language.text("no stash").to_string(),
            1 => language.text("1 stash").to_string(),
            count => crate::i18n::format(
                language.text("{0} stashes"),
                &[count.to_string()],
            ),
        });
        match self.unpushed {
            Some(0) => {}
            Some(count) => parts.push(crate::i18n::format(
                language.text("{0} unpushed"),
                &[count.to_string()],
            )),
            None => parts.push(language.text("no upstream").to_string()),
        }
        parts.join(", ")
    }
}

/// Whether `path` is the top of a checkout: it has a `.git` directory, or the
/// `.git` file a worktree gets.
pub fn is_checkout(path: &Path) -> bool {
    std::fs::symlink_metadata(path.join(".git")).is_ok()
}

/// Ask git. `None` when `path` is not a checkout or git is not installed.
pub fn state(path: &Path) -> Option<GitState> {
    if !is_checkout(path) || !git_installed() {
        return None;
    }
    let changed = if names_its_own_filters(path) {
        None
    } else {
        // Submodules are other checkouts with configs of their own.
        let status = run(
            path,
            &["status", "--porcelain=v1", "-z", "--ignore-submodules=all"],
        )?;
        Some(status.split('\0').filter(|line| !line.is_empty()).count())
    };
    // Counted from the reflog, not listed: `stash list` is `git log`, which
    // verifies signatures with the checkout's `gpg.program` when its config
    // sets `log.showSignature`.
    let stashes = run(
        path,
        &["rev-list", "--walk-reflogs", "--count", "refs/stash"],
    )
    .and_then(|count| count.trim().parse().ok())
    .unwrap_or(0);
    let unpushed = run(path, &["rev-list", "--count", "@{upstream}..HEAD"])
        .and_then(|count| count.trim().parse().ok());
    Some(GitState {
        changed,
        stashes,
        unpushed,
    })
}

/// Whether running `git` runs git. On macOS `/usr/bin/git` is there even
/// without the developer tools, as a stub that opens an "install the command
/// line developer tools" dialog, which selecting a checkout must not do.
/// `xcode-select -p` answers without prompting. It names the selected
/// developer directory even after that directory was deleted, so the path
/// must also still be there. Asked once.
fn git_installed() -> bool {
    static INSTALLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INSTALLED.get_or_init(|| {
        if !cfg!(target_os = "macos") {
            return true;
        }
        Command::new("xcode-select")
            .arg("-p")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|output| {
                output.status.success()
                    && Path::new(String::from_utf8_lossy(&output.stdout).trim())
                        .is_dir()
            })
    })
}

/// Whether the checkout's own config defines filter drivers.
///
/// `git status` runs a file's `clean` filter to compare it with the index,
/// and a downloaded repository can name any program as one in `.git/config`
/// and switch it on from its `.gitattributes`. No `-c` can turn off drivers
/// whose names are not known in advance, so a checkout that defines any is
/// not asked for its status at all. Global and system config are disabled
/// by `git()`, so their filters cannot run either. Reading config runs
/// nothing; if it cannot be read, the answer is the cautious one.
fn names_its_own_filters(path: &Path) -> bool {
    let Some(output) = git(
        path,
        &[
            "config",
            "--show-scope",
            "--includes",
            "--get-regexp",
            r"^filter\.",
        ],
    ) else {
        return true;
    };
    match output.status.code() {
        // No filter anywhere.
        Some(1) => false,
        Some(0) => {
            String::from_utf8_lossy(&output.stdout).lines().any(|line| {
                matches!(line.split('\t').next(), Some("local" | "worktree"))
            })
        }
        _ => true,
    }
}

fn run(path: &Path, args: &[&str]) -> Option<String> {
    let output = git(path, args)?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git(path: &Path, args: &[&str]) -> Option<std::process::Output> {
    git_command(path, args).output().ok()
}

fn git_command(path: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    // Command-scope config is inherited independently of global/system files.
    if let Ok(count) = std::env::var("GIT_CONFIG_COUNT")
        && let Ok(count) = count.parse::<usize>()
    {
        for index in 0..count {
            command
                .env_remove(format!("GIT_CONFIG_KEY_{index}"))
                .env_remove(format!("GIT_CONFIG_VALUE_{index}"));
        }
    }
    command
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS");
    // disktree is a GUI program on Windows, with no console to lend: without
    // this, every probe flashes a console window of its own.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        &mut command,
        0x0800_0000, // CREATE_NO_WINDOW
    );
    command
        .arg("-C")
        .arg(path)
        // A checkout's own config can name programs for git to run: an
        // fsmonitor on every `status`, hooks, a pager. Selecting a directory
        // in a disk viewer must not execute anything it contains, and a
        // command-line `-c` outranks the repository's config. (From
        // tobi/disktree#10.) Also a signature verifier, and whatever a
        // partial clone would run to fetch a missing object: nothing here
        // may reach the network either.
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.pager=cat",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "diff.ignoreSubmodules=all",
            "-c",
            "log.showSignature=false",
            "-c",
            "gpg.program=false",
            "-c",
            "gpg.ssh.program=false",
            "-c",
            "gpg.x509.program=false",
            "-c",
            "core.sshCommand=false",
            "-c",
            "protocol.allow=never",
        ]);
    if args.first() == Some(&"diff") {
        // A checkout can name executable external diff and textconv drivers.
        command
            .arg("diff")
            .args(["--no-ext-diff", "--no-textconv"])
            .args(&args[1..]);
    } else {
        command.args(args);
    }
    command
        // Global/system configuration is not part of the checkout's summary,
        // and can define executables without any repository-local setting.
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        // Never prompt, page, fetch lazily or take a lock for index refresh.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        // `protocol.allow=never` above is only the default: a checkout's
        // own `protocol.ext.allow=always` is more specific and wins, and a
        // git older than 2.44 does not know `GIT_NO_LAZY_FETCH`. With this
        // set git asks no configuration at all, only this list, and no
        // transport is called `none`.
        .env("GIT_ALLOW_PROTOCOL", "none")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_git(path: &Path) -> Command {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(path)
            // Fixture setup must not inherit executable user config or -c.
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT");
        command
    }

    fn fixture_git_available() -> bool {
        if !git_installed() {
            return false;
        }
        match fixture_git(&std::env::temp_dir()).arg("--version").output() {
            Ok(output) => {
                assert!(output.status.success(), "git --version succeeds");
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => panic!("git --version failed: {error}"),
        }
    }

    #[cfg(unix)]
    fn shell_quote(path: &Path) -> String {
        let path = path.to_str().expect("temp path is UTF-8");
        format!("'{}'", path.replace('\'', "'\"'\"'"))
    }

    #[cfg(unix)]
    #[test]
    fn inherited_command_scope_config_is_removed() {
        use std::os::unix::fs::PermissionsExt as _;

        const CHILD_ROOT: &str = "DISKTREE_GIT_CONFIG_TEST_ROOT";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = std::path::PathBuf::from(root);
            let checkout = root.join("checkout");
            assert_eq!(std::env::var("GIT_CONFIG_COUNT").as_deref(), Ok("1"));
            let command = git_command(&checkout, &["status", "--porcelain"]);
            for name in [
                "GIT_CONFIG_COUNT",
                "GIT_CONFIG_PARAMETERS",
                "GIT_CONFIG_KEY_0",
                "GIT_CONFIG_VALUE_0",
            ] {
                assert!(
                    command.get_envs().any(|(key, value)| {
                        key == std::ffi::OsStr::new(name) && value.is_none()
                    }),
                    "{name} must be explicitly removed"
                );
            }
            assert!(state(&checkout).is_some(), "inspection succeeds");
            assert!(
                !root.join("inherited config's marker").exists(),
                "the inherited fsmonitor ran"
            );
            return;
        }
        if !fixture_git_available() {
            return; // no git on this machine
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let checkout = dir.path().join("checkout");
        std::fs::create_dir(&checkout).expect("create checkout");
        assert!(
            fixture_git(&checkout)
                .args(["init", "-q"])
                .status()
                .expect("git init")
                .success(),
            "git init succeeds"
        );
        let marker = dir.path().join("inherited config's marker");
        let script = dir.path().join("inherited config's program");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ntouch {}\n", shell_quote(&marker)),
        )
        .expect("write fsmonitor");
        std::fs::set_permissions(
            &script,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        let output =
            Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "git::tests::inherited_command_scope_config_is_removed",
                    "--nocapture",
                ])
                .env(CHILD_ROOT, dir.path())
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "core.fsmonitor")
                .env("GIT_CONFIG_VALUE_0", shell_quote(&script))
                .env("GIT_CONFIG_PARAMETERS", "'alias.fixture=unused'")
                .output()
                .expect("run child test");
        assert!(
            output.status.success(),
            "child test failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
            "the exact child regression must actually run"
        );
        assert!(!marker.exists(), "the inherited fsmonitor ran");
    }

    #[test]
    fn summaries_say_what_would_be_lost() {
        let clean = GitState {
            changed: Some(0),
            unpushed: Some(0),
            ..GitState::default()
        };
        assert!(clean.is_clean());
        assert_eq!(
            clean.summary(crate::i18n::Language::English),
            "clean, no stash"
        );
        let busy = GitState {
            changed: Some(3),
            stashes: 1,
            unpushed: Some(2),
        };
        assert!(!busy.is_clean());
        assert_eq!(
            busy.summary(crate::i18n::Language::English),
            "3 changed, 1 stash, 2 unpushed"
        );
        let local = GitState {
            changed: Some(0),
            ..GitState::default()
        };
        assert_eq!(
            local.summary(crate::i18n::Language::English),
            "clean, no stash, no upstream"
        );
        assert!(!local.is_clean(), "unpushed history could be lost");
        let guarded = GitState {
            unpushed: Some(0),
            ..GitState::default()
        };
        assert_eq!(
            guarded.summary(crate::i18n::Language::English),
            "changes unknown, no stash"
        );
        assert!(!guarded.is_clean(), "unknown is not clean");
    }

    #[test]
    fn reads_a_real_checkout() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(state(dir.path()), None, "not a checkout");
        let git = |args: &[&str]| {
            fixture_git(dir.path())
                .args(args)
                .output()
                .is_ok_and(|output| output.status.success())
        };
        if !fixture_git_available() {
            return; // no git on this machine
        }
        assert!(git(&["init", "-q"]), "git init succeeds");
        std::fs::write(dir.path().join("a.txt"), "hi").expect("write");
        let state = state(dir.path()).expect("a checkout");
        assert_eq!(state.changed, Some(1), "one untracked file");
        assert_eq!(state.stashes, 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_checkout_cannot_make_git_run_its_programs() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("ran");
        let hook = dir.path().join("hook.sh");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\ntouch {}\n", shell_quote(&marker)),
        )
        .expect("write hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        let git = |args: &[&str]| {
            fixture_git(dir.path())
                .args(args)
                .output()
                .is_ok_and(|output| output.status.success())
        };
        if !fixture_git_available() {
            return; // no git on this machine
        }
        assert!(git(&["init", "-q"]), "git init succeeds");
        let hook = hook.to_string_lossy();
        assert!(git(&["config", "core.fsmonitor", &hook]));
        assert!(state(dir.path()).is_some());
        assert!(!marker.exists(), "the checkout's fsmonitor ran");
    }

    /// A partial clone whose promisor remote is a command, allowed by the
    /// checkout's own configuration, and a branch whose commits are
    /// missing: fetching them would run it. Whatever git makes of such a
    /// checkout, the command must not run.
    #[cfg(unix)]
    #[test]
    fn a_checkout_cannot_make_git_fetch_through_its_own_transport() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("ran");
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .is_ok_and(|output| output.status.success())
        };
        if !git_installed() || !git(&["init", "-q"]) {
            return; // no git on this machine
        }
        let url = format!("ext::sh -c 'touch \"{}\"'", marker.display());
        for (key, value) in [
            ("core.repositoryformatversion", "1"),
            ("extensions.partialClone", "origin"),
            ("remote.origin.url", url.as_str()),
            ("remote.origin.promisor", "true"),
            ("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"),
            ("protocol.ext.allow", "always"),
            ("branch.main.remote", "origin"),
            ("branch.main.merge", "refs/heads/main"),
        ] {
            assert!(git(&["config", key, value]), "{key}");
        }
        // Two commits nobody has: the branch, and what it tracks.
        let store = dir.path().join(".git");
        for (name, id) in [
            ("refs/heads/main", "1".repeat(40)),
            ("refs/remotes/origin/main", "2".repeat(40)),
        ] {
            let path = store.join(name);
            std::fs::create_dir_all(path.parent().expect("a parent"))
                .expect("mkdir");
            std::fs::write(path, format!("{id}\n")).expect("write ref");
        }
        std::fs::write(store.join("HEAD"), "ref: refs/heads/main\n")
            .expect("write HEAD");

        let _ = state(dir.path());
        assert!(!marker.exists(), "the checkout's transport ran");
    }

    /// A signed stash and `log.showSignature`: listing stashes the way
    /// `git stash list` does would run the checkout's `gpg.program`.
    #[cfg(unix)]
    #[test]
    fn a_checkout_cannot_make_git_verify_a_signature_with_its_program() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("ran");
        let gpg = dir.path().join("gpg.sh");
        std::fs::write(
            &gpg,
            format!("#!/bin/sh\ntouch {}\nexit 1\n", shell_quote(&marker)),
        )
        .expect("write gpg");
        std::fs::set_permissions(&gpg, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        let git = |args: &[&str], input: Option<&str>| {
            use std::io::Write as _;
            let mut child = fixture_git(dir.path())
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .ok()?;
            let mut stdin = child.stdin.take()?;
            stdin.write_all(input.unwrap_or("").as_bytes()).ok()?;
            drop(stdin);
            let output = child.wait_with_output().ok()?;
            output.status.success().then(|| {
                String::from_utf8_lossy(&output.stdout).trim().to_owned()
            })
        };
        if !fixture_git_available() {
            return; // no git on this machine
        }
        git(&["init", "-q"], None).expect("git init succeeds");
        let tree = git(&["mktree"], None).expect("empty tree");
        let commit = format!(
            "tree {tree}\nauthor t <t@t> 0 +0000\ncommitter t <t@t> 0 +0000\n\
             gpgsig -----BEGIN PGP SIGNATURE-----\n \n \
             -----END PGP SIGNATURE-----\n\nstash\n"
        );
        let id = git(
            &["hash-object", "-t", "commit", "-w", "--stdin"],
            Some(&commit),
        )
        .expect("a signed commit");
        assert!(
            git(&["update-ref", "--create-reflog", "refs/stash", &id], None)
                .is_some()
        );
        let gpg = gpg.to_string_lossy();
        assert!(git(&["config", "log.showSignature", "true"], None).is_some());
        assert!(git(&["config", "gpg.program", &gpg], None).is_some());

        let state = state(dir.path()).expect("a checkout");
        assert!(!marker.exists(), "the checkout's gpg.program ran");
        assert_eq!(state.stashes, 1, "the stash is still counted");
    }

    #[cfg(unix)]
    #[test]
    fn a_checkouts_own_filter_is_never_run() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("ran");
        let filter = dir.path().join("filter.sh");
        // A clean filter reads the file on stdin and writes it back.
        std::fs::write(
            &filter,
            format!("#!/bin/sh\ntouch {}\ncat\n", shell_quote(&marker)),
        )
        .expect("write filter");
        std::fs::set_permissions(
            &filter,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        let git = |args: &[&str]| {
            fixture_git(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .is_ok_and(|output| output.status.success())
        };
        if !fixture_git_available() {
            return; // no git on this machine
        }
        assert!(git(&["init", "-q"]), "git init succeeds");
        std::fs::write(dir.path().join("file.txt"), "x").expect("write");
        std::fs::write(
            dir.path().join(".gitattributes"),
            "*.txt filter=evil\n",
        )
        .expect("write attributes");
        assert!(git(&["add", "."]) && git(&["commit", "-qm", "one"]));
        std::fs::remove_file(&marker).ok();
        let filter = shell_quote(&filter);
        assert!(git(&["config", "filter.evil.clean", &filter]));
        // Same content, new timestamp: git must re-read the file, through
        // the filter, to know whether it changed.
        std::fs::write(dir.path().join("file.txt"), "x").expect("rewrite");

        let state = state(dir.path()).expect("a checkout");
        assert_eq!(state.changed, None, "not asked");
        assert!(!marker.exists(), "the checkout's filter ran");
    }
    #[cfg(unix)]
    #[test]
    fn a_checkout_cannot_run_its_external_diff_command() {
        use std::os::unix::fs::PermissionsExt as _;

        if !fixture_git_available() {
            return; // no git on this machine
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("external diff's marker");
        let external = dir.path().join("external diff's program");
        std::fs::write(
            &external,
            format!("#!/bin/sh\ntouch {}\n", shell_quote(&marker)),
        )
        .expect("write external diff");
        std::fs::set_permissions(
            &external,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        let init = fixture_git(dir.path())
            .args(["init", "-q"])
            .status()
            .expect("git init");
        assert!(init.success(), "git init succeeds");
        let configured = fixture_git(dir.path())
            .args(["config", "diff.external"])
            .arg(shell_quote(&external))
            .status()
            .expect("git config");
        assert!(configured.success(), "external diff is configured");
        let file = dir.path().join("file.txt");
        std::fs::write(&file, "content\n").expect("write");

        let output = git(
            dir.path(),
            &[
                "diff",
                "--no-index",
                "/dev/null",
                file.to_str().expect("temp path is UTF-8"),
            ],
        )
        .expect("git diff ran");
        assert_eq!(output.status.code(), Some(1), "files differ");
        assert!(!marker.exists(), "the checkout's external diff ran");
    }
    #[cfg(unix)]
    #[test]
    fn a_checkout_cannot_run_its_textconv_command() {
        use std::os::unix::fs::PermissionsExt as _;

        if !fixture_git_available() {
            return; // no git on this machine
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("textconv's marker");
        let filter = dir.path().join("textconv's program");
        std::fs::write(
            &filter,
            format!("#!/bin/sh\ntouch {}\ncat\n", shell_quote(&marker)),
        )
        .expect("write textconv");
        std::fs::set_permissions(
            &filter,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        let git_command =
            |args: &[&str]| fixture_git(dir.path()).args(args).status();
        assert!(git_command(&["init", "-q"]).expect("git init").success());
        assert!(
            git_command(&["config", "user.name", "test"])
                .expect("config user")
                .success()
        );
        assert!(
            git_command(&["config", "user.email", "test@example.invalid"])
                .expect("config email")
                .success()
        );
        std::fs::write(dir.path().join(".gitattributes"), "*.txt diff=evil\n")
            .expect("attributes");
        let file = dir.path().join("file.txt");
        std::fs::write(&file, "before\n").expect("write file");
        assert!(git_command(&["add", "."]).expect("git add").success());
        assert!(
            git_command(&["commit", "-qm", "base"])
                .expect("git commit")
                .success()
        );
        assert!(
            git_command(&[
                "config",
                "diff.evil.textconv",
                &shell_quote(&filter),
            ])
            .expect("configure textconv")
            .success()
        );
        std::fs::write(&file, "after\n").expect("modify file");

        let output = git(
            dir.path(),
            &["diff", "--exit-code", "HEAD", "--", "file.txt"],
        )
        .expect("git diff");
        assert!(!marker.exists(), "the checkout's textconv command ran");
        assert_eq!(output.status.code(), Some(1), "files differ");
    }
}
