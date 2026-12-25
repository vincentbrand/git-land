//! The `pre-push` hook script and its installation.
//!
//! # Where it goes
//!
//! Into the hooks directory git uses for this repository, but only if that
//! directory belongs to the repository:
//!
//! - `<git-common-dir>/hooks` (the default), or a `core.hooksPath` inside
//!   the common git directory: one install covers every worktree.
//! - a `core.hooksPath` inside the worktree (a committed hooks directory
//!   such as `.githooks`): covers that worktree only; doctor says so.
//! - a `core.hooksPath` anywhere else (a global or shared directory) is
//!   used by other repositories too. [`install`] refuses to write there.
//!
//! # What "installed" means
//!
//! Exactly one thing: the file is byte for byte what this binary writes
//! ([`script`]) and is executable ([`HookState::Current`]). Nothing is
//! inferred from the text of somebody else's hook.
//!
//! # An existing hook
//!
//! A pre-push hook the tool did not write is never overwritten or edited.
//! [`install`] moves it to `pre-push.local` next to it (and refuses if that
//! name is taken) and installs its own script, which runs the gate first
//! and, when the gate allows the push, runs `pre-push.local` with the same
//! arguments and the same input and passes on its exit code. The input is
//! read once into a temporary file, so neither hook can starve the other.
//!
//! If both names are taken and the two files are the same, a hook manager
//! wrote its hook again over ours (husky does on every `npm install`);
//! [`install`] simply puts ours back.
//!
//! husky 9 needs one more thing. Its hook is a shim (`.husky/_/pre-push`)
//! that finds the user's hook (`.husky/pre-push`) by the name it was called
//! under; called as `pre-push.local` it would find nothing and succeed.
//! The script therefore runs that shim under the name `pre-push`.
//!
//! To uninstall: delete `pre-push`; if there is a `pre-push.local`, rename
//! it back to `pre-push`.
//!
//! # What the script does
//!
//! 1. In a repository without `<git-common-dir>/land/state.db` (git-land
//!    was never initialised there) the gate is skipped: the script is
//!    inert, whatever hooks directory it ended up in.
//! 2. Otherwise it runs `git-land hook pre-push "$@"`: the absolute path
//!    recorded at install time, with `git-land` on `PATH` as the fallback.
//!    If neither exists the push is blocked: the gate fails closed.
//! 3. Then `pre-push.local`, if there is an executable one.
//!
//! git calls the hook with no input lines only when nothing is pushed; the
//! gate allows that. Because this script is the first reader of the input,
//! an empty input cannot be an earlier command's leftovers.
//!
//! **The hook is a guard rail, not a lock**: `git push --no-verify` skips
//! it. See `docs/lock-options.md`.

use std::path::{Path, PathBuf};

use crate::context::Context;
use crate::error::{Error, Result};

use super::HookInstall;

/// File name of the hook.
pub const HOOK_NAME: &str = "pre-push";

/// File name an existing hook is kept under; the script runs it after the
/// gate.
pub const LOCAL_HOOK_NAME: &str = "pre-push.local";

/// The line that makes up husky 9's hooks, as a `grep -E` pattern: they
/// source `h` next to them, found through `$0`. 9.0.1 to 9.1.0 write
/// `. "${0%/*}/h"`, 9.1.1 and later `. "$(dirname "$0")/h"`. Any other
/// way to write "source `h`" (no quotes, `source`, arguments, spaces) is
/// accepted: missing one would skip the user's hook without a word.
const HUSKY_SHIM: &str = r#"^[[:space:]]*(\.|source)[[:space:]].*[$].*0.*/h("|[[:space:]]|$)"#;

/// The line that marks a script as written by this tool.
pub const MARKER: &str = "# git-land:pre-push-hook";

/// How to call the gate from a hook you maintain yourself, for example in
/// a hooks directory shared by several repositories. Such a hook is *not*
/// recognised as installed (see the module documentation); the line must
/// run before anything else reads the hook's input.
pub const CHAIN_LINE: &str = r#"git-land hook pre-push "$@" || exit 1"#;

