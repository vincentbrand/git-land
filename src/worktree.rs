//! Scratch checkouts — owned by **plan 03**.
//!
//! Agents keep working while their branch is checked, so nothing the tool
//! does may happen in their worktrees. Every check (and every batch
//! assembly, plan 04) gets its own checkout under `<state-dir>/worktrees/`:
//!
//! ```ignore
//! let scratch = Scratch::create(ctx, &commit)?;   // self-contained repository
//! engine::check_commit(ctx, scratch.path(), &commit, &opts)?;
//! scratch.remove()?;                              // also happens on drop
//! ```
//!
//! # Why a repository of its own and not `git worktree add`
//!
//! In a linked worktree `.git` is a file that points at a host path. `act`
//! copies the directory into a container, where that path does not exist,
//! and every `git` command of a job fails with `fatal: not a git
//! repository` (notes/act-findings.md, fixture `git-in-detached-worktree`).
//! A scratch checkout is therefore a complete repository of its own:
//!
//! - its own `.git` directory with all objects (hard links to the user's
//!   object files where the file system allows, so it is cheap) and **no
//!   alternates file**;
//! - HEAD detached at the exact commit, clean tree, no branches, no remote
//!   (nothing in it can be pushed anywhere by accident);
//! - none of the user's hooks and none of the user's repository config;
//!   a local identity (`git-land`) so merges made there can commit;
//! - **not registered anywhere**: `git worktree list`, the refs and the
//!   config of the user's repository are exactly as before.
//!
//! The tool never checks out, stashes or resets in a worktree it did not
//! create, and never moves a branch. The only way anything gets from a
//! scratch checkout into the user's repository is [`export_commit`], which
//! plan 04 uses to publish an integration branch.
//!
//! It is put together here (`git init`, then the object files are linked
//! in) and not with `git clone`: a clone starts out with the user's
//! branches and a remote, which had to be deleted again, copies nothing
//! but branches when the source is shallow, and trips over settings such
//! as `clone.defaultRemoteName`.
//!
//! Every git command in a scratch checkout is bound to it
//! ([`crate::git::Git::scratch`]): the directory lies inside the user's
//! git directory, and git would otherwise fall back to the user's
//! repository when the checkout is being deleted at that moment.
//!
//! Submodules are not filled in: [`unfilled_submodules`] names them, and
//! the verdict engine answers unknown for such a checkout.
//!
//! # Crash cleanup
//!
//! A process that creates scratch checkouts or claims queue entries has an
//! [`Owner`]: a token plus a locked file `<state-dir>/workers/<token>.lock`.
//! The operating system drops the lock when the process dies, whatever the
//! reason, so [`is_alive`] is exact and immune to pid reuse. Scratch
//! directories carry their owner's token in their name
//! (`w-<token>-<n>`); [`cleanup_orphans`] removes those whose owner is
//! dead and never one whose owner is alive. Only directories with that
//! name pattern are ever removed.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::git::{gate, Git, GitError};
use crate::queue::WorkerId;
use crate::state::StateDir;

/// Directory under the state directory with one lock file per live process.
const WORKERS_DIR: &str = "workers";

/// Prefix of every scratch directory name.
const SCRATCH_PREFIX: &str = "w-";

fn workers_dir(state: &StateDir) -> PathBuf {
    state.root().join(WORKERS_DIR)
}