/// What is in the hooks directory right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookState {
    /// No usable pre-push hook: no file, or our script without the
    /// executable bit (git does not run that; see
    /// [`HookStatus::not_executable`]).
    Missing,
    /// Our script, exactly as this build would write it, and executable.
    /// The only state that counts as installed.
    Current,
    /// Our script from another build or another binary path. It still
    /// gates; `git land init` rewrites it.
    Outdated,
    /// No longer reported. A hook that merely mentions the gate command is
    /// [`HookState::Foreign`]. Kept so existing matches compile.
    Chained,
    /// Somebody else's hook. `git land init` keeps it as `pre-push.local`.
    Foreign,
}

/// Who else uses the hooks directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookScope {
    /// Inside the common git directory: this repository, all worktrees.
    Repository,
    /// Inside the worktree (relative `core.hooksPath`): this worktree only.
    Worktree,
    /// Outside the repository: shared with whatever else points there.
    External,
}

/// Where the hook is and what state it is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookStatus {
    /// `<hooks dir>/pre-push`.
    pub path: PathBuf,
    pub state: HookState,
    /// False when the hooks directory belongs to this worktree only.
    pub shared: bool,
    pub scope: HookScope,
    /// True when our script is there but not executable (the state is
    /// then [`HookState::Missing`]).
    pub not_executable: bool,
    /// The kept hook that runs after the gate, if there is one.
    pub local_hook: Option<PathBuf>,
}

impl HookStatus {
    /// True when the gate is installed as this binary installs it.
    pub fn installed(&self) -> bool {
        self.state == HookState::Current
    }
}

/// The hooks directory git uses for this worktree, and who shares it.
pub fn hooks_dir(ctx: &Context) -> Result<(PathBuf, HookScope)> {
    let answer = ctx.git().run(["rev-parse", "--git-path", "hooks"])?;
    if answer.is_empty() {
        return Err(Error::other("git did not say where the hooks directory is"));
    }
    // A relative answer is relative to where git ran: the worktree root.
    let dir = ctx.repo.worktree_root.join(answer);
    // Judge the real location, so a symlink cannot make a shared
    // directory look like the repository's own. The directory may not
    // exist yet; then its nearest existing ancestor decides.
    let real = real_path(&dir);
    let scope = if real.starts_with(&ctx.repo.common_dir) {
        HookScope::Repository
    } else if real.starts_with(&ctx.repo.worktree_root) {
        HookScope::Worktree
    } else {
        HookScope::External
    };
    Ok((dir, scope))
}

/// `path` with its longest existing prefix made canonical.
fn real_path(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(real) = existing.canonicalize() {
            return missing.iter().rev().fold(real, |acc, part| acc.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// `text` as one single-quoted shell word.
fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The binary to record in the script: this executable, if it is the
/// `git-land` binary (and not, say, a test harness linking the library).
fn recorded_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let is_ours = exe.file_stem().is_some_and(|stem| stem == "git-land");
    (is_ours && exe.is_absolute()).then_some(exe)
}

/// The hook script for a binary at `binary` (`None`: look on PATH only).
pub fn script(binary: Option<&Path>) -> String {
    let recorded = binary
        .and_then(Path::to_str)
        .map(sh_quote)
        .unwrap_or_else(|| "''".to_string());
    format!(
        r#"#!/bin/sh
{MARKER} v5
# Written by `git land init`; run it again to update. Do not edit.
#
# Lets a push through only when git-land has recorded it as a handoff
# (a batch branch or a regular-path branch at that exact commit).
# A guard rail, not a lock: `git push --no-verify` skips it.
#
# Does nothing in a repository where git-land was never initialised.
# A hook that was here before is kept as {LOCAL_HOOK_NAME} and runs after
# the gate, with the same arguments and the same input.
# To uninstall: delete this file (and rename {LOCAL_HOOK_NAME} back).

GIT_LAND_BIN={recorded}

blocked() {{
  echo "git-land: push blocked: $1" >&2
  exit 1
}}

gate() {{
  if [ -n "$GIT_LAND_BIN" ] && [ -x "$GIT_LAND_BIN" ]; then
    "$GIT_LAND_BIN" hook pre-push "$@"
  elif command -v git-land >/dev/null 2>&1; then
    git-land hook pre-push "$@"
  else
    echo "git-land: push blocked: the pre-push gate cannot run, git-land was not found" >&2
    echo "  (looked at '$GIT_LAND_BIN' and on PATH). Reinstall git-land, then run 'git land init'." >&2
    return 1
  fi
}}

case "$0" in
  */*) local_hook="${{0%/*}}/{LOCAL_HOOK_NAME}" ;;
  *) local_hook="./{LOCAL_HOOK_NAME}" ;;
esac

common=$(git rev-parse --git-common-dir 2>/dev/null) ||
  blocked "the pre-push gate cannot find the repository it runs in"
managed=no
[ -f "$common/land/state.db" ] && managed=yes

if [ ! -x "$local_hook" ]; then
  # Only the gate reads the input.
  [ "$managed" = yes ] || exit 0
  gate "$@" || exit 1
  exit 0
fi

# Two readers: keep the input, so each gets all of it.
input=$(mktemp "${{TMPDIR:-/tmp}}/git-land-pre-push.XXXXXX") ||
  blocked "the pre-push gate cannot create a temporary file"
trap 'rm -f "$input"' EXIT
trap 'exit 1' HUP INT TERM
cat >"$input" || blocked "the pre-push gate cannot read what git is pushing"

if [ "$managed" = yes ]; then
  gate "$@" <"$input" || exit 1
fi
# husky 9 runs the user's hook that is called like $0, so its shim has to
# see the name it was installed under.
if [ -f "${{local_hook%/*}}/h" ]; then
  if grep -Eq '{HUSKY_SHIM}' "$local_hook" 2>/dev/null; then
    GIT_LAND_SHIM=$local_hook sh -c '. "$GIT_LAND_SHIM"' "${{local_hook%/*}}/{HOOK_NAME}" "$@" <"$input"
    exit $?
  fi
  echo "git-land: warning: $local_hook is next to husky's files but is not a husky hook git-land knows; a pre-push hook in the folder above may not run" >&2
fi
"$local_hook" "$@" <"$input"
exit $?
"#
    )
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// What is at the hook's path, in the detail [`install`] needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Absent,
    Ours { identical: bool, executable: bool },
    Foreign,
}

fn find(path: &Path, expected: &str) -> Result<Found> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // A dangling symlink is still somebody's hook.
            return Ok(if path.symlink_metadata().is_ok() {
                Found::Foreign
            } else {
                Found::Absent
            });
        }
        Err(err) => return Err(Error::path("read", path, err)),
    };
    let text = String::from_utf8_lossy(&bytes);
    Ok(if text.lines().any(|line| line.starts_with(MARKER)) {
        Found::Ours {
            identical: text == expected,
            executable: is_executable(path),
        }
    } else {
        Found::Foreign
    })
}

fn expected_script() -> String {
    script(recorded_binary().as_deref())
}

fn status_with(ctx: &Context, expected: &str) -> Result<(HookStatus, Found)> {
    let (dir, scope) = hooks_dir(ctx)?;
    let path = dir.join(HOOK_NAME);
    let found = find(&path, expected)?;
    let (state, not_executable) = match found {
        Found::Absent => (HookState::Missing, false),
        Found::Ours {
            executable: false, ..
        } => (HookState::Missing, true),
        Found::Ours {
            identical: true, ..
        } => (HookState::Current, false),
        Found::Ours { .. } => (HookState::Outdated, false),
        Found::Foreign => (HookState::Foreign, false),
    };
    let local = dir.join(LOCAL_HOOK_NAME);
    Ok((
        HookStatus {
            path,
            state,
            shared: scope != HookScope::Worktree,
            scope,
            not_executable,
            local_hook: local.symlink_metadata().is_ok().then_some(local),
        },
        found,
    ))
}

/// Look at the hook without changing anything.
pub fn status(ctx: &Context) -> Result<HookStatus> {
    status_with(ctx, &expected_script()).map(|(status, _)| status)
}

fn write_script(path: &Path, content: &str) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| Error::other("the hook path has no directory"))?;
    std::fs::create_dir_all(dir).map_err(|err| Error::path("create", dir, err))?;
    // Written next to the target and renamed over it, so git never sees
    // half a script and two inits at once cannot interleave.
    let temp = dir.join(format!(".{HOOK_NAME}.git-land.{}", std::process::id()));
    std::fs::write(&temp, content).map_err(|err| Error::path("write", &temp, err))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755))
            .map_err(|err| Error::path("make executable", &temp, err))?;
    }
    std::fs::rename(&temp, path).map_err(|err| {
        let _ = std::fs::remove_file(&temp);
        Error::path("install", path, err)
    })
}

/// What [`install`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallAction {
    /// There was no hook; ours was written.
    Written,
    /// Our script was there but from another build, or not executable; it
    /// was rewritten.
    Updated,
    /// Somebody else's hook was moved to `pre-push.local` and ours written.
    ChainedExisting,
    /// Already installed; nothing changed.
    Unchanged,
}

/// The result of [`install`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    /// The hook file.
    pub path: PathBuf,
    pub action: InstallAction,
    /// The kept hook that runs after the gate, if there is one.
    pub local_hook: Option<PathBuf>,
    pub scope: HookScope,
}

impl Installation {
    /// The coarse outcome, for callers of [`crate::handoff::install_hook`].
    pub fn outcome(&self) -> HookInstall {
        match self.action {
            InstallAction::Unchanged => HookInstall::AlreadyInstalled,
            _ => HookInstall::Installed,
        }
    }

    /// One line for `git land init`: what happened, and where.
    pub fn describe(&self) -> String {
        let path = self.path.display();
        let mut text = match self.action {
            InstallAction::Written => format!("pre-push hook installed ({path})"),
            InstallAction::Updated => format!("pre-push hook installed ({path}, updated)"),
            InstallAction::Unchanged => format!("pre-push hook already installed ({path})"),
            InstallAction::ChainedExisting => format!(
                "pre-push hook installed ({path}); the hook that was there is kept as \
                 {LOCAL_HOOK_NAME} and runs after the gate"
            ),
        };
        if self.action != InstallAction::ChainedExisting && self.local_hook.is_some() {
            text.push_str(&format!("; {LOCAL_HOOK_NAME} runs after the gate"));
        }
        if self.scope == HookScope::Worktree {
            text.push_str("; core.hooksPath is relative, so this covers this worktree only");
        }
        text
    }
}

/// Install or update the pre-push hook. See the module documentation for
/// where it goes and what happens with a hook that already exists.
pub fn install(ctx: &Context) -> Result<Installation> {
    let expected = expected_script();
    let (found_status, found) = status_with(ctx, &expected)?;
    let path = found_status.path.clone();
    let done = |action, local_hook| Installation {
        path: path.clone(),
        action,
        local_hook,
        scope: found_status.scope,
    };
    if matches!(
        found,
        Found::Ours {
            identical: true,
            executable: true
        }
    ) {
        return Ok(done(InstallAction::Unchanged, found_status.local_hook));
    }
    if found_status.scope == HookScope::External {
        let own = ctx.repo.common_dir.join("hooks");
        return Err(Error::other(format!(
            "core.hooksPath points outside this repository ({}), a hooks directory other \
             repositories may use too, so nothing was written there and the push gate is NOT \
             active. Either give this repository its own hooks directory (`git config \
             core.hooksPath {}`) and run `git land init` again, or call the gate from the \
             shared hook yourself (`{CHAIN_LINE}`), knowing that it then runs for every \
             repository using that directory and that git land does not count it as installed",
            path.parent().unwrap_or(&path).display(),
            sh_quote(&own.to_string_lossy()),
        )));
    }
    match found {
        Found::Absent => {
            write_script(&path, &expected)?;
            Ok(done(InstallAction::Written, found_status.local_hook))
        }
        Found::Ours { .. } => {
            write_script(&path, &expected)?;
            Ok(done(InstallAction::Updated, found_status.local_hook))
        }
        Found::Foreign => {
            let local = path.with_file_name(LOCAL_HOOK_NAME);
            let same = || {
                std::fs::read(&path)
                    .ok()
                    .zip(std::fs::read(&local).ok())
                    .is_some_and(|(hook, kept)| hook == kept)
            };
            if local.symlink_metadata().is_ok() && !same() {
                return Err(Error::other(format!(
                    "a pre-push hook that git-land did not write exists at {} and {} is \
                     taken as well, so nothing was changed and the push gate is NOT active. \
                     Merge the two into {LOCAL_HOOK_NAME}, remove {HOOK_NAME}, then run \
                     `git land init` again",
                    path.display(),
                    local.display()
                )));
            }
            std::fs::rename(&path, &local).map_err(|err| Error::path("move", &path, err))?;
            if let Err(err) = write_script(&path, &expected) {
                // Put the user's hook back rather than leave none.
                let _ = std::fs::rename(&local, &path);
                return Err(err);
            }
            Ok(done(InstallAction::ChainedExisting, Some(local)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_quotes_the_binary_path() {
        let text = script(Some(Path::new("/opt/my tools/it's here/git-land")));
        assert!(text.starts_with("#!/bin/sh\n# git-land:pre-push-hook v5\n"));
        assert!(
            text.contains("GIT_LAND_BIN='/opt/my tools/it'\\''s here/git-land'\n"),
            "{text}"
        );
        assert!(text.contains("\"$GIT_LAND_BIN\" hook pre-push \"$@\""));
        assert!(text.contains("git-land hook pre-push \"$@\""));
        assert!(text.contains("[ -f \"$common/land/state.db\" ] && managed=yes"));
        assert!(text.contains("local_hook=\"${0%/*}/pre-push.local\""));
        assert!(script(None).contains("GIT_LAND_BIN=''\n"));
    }

    #[cfg(unix)]
    #[test]
    fn what_is_found() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hooks dir").join(HOOK_NAME);
        let expected = script(None);
        assert_eq!(find(&path, &expected).unwrap(), Found::Absent);

        write_script(&path, &expected).unwrap();
        let ours = |identical, executable| Found::Ours {
            identical,
            executable,
        };
        assert_eq!(find(&path, &expected).unwrap(), ours(true, true));
        let other = script(Some(Path::new("/elsewhere/git-land")));
        assert_eq!(find(&path, &other).unwrap(), ours(false, true));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(find(&path, &expected).unwrap(), ours(true, false));

        // Mentioning the gate does not make a hook ours.
        for text in [
            "#!/bin/sh\nexit 0\n".to_string(),
            format!("#!/bin/sh\n{CHAIN_LINE}\n"),
            "#!/bin/sh\necho git-land hook pre-push \"$@\"\n".to_string(),
            "#!/bin/sh\ngit-land hook pre-push \"$@\" || true\n".to_string(),
        ] {
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(find(&path, &expected).unwrap(), Found::Foreign);
        }

        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("gone"), &path).unwrap();
        assert_eq!(find(&path, &expected).unwrap(), Found::Foreign);
    }

    #[test]
    fn real_path_handles_missing_tails() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        assert_eq!(
            real_path(&root.join("a").join("b")),
            root.join("a").join("b")
        );
        assert_eq!(real_path(&root), root);
    }
}