fn lock_file(state: &StateDir, token: &str) -> PathBuf {
    workers_dir(state).join(format!("{token}.lock"))
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Proof that this process is alive, visible to every other `git-land`
/// process of the repository. One per process and state directory; get it
/// with [`Owner::for_process`]. Queue claims and scratch worktrees are
/// tagged with its token.
#[derive(Debug)]
pub struct Owner {
    token: String,
    pid: u32,
    path: PathBuf,
    /// Holds the lock; released by the OS when the process ends.
    _file: File,
}

static OWNERS: Mutex<Option<HashMap<PathBuf, Weak<Owner>>>> = Mutex::new(None);

impl Owner {
    /// The owner of this process for the repository of `ctx`, created on
    /// first use. Keep the `Arc` for as long as claims or scratch worktrees
    /// of this process exist; when the last one is dropped the lock file is
    /// removed and the token counts as dead.
    pub fn for_process(ctx: &Context) -> Result<Arc<Owner>> {
        let state = ctx.state();
        let mut owners = OWNERS.lock().unwrap_or_else(|poison| poison.into_inner());
        let map = owners.get_or_insert_with(HashMap::new);
        if let Some(owner) = map.get(state.root()).and_then(Weak::upgrade) {
            return Ok(owner);
        }
        let owner = Arc::new(Owner::create(&state, ctx.clock.now_millis())?);
        map.insert(state.root().to_path_buf(), Arc::downgrade(&owner));
        Ok(owner)
    }

    fn create(state: &StateDir, millis: i64) -> Result<Owner> {
        state.ensure()?;
        let dir = workers_dir(state);
        std::fs::create_dir_all(&dir).map_err(|err| Error::path("create", &dir, err))?;
        let pid = std::process::id();
        for attempt in 0..1000u32 {
            let token = format!("{pid}-{millis:x}-{attempt}");
            let path = lock_file(state, &token);
            if path.exists() {
                continue;
            }
            // The file appears under its final name only once it is locked
            // (lock a temporary name, then link), so another process never
            // sees a live owner's file unlocked.
            let tmp = dir.join(format!("{token}.tmp"));
            let file = match OpenOptions::new().write(true).create_new(true).open(&tmp) {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(Error::path("create", &tmp, err)),
            };
            let locked = match file.try_lock() {
                Ok(()) => true,
                Err(TryLockError::WouldBlock) => false,
                Err(TryLockError::Error(err)) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(Error::path("lock", &tmp, err));
                }
            };
            let linked = locked && std::fs::hard_link(&tmp, &path).is_ok();
            let _ = std::fs::remove_file(&tmp);
            if linked {
                return Ok(Owner {
                    token,
                    pid,
                    path,
                    _file: file,
                });
            }
        }
        Err(Error::State(format!(
            "cannot create a worker lock file in {}",
            dir.display()
        )))
    }

    /// The liveness token: goes into queue claims and scratch names.
    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// This owner as the worker identity the queue stores with a claim.
    pub fn worker_id(&self) -> WorkerId {
        WorkerId {
            token: self.token.clone(),
            pid: self.pid,
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// True while the process that owns `token` is running (this process
/// included). A token whose lock file is gone, or is no longer locked, is
/// dead. When the answer cannot be determined (the file cannot be opened
/// for another reason) the owner counts as alive: nothing is taken away
/// from a worker on a guess.
pub fn is_alive(state: &StateDir, token: &str) -> bool {
    if !valid_token(token) {
        return false;
    }
    let file = match OpenOptions::new().read(true).open(lock_file(state, token)) {
        Ok(file) => file,
        Err(err) => return err.kind() != std::io::ErrorKind::NotFound,
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => true,
    }
}

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

/// Identity for commits made inside a scratch checkout (plan 04's merges).
const SCRATCH_USER_NAME: &str = "git-land";
const SCRATCH_USER_EMAIL: &str = "git-land@localhost";

/// A self-contained checkout of one commit under `<state-dir>/worktrees/`
/// (see the module documentation). Removed by [`Scratch::remove`] or,
/// failing that, when dropped; a crash leaves it for [`cleanup_orphans`].
#[derive(Debug)]
pub struct Scratch {
    path: PathBuf,
    /// The git directory of the user's repository.
    common_dir: PathBuf,
    removed: bool,
    _owner: Arc<Owner>,
}

impl Scratch {
    /// Create a scratch checkout with HEAD detached at `commit` (a full
    /// SHA; it does not have to be reachable from any branch, it only has
    /// to exist in the repository).
    ///
    /// Reads the user's repository and changes nothing in it: no ref, no
    /// config, no worktree record. Safe to call from several threads and
    /// processes at once. Do not hold [`crate::Context::lock`] around it:
    /// for a large repository it takes a while.
    pub fn create(ctx: &Context, commit: &str) -> Result<Scratch> {
        let owner = Owner::for_process(ctx)?;
        let state = ctx.state();
        state.ensure()?;
        let name = format!(
            "{SCRATCH_PREFIX}{}-{}",
            owner.token(),
            SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let path = state.worktrees_dir().join(name);
        // From here on the directory is cleaned up on every error path.
        let scratch = Scratch {
            path,
            common_dir: ctx.repo.common_dir.clone(),
            removed: false,
            _owner: owner,
        };
        scratch.populate(ctx, commit)?;
        Ok(scratch)
    }

    fn populate(&self, ctx: &Context, commit: &str) -> Result<()> {
        let source = &ctx.repo.common_dir;
        let shared = ctx.shared_git();
        let git = self.git();
        // Older versions of git do not know the question; they only have
        // the one format.
        let format = shared
            .run(["rev-parse", "--show-object-format"])
            .ok()
            .filter(|format| format == "sha256")
            .unwrap_or_else(|| "sha1".to_string());
        std::fs::create_dir_all(&self.path)
            .map_err(|err| Error::path("create", &self.path, err))?;
        // An empty template keeps hooks out.
        git.run([
            "init",
            "--quiet",
            "--template=",
            &format!("--object-format={format}"),
        ])?;
        let git_dir = self.path.join(".git");
        {
            let _pass = gate::enter();
            // Every object of the repository, so the commit is there
            // whether or not a ref leads to it.
            link_objects(&source.join("objects"), &git_dir.join("objects"))?;
            // Where the history of a shallow clone ends.
            let shallow = source.join("shallow");
            if shallow.is_file() {
                std::fs::copy(&shallow, git_dir.join("shallow"))
                    .map_err(|err| Error::path("copy", &shallow, err))?;
            }
        }
        for (key, value) in [
            ("core.hooksPath", "/dev/null"),
            ("core.fsmonitor", "false"),
            ("user.name", SCRATCH_USER_NAME),
            ("user.email", SCRATCH_USER_EMAIL),
            ("commit.gpgsign", "false"),
            ("tag.gpgsign", "false"),
            // Unreferenced objects must stay: the checked commit may be one.
            ("gc.auto", "0"),
            ("advice.detachedHead", "false"),
        ] {
            git.run(["config", "--local", key, value])?;
        }
        if let Some(why) = missing_objects(&shared, commit) {
            return Err(Error::other(why));
        }
        // Detached at the commit: there is no branch and no remote.
        let target = format!("{commit}^{{commit}}");
        // Forced, because a first try may have left half of the files.
        let checkout = || git.run(["checkout", "--quiet", "--force", "--detach", &target, "--"]);
        if let Err(err) = checkout() {
            let GitError::Failed { stderr, .. } = &err else {
                return Err(err.into());
            };
            if !stderr.contains("filter") && !stderr.contains("lfs") {
                return Err(err.into());
            }
            // Git LFS files whose content is not on this machine (`git
            // fetch` does not bring it).
            let remote = &ctx.config.target.remote;
            if !shared.fetch_lfs(remote, commit) || checkout().is_err() {
                return Err(Error::other(format!(
                    "the Git LFS files of {} are not on this machine and could not be fetched from {remote}; run `git lfs fetch {remote} {commit}`",
                    crate::queue::short(commit)
                )));
            }
        }
        // act copies files and leaves empty directories out. Without one
        // loose ref the job's `.git` has no `refs/`, and git says "not a
        // git repository" in every job: `test -z "$(git status
        // --porcelain)"` passes whatever the job changed.
        git.run(["update-ref", "refs/git-land/head", "HEAD"])?;
        // The target branch under the name it has in a clone, so a diff
        // against it works. There is still no remote to push to.
        if let Some(base) = crate::engine::plan::base_sha(ctx) {
            let target = &ctx.config.target;
            git.run([
                "update-ref",
                &format!("refs/remotes/{}/{}", target.remote, target.branch),
                &base,
            ])?;
        }
        Ok(())
    }

    /// The root of the checkout.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// git inside the scratch checkout (its own repository).
    pub fn git(&self) -> Git {
        Git::scratch(&self.path, &self.common_dir)
    }

    /// Delete the checkout, with whatever the check left in it.
    pub fn remove(mut self) -> Result<()> {
        self.removed = true;
        remove_scratch(&self.path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.removed {
            let _ = remove_scratch(&self.path);
        }
    }
}

/// How often the packs are looked at again when `git gc` replaces them
/// while they are being linked.
const PACK_ATTEMPTS: u32 = 25;
/// Between two of them: whoever changes the packs needs time to finish.
const PACK_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);

/// Give the object store `to` every object of the store `from`, and of
/// the stores that one borrows from (`objects/info/alternates`): hard
/// links where the file system allows, else copies.
///
/// Safe while git works in the source: an object that moves from a loose
/// file into a pack meanwhile is found there, because the packs come last;
/// packs that are replaced meanwhile are read again.
fn link_objects(from: &Path, to: &Path) -> Result<()> {
    let mut stores = vec![from.to_path_buf()];
    let mut at = 0;
    while at < stores.len() {
        let store = stores[at].clone();
        at += 1;
        let list = store.join("info").join("alternates");
        let text = match std::fs::read_to_string(&list) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(Error::path("read", &list, err)),
        };
        for line in text
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
        {
            if line.starts_with('"') {
                return Err(Error::other(format!(
                    "{} names a path git had to quote; that is not supported",
                    list.display()
                )));
            }
            let other = store.join(line);
            if other.is_dir() && !stores.contains(&other) {
                stores.push(other);
            }
        }
        link_store(&store, to)?;
    }
    Ok(())
}

fn link_store(from: &Path, to: &Path) -> Result<()> {
    for (name, dir) in list_dir(from)? {
        if name.len() != 2 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let target = to.join(&name);
        std::fs::create_dir_all(&target).map_err(|err| Error::path("create", &target, err))?;
        for (object, path) in list_dir(&dir)? {
            if gate::is_closed() {
                return Err(Error::other("git-land is being stopped"));
            }
            if object.bytes().all(|b| b.is_ascii_hexdigit()) {
                // Gone meanwhile: it is in a pack by now.
                link_file(&path, &target.join(&object))?;
            }
        }
    }
    let packs = to.join("pack");
    std::fs::create_dir_all(&packs).map_err(|err| Error::path("create", &packs, err))?;
    for _ in 0..PACK_ATTEMPTS {
        if link_packs(&from.join("pack"), &packs)? {
            return Ok(());
        }
        std::thread::sleep(PACK_PAUSE);
    }
    Err(Error::other(format!(
        "the packs in {} keep changing; is `git gc` or a fetch running?",
        from.display()
    )))
}

/// One pass over the packs; false when one disappeared in the middle.
fn link_packs(from: &Path, to: &Path) -> Result<bool> {
    let names: Vec<(String, PathBuf)> = list_dir(from)?;
    for (index, path) in &names {
        let Some(base) = index.strip_suffix(".idx") else {
            continue;
        };
        if to.join(index).exists() {
            continue;
        }
        // The index last: with it the pack is in use.
        for extension in ["pack", "rev", "promisor", "mtimes", "idx"] {
            let name = format!("{base}.{extension}");
            let source = path.with_file_name(&name);
            let linked = link_file(&source, &to.join(&name))?;
            if !linked && matches!(extension, "pack" | "idx") {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Link or copy one file; false when it is not there (any more).
fn link_file(from: &Path, to: &Path) -> Result<bool> {
    use std::io::ErrorKind::{AlreadyExists, NotFound};
    match std::fs::hard_link(from, to) {
        Ok(()) => return Ok(true),
        Err(err) if err.kind() == AlreadyExists => return Ok(true),
        Err(err) if err.kind() == NotFound && !from.exists() => return Ok(false),
        // Another file system, or links are not allowed: copy.
        Err(_) => {}
    }
    match std::fs::copy(from, to) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == NotFound && !from.exists() => Ok(false),
        Err(err) => Err(Error::path("copy", from, err)),
    }
}

/// Does the repository leave objects out until they are needed (`git clone
/// --filter=...`)?
pub fn is_partial_clone(git: &Git) -> bool {
    git.run_unchecked([
        "config",
        "--get-regexp",
        r"^(extensions\.partialclone|remote\..*\.promisor)$",
    ])
    .is_ok_and(|output| output.success() && !output.stdout.trim().is_empty())
}

/// What a person does about a partial clone.
pub const PARTIAL_CLONE_HELP: &str = "this is a partial clone (`git clone --filter`): make it complete with `git config --unset-all remote.<remote>.partialclonefilter` and `git fetch --refetch <remote>`";

/// Why `commit` cannot be checked out without asking a remote for files;
/// `None` when everything is here. Only asked of a partial clone.
fn missing_objects(git: &Git, commit: &str) -> Option<String> {
    if !is_partial_clone(git) {
        return None;
    }
    let listed = git
        .run([
            "rev-list",
            "--objects",
            "--no-walk",
            "--missing=print",
            commit,
        ])
        .ok()?;
    let missing = listed.lines().filter(|line| line.starts_with('?')).count();
    (missing > 0).then(|| {
        format!(
            "{missing} files of {} are not on this machine; {PARTIAL_CLONE_HELP}",
            crate::queue::short(commit)
        )
    })
}

/// The submodules a check in `workdir` would miss, by path: those whose
/// directory is empty there, when the commit does something with
/// submodules at all. Scratch checkouts never fill them in.
///
/// GitHub's checkout leaves them empty too unless the workflow asks for
/// them (`submodules: true`, `git submodule update` in a step or a
/// script), so a commit in which no file but `.gitmodules` mentions
/// submodules is judged like any other.
pub fn unfilled_submodules(git: &Git, workdir: &Path) -> Result<Vec<String>> {
    let listed = git.run(["ls-files", "--stage", "-z"])?;
    let empty: Vec<String> = listed
        .split('\0')
        .filter(|line| line.starts_with("160000 "))
        .filter_map(|line| line.split_once('\t'))
        .map(|(_, path)| path.to_string())
        .filter(|path| {
            std::fs::read_dir(workdir.join(path))
                .map_or(true, |mut entries| entries.next().is_none())
        })
        .collect();
    if empty.is_empty() {
        return Ok(empty);
    }
    let mentions = git.run_unchecked([
        "grep",
        "--quiet",
        "--ignore-case",
        "submodule",
        "HEAD",
        "--",
        ":(top)",
        ":(top,exclude).gitmodules",
    ])?;
    // 1: no match. Anything else that is not a match is a doubt.
    Ok(if mentions.code == Some(1) {
        Vec::new()
    } else {
        empty
    })
}

/// Delete one scratch directory. Idempotent.
fn remove_scratch(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(Error::path("remove", path, err)),
    }
}

static EXPORT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Bring `commit`, created inside `scratch` (a merge result), into the
/// user's repository and point `refname` (a full name such as
/// `refs/heads/land/batch-7`) at it.
///
/// Refuses when `refname` already exists, unless `overwrite` is set. Only
/// names below `refs/heads/land/` and `refs/land/` are accepted: this is
/// the one function that writes a ref in the user's repository, and it
/// can never be aimed at an agent's branch or the target branch. git
/// itself refuses to update a branch that is checked out in a worktree.
/// Nothing else in the user's repository changes (no `FETCH_HEAD`, no
/// tags, no config).
pub fn export_commit(
    ctx: &Context,
    scratch: &Scratch,
    commit: &str,
    refname: &str,
    overwrite: bool,
) -> Result<()> {
    if !(refname.starts_with("refs/heads/land/") || refname.starts_with("refs/land/")) {
        return Err(Error::other(format!(
            "refusing to export to `{refname}`: only refs/heads/land/* and refs/land/* are written by git-land"
        )));
    }
    let main = ctx.shared_git();
    if !overwrite && main.rev_parse(refname).is_ok() {
        return Err(Error::other(format!(
            "refusing to overwrite `{refname}`: it already exists"
        )));
    }
    // A named ref on the scratch side, so the fetch does not depend on
    // the commit being advertised.
    let inside = scratch.git();
    let temp = format!(
        "refs/land-export/{}-{}",
        std::process::id(),
        EXPORT_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    inside.run(["update-ref", &temp, &format!("{commit}^{{commit}}")])?;
    let fetched = main.run([
        OsStr::new("fetch"),
        OsStr::new("--quiet"),
        OsStr::new("--no-tags"),
        OsStr::new("--no-write-fetch-head"),
        OsStr::new("--no-recurse-submodules"),
        scratch.path().as_os_str(),
        OsStr::new(&format!("+{temp}:{refname}")),
    ]);
    let _ = inside.run(["update-ref", "-d", &temp]);
    fetched?;
    Ok(())
}

/// The owner token in a scratch directory name `w-<token>-<n>`.
fn token_of(name: &str) -> Option<&str> {
    let rest = name.strip_prefix(SCRATCH_PREFIX)?;
    let (token, seq) = rest.rsplit_once('-')?;
    (valid_token(token) && !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()))
        .then_some(token)
}

/// Tokens of dead processes that left something behind (a scratch
/// checkout or a lock file), each once. [`crate::worker::recover`] uses
/// it to end whatever such a process left running before
/// [`cleanup_orphans`] deletes the directories.
pub fn dead_owners(ctx: &Context) -> Result<Vec<String>> {
    let state = ctx.state();
    let mut tokens = Vec::new();
    if !state.exists() {
        return Ok(tokens);
    }
    for (name, _) in list_dir(&state.worktrees_dir())? {
        if let Some(token) = token_of(&name) {
            tokens.push(token.to_string());
        }
    }
    for (name, _) in list_dir(&workers_dir(&state))? {
        if let Some((token, "lock")) = name.rsplit_once('.') {
            tokens.push(token.to_string());
        }
    }
    tokens.sort();
    tokens.dedup();
    tokens.retain(|token| !is_alive(&state, token));
    Ok(tokens)
}

/// Pids of the live owners of this state directory.
pub fn live_owner_pids(ctx: &Context) -> Result<Vec<u32>> {
    let state = ctx.state();
    let mut pids = Vec::new();
    for (name, _) in list_dir(&workers_dir(&state))? {
        if let Some((token, "lock")) = name.rsplit_once('.') {
            if is_alive(&state, token) {
                pids.extend(pid_of(token));
            }
        }
    }
    Ok(pids)
}

/// The pid an owner token was made for (`<pid>-<millis>-<n>`).
pub fn pid_of(token: &str) -> Option<u32> {
    token.split('-').next()?.parse().ok()
}

/// What [`cleanup_orphans`] removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cleanup {
    /// Scratch checkouts removed.
    pub removed: Vec<PathBuf>,
    /// Leftovers that could not be removed, with the reason. They are
    /// tried again on the next start.
    pub failed: Vec<(PathBuf, String)>,
}

/// Crash cleanup, run at the start of every worker: remove the scratch
/// checkouts and the lock files of dead processes. Scratch checkouts of
/// live processes (this one included) are left alone, as is everything
/// in `<state-dir>/worktrees/` that does not carry the tool's naming.
pub fn cleanup_orphans(ctx: &Context) -> Result<Cleanup> {
    let state = ctx.state();
    let mut cleanup = Cleanup::default();
    if !state.exists() {
        return Ok(cleanup);
    }

    // Directories of dead owners.
    for (name, path) in list_dir(&state.worktrees_dir())? {
        let Some(token) = token_of(&name) else {
            continue;
        };
        if is_alive(&state, token) {
            continue;
        }
        match remove_scratch(&path) {
            Ok(()) => cleanup.removed.push(path),
            Err(err) => cleanup.failed.push((path, err.to_string())),
        }
    }

    // Lock files of dead owners (and temporary names a crash left).
    for (name, path) in list_dir(&workers_dir(&state))? {
        let dead = match name.rsplit_once('.') {
            Some((token, "lock")) => !is_alive(&state, token),
            Some((_, "tmp")) => OpenOptions::new()
                .read(true)
                .open(&path)
                .is_ok_and(|file| file.try_lock().is_ok()),
            _ => false,
        };
        if dead {
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(cleanup)
}

/// Names and paths of the entries of `dir`; empty when it does not exist.
fn list_dir(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(Error::path("read", dir, err)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| Error::path("read", dir, err))?;
        found.push((
            entry.file_name().to_string_lossy().into_owned(),
            entry.path(),
        ));
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_names_carry_the_owner_token() {
        assert_eq!(token_of("w-123-19b5a-0-7"), Some("123-19b5a-0"));
        assert_eq!(token_of("w-123-19b5a-0-"), None);
        assert_eq!(token_of("w-7"), None);
        assert_eq!(token_of("batch-3"), None);
        assert_eq!(token_of("w-a b-1"), None);
        assert_eq!(token_of("w-../x-1"), None);
    }

    #[test]
    fn owner_is_alive_until_dropped_and_tokens_are_unique() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("common dir")).unwrap();
        let state = StateDir::new(tmp.path().join("common dir").join("land"));
        let first = Owner::create(&state, 42).unwrap();
        let second = Owner::create(&state, 42).unwrap();
        assert_ne!(first.token(), second.token());
        assert!(is_alive(&state, first.token()));
        assert!(is_alive(&state, second.token()));
        let token = first.token().to_string();
        drop(first);
        assert!(!is_alive(&state, &token));
        assert!(is_alive(&state, second.token()));
        assert!(!is_alive(&state, "never-existed"));
        assert!(!is_alive(&state, "../lock"));
        assert!(!is_alive(&state, ""));
    }

    #[test]
    fn an_unlocked_lock_file_means_dead() {
        let tmp = tempfile::tempdir().unwrap();
        let state = StateDir::new(tmp.path().join("land"));
        std::fs::create_dir_all(workers_dir(&state)).unwrap();
        // What a killed process leaves: the file, without the lock.
        std::fs::write(lock_file(&state, "999-abc-0"), "").unwrap();
        assert!(!is_alive(&state, "999-abc-0"));
    }
}
