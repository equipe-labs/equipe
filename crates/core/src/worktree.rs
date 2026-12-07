//! Isolated workspaces for agents that edit code.
//!
//! An agent never works in the user's checkout. It gets a fresh git worktree on a
//! new branch, cut from `HEAD`, under equipe's home rather than inside the repo
//! (so `git status` in the user's checkout stays clean). When it finishes, its
//! changes are committed to that branch and the worktree is removed: what remains
//! is one reviewable branch.
//!
//! A member gets one per ticket, kept while the work is in review so it can be
//! reopened, and checked out again from its branch if it comes back later;
//! `equipe try --edit` uses one for a single turn.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

pub type Result<T> = std::result::Result<T, String>;

/// The longest one of equipe's local git commands may take before it is
/// stopped: each takes milliseconds on a healthy machine, and the daemon must
/// never wait on one for good (a full disk, a lock, a prompt nobody sees).
pub const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// A path in the temp folder that no other call in any process gets:
/// `<prefix>-<pid>-<time>-<n><suffix>`. The clock alone isn't enough (macOS
/// gives microseconds): two merges at once once shared a scratch index and
/// one removed it under the other.
pub fn scratch_path(prefix: &str, suffix: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
    std::env::temp_dir().join(format!("{prefix}-{}-{stamp}-{n}{suffix}", std::process::id()))
}
/// A push talks to a server, which may be slow.
const PUSH_TIMEOUT: Duration = Duration::from_secs(180);
/// How long a command past its time has to stop once asked before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(3);

static GIT: OnceLock<PathBuf> = OnceLock::new();

/// Run this git instead of the one on `PATH` — for tests that need a slow or
/// a failing one. Set once per process.
#[doc(hidden)]
pub fn use_git(program: PathBuf) {
    let _ = GIT.set(program);
}

/// A git command for `dir`.
pub(crate) fn git_command(dir: &Path) -> Command {
    let mut command = Command::new(GIT.get().map_or(Path::new("git"), PathBuf::as_path));
    command.arg("-C").arg(dir);
    // Nobody is at the daemon's terminal: a prompt for credentials fails rather than waits.
    command.env("GIT_TERMINAL_PROMPT", "0");
    command
}

/// What `command` printed, once it ends — or an error once `timeout` passes,
/// the command and whatever it started killed. Its standard input is empty.
pub(crate) fn output_within(command: Command, timeout: Duration) -> Result<Output> {
    output_with_input(command, timeout, None)
}

/// [`output_within`], its standard input read from `input` when there is one.
fn output_with_input(mut command: Command, timeout: Duration, input: Option<std::fs::File>) -> Result<Output> {
    let program = command.get_program().to_string_lossy().into_owned();
    // A group of its own, so a timeout stops what it started too (a push's ssh).
    command.stdin(input.map_or_else(Stdio::null, Stdio::from)).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|err| format!("couldn't run {program}: {err}"))?;
    let pid = child.id();
    // Read apart from waiting: the command is done when it exits, not when
    // the last holder of its pipes lets go ([`Captured`]).
    let stdout = Captured::read(child.stdout.take());
    let stderr = Captured::read(child.stderr.take());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait());
    });
    match rx.recv_timeout(timeout) {
        Ok(status) => {
            let status = status.map_err(|err| format!("couldn't run {program}: {err}"))?;
            Ok(Output { status, stdout: stdout.taken(), stderr: stderr.taken() })
        }
        Err(_) => {
            // Asked to stop first: git removes the lock files it holds
            // (`index.lock`) when it is terminated, never when it is killed —
            // a killed `status` left one behind in a squad's folder, and every
            // save after it failed. Killed only if it is still there after a moment.
            crate::group::end(pid, crate::group::Signal::Terminate);
            if rx.recv_timeout(STOP_GRACE).is_err() {
                crate::group::end(pid, crate::group::Signal::Kill);
            }
            let args: Vec<String> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            Err(format!("{program} {} took more than {}s and was stopped", args.join(" "), timeout.as_secs()))
        }
    }
}

/// How long the rest of a command's output may take to arrive once it has
/// exited. Its pipes close then, unless a process it never meant to share
/// them with holds them too: see [`Captured`].
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// One of a command's output pipes, read to its end on a thread of its own.
///
/// The command is done when it exits, not when its pipe reaches its end: a
/// process that outlives it while holding the pipe kept the reader waiting
/// long after git was gone — the ssh master a push leaves behind under
/// `ControlPersist` holds git's standard error for minutes, and any process
/// started while the pipe is open can inherit it. Once the command has
/// exited, what is still to come is waited for [`DRAIN_GRACE`] at most.
struct Captured {
    bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    done: std::sync::mpsc::Receiver<()>,
}

impl Captured {
    fn read(pipe: Option<impl std::io::Read + Send + 'static>) -> Self {
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (tx, done) = std::sync::mpsc::channel();
        if let Some(mut pipe) = pipe {
            let into = bytes.clone();
            std::thread::spawn(move || {
                let mut chunk = [0u8; 8192];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => into.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&chunk[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                let _ = tx.send(());
            });
        }
        // No pipe: dropping `tx` ends it at once.
        Self { bytes, done }
    }

    /// What arrived, once the command has exited: all of it when its pipe
    /// ends within [`DRAIN_GRACE`], what came by then otherwise.
    fn taken(self) -> Vec<u8> {
        let _ = self.done.recv_timeout(DRAIN_GRACE);
        std::mem::take(&mut *self.bytes.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// For what may take long — a merge worked out per ticket, a push — and so
/// must run off the daemon's core loop (`spawn_blocking`): there it would hold
/// up every screen (docs/INCIDENT-2026-10-16-daemon-hang.md). A debug build
/// stops at once when it is called there.
fn off_the_loop(what: &str) {
    debug_assert!(!crate::runtime::on_core_loop(), "{what} runs git and must not run on the core loop: spawn_blocking it");
}

/// Run git in `dir` and return trimmed stdout, or stderr as the error.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    git_within(dir, args, GIT_TIMEOUT)
}

/// Run git in `dir` and return its stdout as it is — on the scratch index
/// `index` when given, its standard input read from the file `input`.
pub(crate) fn git_bytes(dir: &Path, args: &[&str], index: Option<&Path>, input: Option<&Path>) -> Result<Vec<u8>> {
    let mut command = git_command(dir);
    command.args(args);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let input = input.map(|p| std::fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))).transpose()?;
    let out = output_with_input(command, GIT_TIMEOUT, input)?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Run git in `dir` with its stdout written to the file `to` — a blob too
/// big to hold in memory.
pub(crate) fn git_to_file(dir: &Path, args: &[&str], to: &Path) -> Result<()> {
    let file = std::fs::File::create(to).map_err(|e| format!("{}: {e}", to.display()))?;
    let mut command = git_command(dir);
    command.args(args).stdin(Stdio::null()).stdout(file).stderr(Stdio::piped());
    let out = command.output().map_err(|e| format!("couldn't run git: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim())) }
}

fn git_within(dir: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut command = git_command(dir);
    command.args(args);
    let out = output_within(command, timeout)?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(format!("git {} failed: {stderr}", args.join(" ")))
    }
}

/// What a checkout holds, only looked at: its commit, abbreviated, and how
/// many files are changed or untracked. `None` for what git couldn't say —
/// a checkout that is gone, say.
pub fn checkout_facts(path: &Path) -> (Option<String>, Option<u32>) {
    if !path.exists() {
        return (None, None);
    }
    let head = git(path, &["rev-parse", "--short", "HEAD"]).ok().filter(|h| !h.is_empty());
    let dirty = git(path, &["status", "--porcelain", "--untracked-files=all"]).ok().map(|s| s.lines().filter(|l| !l.trim().is_empty()).count() as u32);
    (head, dirty)
}

/// The worktrees git lists for the repository at `dir`, its main checkout
/// first. Nothing when git can't say.
pub fn listed(dir: &Path) -> Vec<PathBuf> {
    off_the_loop("listed");
    git(dir, &["worktree", "list", "--porcelain"]).unwrap_or_default().lines().filter_map(|l| l.strip_prefix("worktree ")).map(PathBuf::from).collect()
}

/// Make the repository at `dir` forget its worktrees whose folders are gone.
pub fn prune(dir: &Path) {
    off_the_loop("prune");
    let _ = git(dir, &["worktree", "prune"]);
}

/// The top of the git repository containing `dir`.
pub fn repo_root(dir: &Path) -> Result<PathBuf> {
    git(dir, &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .map_err(|_| "not inside a git repository — `--edit` works on a branch of one".to_owned())
}

/// The folder under `worktrees/` a repository's worktrees go in: its own name —
/// or, for a squad home (every one of them is called `home`), `<squad>.home`.
fn folder_name(repo: &Path) -> String {
    let name = repo.file_name().map_or_else(|| "repo".into(), |n| n.to_string_lossy().into_owned());
    let squads = repo.parent().and_then(Path::parent).and_then(Path::file_name);
    match repo.parent().and_then(Path::file_name) {
        Some(squad) if name == "home" && squads.is_some_and(|s| s == "squads") => format!("{}.home", squad.to_string_lossy()),
        _ => name,
    }
}

/// Where `repo`'s worktrees are under `home`: one folder each, by its id.
pub fn worktrees_of(repo: &Path, home: &Path) -> PathBuf {
    home.join("worktrees").join(folder_name(repo))
}

/// Why a file couldn't be had from git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blob {
    /// `rev` has no such file (or there is no `rev`).
    Missing,
    /// It is bigger than was asked for at most.
    TooBig(u64),
    Failed(String),
}

/// The bytes of `rel` (from the top of `repo`) as `rev` has it — a ticket's
/// branch, the main branch — when no bigger than `max`. Runs git: off the loop.
pub fn read_blob(repo: &Path, rev: &str, rel: &Path, max: u64) -> std::result::Result<Vec<u8>, Blob> {
    off_the_loop("read_blob");
    let rel = rel.to_string_lossy();
    if rev.is_empty() || rev.starts_with('-') || rev.contains(':') || rel.starts_with('/') || rel.split('/').any(|p| p == "..") {
        return Err(Blob::Missing);
    }
    let object = format!("{rev}:{rel}");
    let size = git(repo, &["cat-file", "-s", &object]).map_err(|_| Blob::Missing)?;
    let size: u64 = size.parse().map_err(|_| Blob::Failed(format!("git gave {size} as its size")))?;
    if size > max {
        return Err(Blob::TooBig(size));
    }
    // Only a file: a folder of that name is no picture.
    if git(repo, &["cat-file", "-t", &object]).map_err(|_| Blob::Missing)? != "blob" {
        return Err(Blob::Missing);
    }
    let mut command = git_command(repo);
    command.args(["cat-file", "blob", &object]);
    let out = output_within(command, GIT_TIMEOUT).map_err(Blob::Failed)?;
    if !out.status.success() {
        return Err(Blob::Failed(String::from_utf8_lossy(&out.stderr).trim().to_owned()));
    }
    Ok(out.stdout)
}

#[derive(Debug, Clone)]
pub struct Sandbox {
    pub repo: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    /// The commit the branch was cut from.
    pub base: String,
}

/// Cut a new branch from `HEAD` — `equipe/<label>-<id>` — and check it out in a
/// worktree under `home`.
pub fn create(repo: &Path, home: &Path, id: &str, label: &str) -> Result<Sandbox> {
    let sandbox = create_sparse(repo, home, id, label, &[])?;
    crate::design::captures::after_checkout(repo, &sandbox.path);
    Ok(sandbox)
}

/// [`create`], checking out only what `only` — sparse-checkout patterns, see
/// [`home_patterns`] — leaves in, when `repo` is a squad home; everything when
/// `only` is empty or `repo` is anything else.
fn create_sparse(repo: &Path, home: &Path, id: &str, label: &str, only: &[String]) -> Result<Sandbox> {
    let base = git(repo, &["rev-parse", "HEAD"])
        .map_err(|_| "the repository has no commits yet — commit something first".to_owned())?;
    let path = home.join("worktrees").join(folder_name(repo)).join(id);
    let branch = format!("equipe/{label}-{id}");
    std::fs::create_dir_all(path.parent().expect("worktree path has a parent"))
        .map_err(|err| format!("couldn't create {}: {err}", path.display()))?;
    add_worktree(repo, &path, &["-b", &branch, &path.to_string_lossy(), &base], only).inspect_err(|_| {
        let _ = git(repo, &["branch", "-q", "-D", &branch]);
    })?;
    Ok(Sandbox {
        repo: repo.to_owned(),
        path,
        branch,
        base,
    })
}

/// Check out an existing branch again — a reopened ticket whose worktree was
/// removed — in a fresh worktree under `home`; `only` as [`create_after`].
pub fn resume(repo: &Path, home: &Path, id: &str, branch: &str, base: &str, only: &[String]) -> Result<Sandbox> {
    let path = home.join("worktrees").join(folder_name(repo)).join(id);
    std::fs::create_dir_all(path.parent().expect("worktree path has a parent"))
        .map_err(|err| format!("couldn't create {}: {err}", path.display()))?;
    add_worktree(repo, &path, &[&path.to_string_lossy(), branch], only)?;
    // Its pictures were never committed: back from equipe's store.
    crate::design::captures::after_checkout(repo, &path);
    Ok(Sandbox { repo: repo.to_owned(), path, branch: branch.to_owned(), base: base.to_owned() })
}

/// How long `git worktree add` (and the checkout that fills a sparse one) may
/// take for a ticket: a squad home or a big project can hold tens of thousands
/// of files, and an add stopped half-way leaves a locked, half-made worktree
/// behind that nothing uses. A run's worktree is made off the daemon's loop
/// (`runtime::workspace`), its ticket reserved meanwhile; a squad home's copy
/// is sparse, and tidy clears a half-made one.
pub const WORKTREE_ADD_TIMEOUT: Duration = Duration::from_secs(120);

/// Whether `repo` is a squad home (`…/squads/<squad>/home`): the one kind of
/// repository whose tickets' worktrees are sparse.
pub(crate) fn is_squad_home(repo: &Path) -> bool {
    repo.file_name().is_some_and(|n| n == "home") && folder_name(repo) != "home"
}

/// The sparse-checkout patterns for a ticket's worktree of a squad home:
/// everything but other tickets' folders under `outputs/` (`outputs/T-7 …/`),
/// which in a home that has done much work hold tens of thousands of files.
/// The folders of `tickets` — the ticket's own and those of the work it builds
/// on — stay, and so do the files right in `outputs/` and its other folders.
pub fn home_patterns<T: std::fmt::Display>(tickets: &[T]) -> Vec<String> {
    let mut patterns = vec!["/*".to_owned(), "!/outputs/T-*/".to_owned()];
    for id in tickets {
        patterns.extend([format!("/outputs/T-{id}/"), format!("/outputs/T-{id} */"), format!("/outputs/T-{id}-*/")]);
    }
    patterns
}

/// `git worktree add <args>` for `path` (named among `args`). With `only` and
/// `repo` a squad home it checks out what those patterns leave in — set for
/// that worktree alone (`extensions.worktreeConfig`), never for the home's
/// own checkout or another worktree. Nothing is left behind when it fails.
fn add_worktree(repo: &Path, path: &Path, args: &[&str], only: &[String]) -> Result<()> {
    if only.is_empty() || !is_squad_home(repo) {
        let mut add = vec!["worktree", "add", "-q"];
        add.extend(args);
        return git_within(repo, &add, WORKTREE_ADD_TIMEOUT).map(|_| ());
    }
    // Before the worktree is made sparse, so that the setting goes into that
    // worktree's own config rather than the repository's.
    git(repo, &["config", "extensions.worktreeConfig", "true"])?;
    let mut add = vec!["worktree", "add", "-q", "--no-checkout"];
    add.extend(args);
    git_within(repo, &add, WORKTREE_ADD_TIMEOUT)?;
    let filled = (|| {
        let mut set = vec!["sparse-checkout", "set", "--no-cone"];
        set.extend(only.iter().map(String::as_str));
        git(path, &set)?;
        // The home's own checkout must stay whole.
        if git(repo, &["config", "--local", "--get", "core.sparseCheckout"]).is_ok_and(|v| v == "true") {
            let _ = git(repo, &["config", "--local", "--unset", "core.sparseCheckout"]);
            return Err("git made the squad's own folder sparse, not just the ticket's copy".to_owned());
        }
        git_within(path, &["checkout", "-q"], WORKTREE_ADD_TIMEOUT)
    })();
    if let Err(err) = filled {
        let _ = git(repo, &["worktree", "remove", "-f", "-f", &path.to_string_lossy()]);
        let _ = git(repo, &["worktree", "prune"]);
        return Err(err);
    }
    Ok(())
}

/// The admin folder git keeps for worktree `path` (`<repo>/.git/worktrees/<name>`),
/// read from its `.git` file; `None` when `path` isn't a linked worktree.
pub(crate) fn admin_dir(path: &Path) -> Option<PathBuf> {
    let link = std::fs::read_to_string(path.join(".git")).ok()?;
    let dir = PathBuf::from(link.trim().strip_prefix("gitdir:")?.trim());
    Some(if dir.is_relative() { path.join(dir) } else { dir })
}

/// The checkout `path` is in and its repository's common git folder — read
/// from git's files, no git run; `path` need not be there yet. `None` when
/// it is in no repository.
pub fn git_dirs(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut at = Some(path);
    while let Some(dir) = at {
        let dot = dir.join(".git");
        if dot.is_dir() {
            return Some((dir.to_owned(), dot));
        }
        if dot.is_file() {
            let admin = admin_dir(dir)?;
            let common = match std::fs::read_to_string(admin.join("commondir")) {
                Ok(rel) => admin.join(rel.trim()),
                Err(_) => admin,
            };
            return Some((dir.to_owned(), std::fs::canonicalize(&common).unwrap_or(common)));
        }
        at = dir.parent();
    }
    None
}

/// Whether worktree `path` checks out only part of its repository, as a
/// squad home's ticket worktree does. Reads a file; runs no git.
pub fn is_sparse(path: &Path) -> bool {
    admin_dir(path).is_some_and(|admin| admin.join("info").join("sparse-checkout").is_file())
}

/// Cut a ticket's branch from `HEAD` with the work it builds on already in it:
/// each of `after` — `(what, branch)`, the finished tickets it depends on — is
/// merged in unless `HEAD` has it. Their work may be accepted but not merged
/// yet; the ticket must not start without it. When two of them conflict, nothing
/// is left behind and the error names them. With `only` (patterns, see
/// [`home_patterns`]) a squad home's worktree checks out just what they leave in.
pub fn create_after(repo: &Path, home: &Path, id: &str, label: &str, after: &[(String, String)], only: &[String]) -> Result<Sandbox> {
    // A member's `git merge main` there merges the design registries as JSON.
    crate::design::registry::ensure(repo);
    let mut sandbox = create_sparse(repo, home, id, label, only)?;
    for (what, branch) in after {
        if git(repo, &["rev-parse", "--verify", "-q", &format!("refs/heads/{branch}")]).is_err()
            || is_ancestor(&sandbox.path, branch, "HEAD")
        {
            continue;
        }
        let message = format!("equipe: start from {what} ({branch})");
        if let Err(err) = with_identity(&sandbox.path, &["merge", "-q", "--no-ff", "--no-edit", "-m", &message, branch])
            // Two manifests of design captures merge entry by entry, never as a conflict.
            && !crate::design::captures::settle_merge(&sandbox.path).unwrap_or(false)
        {
            let files = git(&sandbox.path, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
            let _ = git(&sandbox.path, &["merge", "--abort"]);
            let _ = sandbox.discard();
            return Err(if files.is_empty() {
                format!("couldn't bring in {what} ({branch}): {err}")
            } else {
                format!("{what} ({branch}) conflicts with the work before it in {}", files.lines().collect::<Vec<_>>().join(", "))
            });
        }
    }
    sandbox.base = git(&sandbox.path, &["rev-parse", "HEAD"])?;
    // Its pictures were never committed: from equipe's store.
    crate::design::captures::after_checkout(repo, &sandbox.path);
    Ok(sandbox)
}

/// A kind of dependency folder a ticket's new worktree is given ready-made —
/// see [`SHARED_DEPENDENCIES`].
#[derive(Debug, Clone, Copy)]
pub struct SharedDependency {
    /// The folder, relative to a package's folder (`node_modules`, `.next/cache`).
    pub folder: &'static str,
    /// The tracked file that marks a package's folder (`package.json`).
    pub manifest: &'static str,
    /// The lockfiles that pin what the folder holds. The nearest folder at or
    /// above the package's that has any of them governs; each must be the
    /// same, byte for byte, in the source and the new worktree.
    pub lockfiles: &'static [&'static str],
}

/// The lockfiles of JavaScript package managers.
const NODE_LOCKFILES: &[&str] = &["package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lockb", "bun.lock"];

/// Dependency folders a ticket's new worktree gets as a copy-on-write clone
/// of another checkout of the same repository that already has them — the
/// project's main checkout, else the sibling worktree that installed last —
/// so that a dozen worktrees of one web project don't each hold their own
/// copy of hundreds of megabytes of `node_modules`. A clone takes next to no
/// room until a member changes it (an install that adds a package writes only
/// what it adds). See [`seed_dependencies`] for when a folder is left out.
///
/// To share another kind (`.venv` by `pyproject.toml` and `uv.lock`, `Pods`
/// by `Podfile` and `Podfile.lock`…), add it here: what it needs is a
/// manifest that marks where it goes and a lockfile that says the source's
/// copy is the one the new worktree would install.
pub const SHARED_DEPENDENCIES: &[SharedDependency] = &[
    SharedDependency { folder: "node_modules", manifest: "package.json", lockfiles: NODE_LOCKFILES },
    // Next.js's build cache: its next build starts warm.
    SharedDependency { folder: ".next/cache", manifest: "package.json", lockfiles: NODE_LOCKFILES },
];

/// How long a Linux reflink copy of one folder may take.
#[cfg(target_os = "linux")]
const SEED_TIMEOUT: Duration = Duration::from_secs(300);

/// [`seed_dependencies`] for `worktree`, on a thread of its own: a ticket
/// never waits for it, nor fails because of it. One line for the daemon's
/// log when it did or tried anything.
pub fn seed_in_background(worktree: PathBuf) {
    if !CAN_CLONE {
        return;
    }
    let _ = std::thread::Builder::new().name("equipe-seed-deps".into()).spawn(move || {
        let notes = seed_dependencies(&worktree);
        if !notes.is_empty() {
            crate::daemon_log!("equipe: dependencies for {}: {}", worktree.display(), notes.join("; "));
        }
    });
}

/// Whether this system can clone a folder copy-on-write: APFS's
/// `clonefile` on a Mac, a reflink copy on Linux (Btrfs, XFS…). Elsewhere
/// nothing is seeded.
pub(crate) const CAN_CLONE: bool = cfg!(any(target_os = "macos", target_os = "linux"));

/// Give the new worktree at `worktree` the [`SHARED_DEPENDENCIES`] folders
/// another checkout of its repository has installed, each as a
/// copy-on-write clone. A folder is seeded only when
/// * the worktree tracks its package's manifest, git ignores the folder
///   there (so it is never committed), and nothing is at its path yet;
/// * a checkout has it — the main one first, then the other worktrees, the
///   most recently installed first — whose governing lockfile is the same as
///   the worktree's, byte for byte; with no lockfile, never;
/// * no link in it points into that checkout by an absolute path (a write
///   through it would change the source; npm, pnpm and yarn link relatively);
/// * the system clones: never a full copy, which would cost the room this
///   saves. A clone that fails leaves nothing behind.
///
/// What was seeded or failed, one note each; nothing for what had no source.
/// It runs git and may take seconds: off the loop.
pub fn seed_dependencies(worktree: &Path) -> Vec<String> {
    off_the_loop("seed_dependencies");
    let mut notes = Vec::new();
    if !CAN_CLONE {
        return notes;
    }
    let me = worktree.canonicalize().unwrap_or_else(|_| worktree.to_owned());
    let checkouts: Vec<PathBuf> = git(worktree, &["worktree", "list", "--porcelain"])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .map(PathBuf::from)
        .filter(|p| p.is_dir() && p.canonicalize().map_or(true, |c| c != me))
        .collect();
    if checkouts.is_empty() {
        return notes;
    }
    // Where each kind could go: by its manifest's tracked places, in this
    // worktree (a sparse one leaves some out); never inside a dependency folder.
    let mut wanted: Vec<(SharedDependency, PathBuf)> = Vec::new();
    for kind in SHARED_DEPENDENCIES {
        let tracked = git(worktree, &["ls-files", "-z", "--", &format!("*{}", kind.manifest)]).unwrap_or_default();
        for file in tracked.split('\0').filter(|f| !f.is_empty()).map(Path::new) {
            if file.file_name().is_none_or(|n| n != kind.manifest) || file.components().any(|c| c.as_os_str() == "node_modules") {
                continue;
            }
            let package = file.parent().unwrap_or(Path::new(""));
            let rel = package.join(kind.folder);
            if worktree.join(package).is_dir() && std::fs::symlink_metadata(worktree.join(&rel)).is_err() {
                wanted.push((*kind, rel));
            }
        }
    }
    if wanted.is_empty() {
        return notes;
    }
    // Only what git ignores: a seeded folder must never end up in a commit.
    // Asked as folders (`node_modules/`): a `node_modules/` pattern doesn't
    // match a path git can't see is a folder, and none is there yet.
    let mut check = git_command(worktree);
    check.args(["-c", "core.quotePath=false", "check-ignore", "--"]).args(wanted.iter().map(|(_, rel)| format!("{}/", rel.display())));
    let ignored: Vec<PathBuf> = output_within(check, GIT_TIMEOUT)
        .map(|out| String::from_utf8_lossy(&out.stdout).lines().map(|l| PathBuf::from(l.trim_end_matches('/'))).collect())
        .unwrap_or_default();
    for (kind, rel) in wanted.into_iter().filter(|(_, rel)| ignored.contains(rel)) {
        let Some(lock_dir) = rel.ancestors().skip(1).find(|dir| kind.lockfiles.iter().any(|l| worktree.join(dir).join(l).is_file())) else {
            continue;
        };
        let locks = |root: &Path| kind.lockfiles.iter().map(|l| std::fs::read(root.join(lock_dir).join(l)).ok()).collect::<Vec<_>>();
        let mine = locks(worktree);
        let has = |root: &Path| std::fs::symlink_metadata(root.join(&rel)).is_ok_and(|m| m.is_dir());
        let installed = |root: &Path| std::fs::metadata(root.join(&rel)).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        // The main checkout first, then the worktree that installed last.
        let (main, others) = checkouts.split_first().expect("checkouts isn't empty");
        let mut others: Vec<&PathBuf> = others.iter().filter(|c| has(c)).collect();
        others.sort_by_key(|c| std::cmp::Reverse(installed(c)));
        let Some(source) = std::iter::once(main).filter(|c| has(c)).chain(others).find(|c| locks(c) == mine) else {
            continue;
        };
        let (from, to) = (source.join(&rel), worktree.join(&rel));
        // A broken source isn't cloned into every worktree: an empty or stale
        // node_modules (an install cut short) is installed again once, there.
        if kind.folder == "node_modules" {
            match source_state(&from, &source.join(lock_dir)) {
                SourceState::Sound => {}
                state @ (SourceState::Empty | SourceState::Stale) => match repair_source(&source.join(lock_dir), state) {
                    Ok(line) => notes.push(line),
                    Err(why) => {
                        notes.push(format!("left {} out: {} is {} and couldn't be installed again: {why}", rel.display(), from.display(), state.word()));
                        continue;
                    }
                },
            }
        }
        // A link into the source by an absolute path would write through to
        // it: pointed at the same place in this worktree instead.
        let retarget = absolute_link_into(&from, source).map(|_| (source.as_path(), worktree));
        notes.push(match clone_new(&from, &to, retarget) {
            Ok(0) => format!("cloned {} from {}", rel.display(), source.display()),
            Ok(n) => format!("cloned {} from {} ({n} links into it pointed at this worktree instead)", rel.display(), source.display()),
            Err(err) => format!("couldn't clone {} from {}: {err}", rel.display(), source.display()),
        });
    }
    notes
}

/// How a checkout's `node_modules` stands, as a source to clone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceState {
    Sound,
    /// There, with nothing in it: an install cut short.
    Empty,
    /// npm's record of what it installed doesn't match `package-lock.json`.
    Stale,
}

impl SourceState {
    fn word(self) -> &'static str {
        match self {
            SourceState::Sound => "sound",
            SourceState::Empty => "empty",
            SourceState::Stale => "out of date with its package-lock.json",
        }
    }
}

/// How `modules` (a checkout's `node_modules`) stands against the lockfile
/// in `lock_dir`: empty, or — with npm's lockfile — installed for another one.
pub fn source_state(modules: &Path, lock_dir: &Path) -> SourceState {
    if std::fs::read_dir(modules).map_or(true, |mut d| d.next().is_none()) {
        return SourceState::Empty;
    }
    match npm_installed_for_lockfile(lock_dir) {
        Some(false) => SourceState::Stale,
        _ => SourceState::Sound,
    }
}

/// Whether `dir`'s `node_modules` is installed for exactly its
/// `package-lock.json`: npm's own record of what it installed
/// (`node_modules/.package-lock.json`) names the same packages. `None` where
/// there's no npm lockfile to tell by.
pub fn npm_installed_for_lockfile(dir: &Path) -> Option<bool> {
    let packages = |path: PathBuf| -> Option<serde_json::Value> {
        let text = std::fs::read_to_string(path).ok()?;
        let mut packages = serde_json::from_str::<serde_json::Value>(&text).ok()?.get_mut("packages")?.take();
        // The project itself is in the lockfile only.
        packages.as_object_mut()?.remove("");
        Some(packages)
    };
    let wanted = packages(dir.join("package-lock.json"))?;
    Some(wanted.as_object().is_some_and(|w| !w.is_empty()) && packages(dir.join("node_modules/.package-lock.json")).is_some_and(|installed| installed == wanted))
}

/// How long installing a checkout's dependencies again may take.
const REPAIR_TIMEOUT: Duration = Duration::from_secs(600);
/// A repair that failed isn't tried again for this long.
const REPAIR_AGAIN_AFTER: Duration = Duration::from_secs(3600);

/// Install `lock_dir`'s dependencies again with `npm ci` — at low priority,
/// one repair at a time in the whole daemon, a failed one not retried for an
/// hour — so the worktrees cloning from it get a whole `node_modules`. Only
/// npm's lockfile: what another package manager installs is left as it is.
/// The line for the log.
fn repair_source(lock_dir: &Path, state: SourceState) -> Result<String> {
    static REPAIRING: std::sync::Mutex<Option<HashMap<PathBuf, std::time::Instant>>> = std::sync::Mutex::new(None);
    if !lock_dir.join("package-lock.json").is_file() {
        return Err("only an npm project is installed again by equipe".into());
    }
    let mut tried = REPAIRING.lock().map_err(|_| "another repair failed")?;
    // Another worktree's seeding may have repaired it while this one waited.
    if source_state(&lock_dir.join("node_modules"), lock_dir) == SourceState::Sound {
        return Ok(format!("{}'s node_modules was installed again a moment ago", lock_dir.display()));
    }
    let tried = tried.get_or_insert_with(HashMap::new);
    if tried.get(lock_dir).is_some_and(|at| at.elapsed() < REPAIR_AGAIN_AFTER) {
        return Err("a repair failed less than an hour ago".into());
    }
    tried.insert(lock_dir.to_owned(), std::time::Instant::now());
    let npm = crate::browser::find_npx().and_then(|npx| npx.parent().map(|bin| bin.join("npm"))).filter(|npm| npm.is_file()).ok_or("npm isn't installed")?;
    let began = std::time::Instant::now();
    let mut command = Command::new("nice");
    command.args(["-n", "10"]).arg(&npm).args(["ci", "--no-audit", "--no-fund", "--loglevel=error"]).current_dir(lock_dir);
    if let Some(bin) = npm.parent() {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let joined = std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&path))).unwrap_or(path);
        command.env("PATH", joined);
    }
    let out = output_within(command, REPAIR_TIMEOUT)?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("npm ci failed").to_owned());
    }
    // Worked: needed again later only once the lockfile moves on.
    tried.remove(lock_dir);
    let line = format!(
        "repaired {}'s node_modules once (it was {}): npm ci took {:.0}s; worktrees clone it from now on",
        lock_dir.display(),
        state.word(),
        began.elapsed().as_secs_f64()
    );
    crate::daemon_log!("equipe: {line}");
    Ok(line)
}

/// Each link under `folder` whose target is an absolute path inside
/// `source`, pointed at the same place inside `worktree`. How many.
#[cfg(unix)]
fn retarget_links(folder: &Path, source: &Path, worktree: &Path) -> usize {
    let roots = [source.to_owned(), source.canonicalize().unwrap_or_else(|_| source.to_owned())];
    let mut n = 0;
    let mut stack = vec![folder.to_owned()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                stack.push(entry.path());
                continue;
            }
            let Some(target) = kind.is_symlink().then(|| std::fs::read_link(entry.path()).ok()).flatten().filter(|t| t.is_absolute()) else { continue };
            // As written and as resolved: `/var/…` is `/private/var/…` on a Mac.
            let real = target.canonicalize().unwrap_or_else(|_| target.clone());
            let Some(inside) = roots.iter().find_map(|r| target.strip_prefix(r).or_else(|_| real.strip_prefix(r)).ok()) else { continue };
            let new = worktree.join(inside);
            if std::fs::remove_file(entry.path()).is_ok() && std::os::unix::fs::symlink(&new, entry.path()).is_ok() {
                n += 1;
            }
        }
    }
    n
}

/// No folder is cloned here ([`CAN_CLONE`]): no link to point anywhere.
#[cfg(not(unix))]
fn retarget_links(_folder: &Path, _source: &Path, _worktree: &Path) -> usize {
    0
}

/// A link under `folder` whose target is an absolute path inside `checkout`,
/// if any. Links aren't followed.
fn absolute_link_into(folder: &Path, checkout: &Path) -> Option<PathBuf> {
    let roots = [checkout.to_owned(), checkout.canonicalize().unwrap_or_else(|_| checkout.to_owned())];
    let mut stack = vec![folder.to_owned()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_symlink()
                && let Ok(target) = std::fs::read_link(entry.path())
                && target.is_absolute()
            {
                // As written and as resolved: `/var/…` is `/private/var/…` on a Mac.
                let real = target.canonicalize().unwrap_or_else(|_| target.clone());
                if roots.iter().any(|r| target.starts_with(r) || real.starts_with(r)) {
                    return Some(entry.path());
                }
            }
        }
    }
    None
}

/// Clone folder `from` to `to` copy-on-write, `to` made only if nothing is
/// there by then (a member's own install may have begun). The clone is made
/// beside it under another name and moved in whole, so `to` is either
/// absent or complete; on failure nothing is left behind.
fn clone_new(from: &Path, to: &Path, retarget: Option<(&Path, &Path)>) -> Result<usize> {
    let (Some(parent), Some(name)) = (to.parent(), to.file_name()) else {
        return Err("no folder to put it in".to_owned());
    };
    // `.next/cache` with no `.next` yet: made, and removed again on failure.
    let made_parent = !parent.exists();
    std::fs::create_dir_all(parent).map_err(|err| format!("couldn't create {}: {err}", parent.display()))?;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let staging = parent.join(format!(".{}.equipe-seed-{}-{n}", name.to_string_lossy(), std::process::id()));
    // Links into the source pointed at the worktree before the clone is moved in.
    let mut retargeted = 0;
    let done = clone_tree(from, &staging)
        .map(|()| {
            if let Some((source, worktree)) = retarget {
                retargeted = retarget_links(&staging, source, worktree);
            }
        })
        .and_then(|()| rename_new(&staging, to));
    if done.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
        if made_parent {
            let _ = std::fs::remove_dir(parent);
        }
    }
    done.map(|()| retargeted)
}

/// APFS's `clonefile`: the whole folder at once, sharing every block.
#[cfg(target_os = "macos")]
pub(crate) fn clone_tree(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    // From <sys/clonefile.h>: a link is cloned as a link; the clone is ours.
    const CLONE_NOFOLLOW: u32 = 0x0001;
    const CLONE_NOOWNERCOPY: u32 = 0x0002;
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| format!("{} has a NUL in it", p.display()));
    let (from_c, to_c) = (c(from)?, c(to)?);
    // SAFETY: both are valid C strings that outlive the call.
    if unsafe { libc::clonefile(from_c.as_ptr(), to_c.as_ptr(), CLONE_NOFOLLOW | CLONE_NOOWNERCOPY) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().to_string())
    }
}

/// A reflink copy; on a filesystem without reflinks it fails — never a full copy.
#[cfg(target_os = "linux")]
pub(crate) fn clone_tree(from: &Path, to: &Path) -> Result<()> {
    let mut cp = Command::new("cp");
    cp.args(["-R", "-P", "--reflink=always", "--"]).arg(from).arg(to);
    let out = output_within(cp, SEED_TIMEOUT)?;
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()) }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn clone_tree(_: &Path, _: &Path) -> Result<()> {
    Err("this system can't clone a folder".to_owned())
}

/// Move `from` to `to` unless something is at `to`.
fn rename_new(from: &Path, to: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| format!("{} has a NUL in it", p.display()));
        let (from_c, to_c) = (c(from)?, c(to)?);
        // SAFETY: both are valid C strings that outlive the call.
        if unsafe { libc::renamex_np(from_c.as_ptr(), to_c.as_ptr(), libc::RENAME_EXCL) } == 0 {
            Ok(())
        } else {
            Err(format!("{}: {}", to.display(), std::io::Error::last_os_error()))
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        // A rename replaces an empty folder: an install that began this very
        // moment then finds the clone in its place, which it works with.
        if std::fs::symlink_metadata(to).is_ok() {
            return Err(format!("{} is there already", to.display()));
        }
        std::fs::rename(from, to).map_err(|err| format!("{}: {err}", to.display()))
    }
}

/// Whether `commit` is already contained in `into`.
fn is_ancestor(dir: &Path, commit: &str, into: &str) -> bool {
    git(dir, &["merge-base", "--is-ancestor", commit, into]).is_ok()
}

/// The branch accepted work lands on: the remote's default branch, else `main`,
/// else `master`.
pub fn main_branch(repo: &Path) -> Result<String> {
    if let Ok(head) = git(repo, &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"])
        && let Some(name) = head.strip_prefix("origin/")
        && git(repo, &["rev-parse", "--verify", "-q", &format!("refs/heads/{name}")]).is_ok()
    {
        return Ok(name.to_owned());
    }
    ["main", "master"]
        .into_iter()
        .find(|name| git(repo, &["rev-parse", "--verify", "-q", &format!("refs/heads/{name}")]).is_ok())
        .map(str::to_owned)
        .ok_or_else(|| "the repository has neither a main nor a master branch".to_owned())
}

/// The commit main is at in `repo`, and main's name.
pub fn main_head(repo: &Path) -> Result<(String, String)> {
    off_the_loop("main_head");
    let main = main_branch(repo)?;
    let head = git(repo, &["rev-parse", &format!("refs/heads/{main}^{{commit}}")])?;
    Ok((main, head))
}

/// Whether `branch` has nothing left to bring to the main branch: it is in
/// main already, or merging it would change nothing there (`+0 −0` — its
/// changes landed another way, or it made none).
pub fn is_merged(repo: &Path, branch: &str) -> Result<bool> {
    off_the_loop("is_merged");
    let main = main_branch(repo)?;
    Ok(is_ancestor(repo, branch, &main) || adds_nothing(repo, branch, &main))
}

/// Whether merging `branch` into `into` leaves `into`'s files as they are.
fn adds_nothing(repo: &Path, branch: &str, into: &str) -> bool {
    let Ok(tree) = git(repo, &["rev-parse", &format!("refs/heads/{into}^{{tree}}")]) else {
        return false;
    };
    // A conflict exits 1 and a failure otherwise: neither is "nothing".
    git(repo, &["merge-tree", "--write-tree", "--no-messages", &format!("refs/heads/{into}"), branch])
        .is_ok_and(|out| out.lines().next().is_some_and(|merged| merged.trim() == tree))
}

/// The tip of each of a repository's branches, by name (`main`, `equipe/x-1`).
fn branch_tips(repo: &Path) -> Result<HashMap<String, String>> {
    let out = git(repo, &["for-each-ref", "--format=%(objectname) %(refname:short)", "refs/heads/"])?;
    Ok(out.lines().filter_map(|l| l.split_once(' ')).map(|(sha, name)| (name.to_owned(), sha.to_owned())).collect())
}

/// [`is_merged`] for many branches, each answer remembered for as long as
/// neither the branch nor main moves: asked every minute, it runs a few git
/// commands per repository, and works a merge out only for a branch that moved.
#[derive(Default)]
pub struct MergedCache {
    /// By repository and branch: the branch's tip and main's when it was
    /// told, and whether it was merged then.
    told: HashMap<(PathBuf, String), (String, String, bool)>,
}

impl MergedCache {
    /// For each of `branches` of the repository `project` is in: whether it
    /// has nothing left to bring to main; `None` when that can't be told.
    pub fn merged(&mut self, project: &Path, branches: &[String]) -> Vec<Option<bool>> {
        off_the_loop("MergedCache::merged");
        let known = repo_root(project).and_then(|repo| Ok((main_branch(&repo)?, branch_tips(&repo)?, repo)));
        let Ok((main, tips, repo)) = known else {
            return vec![None; branches.len()];
        };
        let Some(main_tip) = tips.get(&main).cloned() else {
            return vec![None; branches.len()];
        };
        self.told.retain(|(r, b), _| *r != repo || tips.contains_key(b));
        branches
            .iter()
            .map(|branch| {
                let tip = tips.get(branch)?;
                let key = (repo.clone(), branch.clone());
                if let Some((t, m, merged)) = self.told.get(&key)
                    && t == tip
                    && *m == main_tip
                {
                    return Some(*merged);
                }
                let merged = is_ancestor(&repo, branch, &main) || adds_nothing(&repo, branch, &main);
                self.told.insert(key, (tip.clone(), main_tip.clone(), merged));
                Some(merged)
            })
            .collect()
    }

    /// How many answers it keeps.
    pub fn len(&self) -> usize {
        self.told.len()
    }

    pub fn is_empty(&self) -> bool {
        self.told.is_empty()
    }
}

/// The files where merging `branch` into the main branch would conflict —
/// none when it merges cleanly, however far behind main it is: equipe merges
/// with a merge commit ([`merge_into_main`]), never asks for a rebase. Worked
/// out apart from any checkout; nothing moves.
pub fn merge_conflicts(repo: &Path, branch: &str) -> Result<Vec<String>> {
    off_the_loop("merge_conflicts");
    let main = main_branch(repo)?;
    crate::design::registry::ensure(repo);
    let mut command = git_command(repo);
    command.args(["merge-tree", "--write-tree", "--name-only", "--no-messages", &format!("refs/heads/{main}"), branch]);
    let out = output_within(command, GIT_TIMEOUT)?;
    match out.status.code() {
        Some(0) => Ok(Vec::new()),
        Some(1) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let files: Vec<String> = stdout.lines().skip(1).take_while(|l| !l.is_empty()).map(str::to_owned).collect();
            if files.is_empty() {
                return Err(format!("git merge-tree found a conflict between {branch} and {main} but named no file"));
            }
            // Design captures and their manifest: settled when it merges (`prepare_merge`).
            let files: Vec<String> = files.into_iter().filter(|f| !crate::design::captures::settles_itself(repo, f)).collect();
            // Design registries merged as JSON: a conflict only where one is left.
            Ok(crate::design::registry::real_conflicts(repo, &format!("refs/heads/{main}"), branch, files))
        }
        _ => Err(format!("git merge-tree failed: {}", String::from_utf8_lossy(&out.stderr).trim())),
    }
}

/// Merge `branch` into the main branch with a merge commit, never touching a
/// conflict: the merge is worked out apart from any checkout, and only a clean
/// one moves the branch. A checkout that has main checked out follows along
/// (fast-forward), keeping its uncommitted changes — or refuses, and then
/// nothing changes. Returns the main branch's name; `Ok` with nothing done when
/// `branch` is in it already, or would change nothing in it.
///
/// One landing at a time per repository ([`one_landing_at_a_time`]): should
/// main still move between working the merge out and landing it (the person
/// committed meanwhile), it is worked out again on the new main, up to
/// [`MOVED_TRIES`] times.
pub fn merge_into_main(repo: &Path, branch: &str, message: &str) -> Result<String> {
    one_landing_at_a_time(repo, || {
        let mut moved = 0;
        loop {
            commit_own_writes(repo);
            let landed = match prepare_merge(repo, branch, message)? {
                Prepared::Nothing { main } => Ok(main),
                Prepared::Merge(merge) => land(repo, &merge),
            };
            match landed {
                Err(err) if main_moved(&err) && moved < MOVED_TRIES => moved += 1,
                landed => return landed,
            }
        }
    })
}

/// Whether a landing's error is one that passes on its own: another git
/// holding the main checkout's lock a while, or main moving on under it.
pub fn passing(err: &str) -> bool {
    main_moved(err) || lock_held(err).is_some()
}

/// Whether a landing failed because main moved on under it: before it was
/// put on main, or between that check and the checkout's fast-forward.
fn main_moved(err: &str) -> bool {
    err.starts_with(MAIN_MOVED) || err.contains("can't be fast-forwarded") || err.contains("Not possible to fast-forward")
}

/// How many times a landing is worked out again because main moved on
/// between working it out and landing it.
pub const MOVED_TRIES: u32 = 3;

/// Run `f` as the only one of this process touching `repo`'s main checkout
/// or moving its main branch — a merge worked out and landed, equipe's own
/// files committed there first, a push, a commit of a file on main. Each
/// landing waits for the one before rather than both running git in the same
/// checkout at once, where one fails on git's index lock, or on main moved by
/// the other, or on the other's half-staged files. Blocking: off the loop. A
/// thread already in it for `repo` goes on (a push merging origin's main in).
pub fn one_landing_at_a_time<T>(repo: &Path, f: impl FnOnce() -> T) -> T {
    crate::squad_home::one_at_a_time(&main_top(repo), f)
}

/// The top of `repo`'s main checkout, whichever of its checkouts `repo` is:
/// what landings in it wait on each other by.
fn main_top(repo: &Path) -> PathBuf {
    match git(repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"]) {
        Ok(common) => {
            let common = PathBuf::from(common);
            match common.file_name() {
                Some(name) if name == ".git" => common.parent().map_or_else(|| common.clone(), Path::to_path_buf),
                _ => common,
            }
        }
        Err(_) => repo.to_owned(),
    }
}

/// Land a merge whose checks passed ([`land`]). Should main have moved on
/// meanwhile — another landing, or equipe's own files committed — while the
/// branch is still where it was, the merge is worked out again on the new
/// main and landed at once, as a landing that failed was tried again before;
/// a real conflict there merges nothing.
pub fn land_checked(repo: &Path, branch: &str, merge: &MergeCommit) -> Result<String> {
    one_landing_at_a_time(repo, || match land(repo, merge) {
        Err(err) if main_moved(&err) && branch_is_at(repo, branch, merge) => {
            let message = git(repo, &["show", "-s", "--format=%B", &merge.commit])?;
            crate::daemon_log!("equipe: main of {} moved on since {branch}'s merge was checked; merged again on the new main", repo.display());
            merge_into_main(repo, branch, &message)
        }
        landed => landed,
    })
}

/// Before main moves: what equipe itself wrote in the checkout main is
/// checked out in and left uncommitted, committed on main first — else the
/// fast-forward there would refuse to touch it (`design::own`).
pub fn commit_own_writes(repo: &Path) {
    match crate::design::own::commit_pending(repo) {
        Ok(files) if !files.is_empty() => crate::daemon_log!("equipe: committed on main what equipe wrote in {}: {}", repo.display(), files.join(", ")),
        Ok(_) => {}
        Err(err) => crate::daemon_log!("equipe: what equipe wrote in {} stays uncommitted: {err}", repo.display()),
    }
}

/// A merge of a branch into main, worked out and committed as an object but
/// not landed: main still points at `tip`. Checks run on `commit`'s tree, and
/// exactly that commit is what [`land`] puts on main.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeCommit {
    /// The main branch's name.
    pub main: String,
    /// Main's tip the merge was worked out on: its first parent.
    pub tip: String,
    /// The branch's commit merged: its second parent.
    pub head: String,
    /// The merge commit.
    pub commit: String,
}

/// What merging a branch into main comes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prepared {
    /// It is in main already, or would change nothing there.
    Nothing { main: String },
    Merge(MergeCommit),
}

/// Work out merging `branch` into the main branch, as [`merge_into_main`]
/// would, without moving anything: the merge commit is made (an object only)
/// for checks to run on and [`land`] to put on main. A conflict is an error
/// naming its files.
pub fn prepare_merge(repo: &Path, branch: &str, message: &str) -> Result<Prepared> {
    // Design captures never reach main's history: the branch's own commits
    // that added any are rewritten without them first.
    crate::design::captures::guard(repo, branch)?;
    crate::design::registry::ensure(repo);
    let main = main_branch(repo)?;
    if is_ancestor(repo, branch, &main) || adds_nothing(repo, branch, &main) {
        return Ok(Prepared::Nothing { main });
    }
    let tip = git(repo, &["rev-parse", &format!("refs/heads/{main}")])?;
    let head = git(repo, &["rev-parse", &format!("{branch}^{{commit}}")])?;
    let mut command = git_command(repo);
    command.args(["merge-tree", "--write-tree", "--name-only", "--no-messages", &tip, &head]);
    let out = output_within(command, GIT_TIMEOUT)?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines();
    let mut tree = lines.next().unwrap_or("").trim().to_owned();
    match out.status.code() {
        Some(0) => {}
        Some(1) => {
            let files: Vec<&str> = lines.take_while(|l| !l.is_empty()).collect();
            let conflict = || format!("{branch} conflicts with {main} in {} — nothing was merged", files.join(", "));
            // Design registries merged as JSON first, then captures and their manifest.
            let (registries_merged, rest) = crate::design::registry::settle_tree(repo, &tree, &tip, &head, &files).ok_or_else(conflict)?;
            tree = if rest.is_empty() { registries_merged } else { crate::design::captures::settle_tree(repo, &registries_merged, &tip, &head, &rest).ok_or_else(conflict)? };
        }
        _ => return Err(format!("git merge-tree failed: {}", String::from_utf8_lossy(&out.stderr).trim())),
    }
    let commit = commit_tree(repo, &[&tree, "-p", &tip, "-p", &head, "-m", message])?;
    Ok(Prepared::Merge(MergeCommit { main, tip, head, commit }))
}

/// How [`land`]'s error begins when main moved on after the merge was
/// worked out: what was checked is no longer what would land.
pub const MAIN_MOVED: &str = "main moved on since the merge was worked out";

/// Put a merge [`prepare_merge`] worked out on main — only while main is
/// still at the tip it was worked out on; else nothing moves and the error
/// starts with [`MAIN_MOVED`]. Returns the main branch's name.
pub fn land(repo: &Path, merge: &MergeCommit) -> Result<String> {
    one_landing_at_a_time(repo, || land_now(repo, merge))
}

fn land_now(repo: &Path, merge: &MergeCommit) -> Result<String> {
    if !main_is_at(repo, merge) {
        return Err(format!("{MAIN_MOVED} — nothing was merged"));
    }
    move_main(repo, &merge.main, &merge.tip, &merge.commit, "merged")?;
    // The design captures it brings, put in the main checkout from equipe's store.
    match crate::design::captures::publish(repo, &merge.main, &merge.tip, &merge.commit) {
        Ok(p) if p.missing > 0 => crate::daemon_log!("equipe: {} design captures {} names aren't on this machine", p.missing, crate::design::captures::MANIFEST_PATH),
        Ok(_) => {}
        Err(err) => crate::daemon_log!("equipe: the design captures merged into {} weren't put in place: {err}", repo.display()),
    }
    Ok(merge.main.clone())
}

/// Whether main still points at the tip `merge` was worked out on.
pub fn main_is_at(repo: &Path, merge: &MergeCommit) -> bool {
    git(repo, &["rev-parse", &format!("refs/heads/{}", merge.main)]).is_ok_and(|now| now == merge.tip)
}

/// Whether `branch` still points at the commit `merge` merged.
pub fn branch_is_at(repo: &Path, branch: &str, merge: &MergeCommit) -> bool {
    git(repo, &["rev-parse", &format!("{branch}^{{commit}}")]).is_ok_and(|now| now == merge.head)
}

/// Check out `commit` (detached, no branch) in a new worktree of `repo` at
/// `path`, for something to run on it — a merge's checks. Remove it with
/// [`remove_at`].
pub fn add_detached(repo: &Path, path: &Path, commit: &str) -> Result<()> {
    off_the_loop("add_detached");
    add_worktree(repo, path, &["--detach", &path.to_string_lossy(), commit], &[])
}

/// Move `main` from `tip` to `commit`, which has it as a parent: where a
/// checkout has it checked out, by a fast-forward there that keeps its
/// uncommitted changes (or refuses, and nothing moves) — else the ref alone.
pub(crate) fn move_main(repo: &Path, main: &str, tip: &str, commit: &str, done: &str) -> Result<()> {
    move_main_within(repo, main, tip, commit, done, GIT_TIMEOUT)
}

/// [`move_main`], the checkout given up to `timeout` to follow: a commit that
/// stops tracking a hundred thousand files takes minutes to fast-forward on
/// a busy machine.
pub(crate) fn move_main_within(repo: &Path, main: &str, tip: &str, commit: &str, done: &str, timeout: Duration) -> Result<()> {
    let checked_out = checked_out_at(repo, main);
    match checked_out {
        Some(path) => git_in_checkout(&path, &["merge", "-q", "--ff-only", commit], timeout).map_err(|err| {
            format!("{main} is checked out in {} and couldn't move without touching its changes — nothing was {done} ({err})", path.display())
        })?,
        None => git(repo, &["update-ref", &format!("refs/heads/{main}"), commit, tip])?,
    };
    Ok(())
}

/// How long git in a checkout waits on a lock another git holds there (the
/// person's, their editor's) before it gives up.
const INDEX_LOCK_WAIT: Duration = Duration::from_secs(20);
/// A checkout's git lock older than this, while equipe runs no git there of
/// its own, is one a git that was killed left: the longest equipe's git takes
/// there is a fast-forward untracking design captures (15 minutes).
const STALE_CHECKOUT_LOCK: Duration = Duration::from_secs(20 * 60);

/// [`git_within`] in a checkout, with its index: while another git holds the
/// checkout's lock (`index.lock`) it is tried again after a moment, for up to
/// [`INDEX_LOCK_WAIT`]; a lock left long ago by a git that was killed is taken
/// away ([`STALE_CHECKOUT_LOCK`]). Called inside [`one_landing_at_a_time`],
/// so no git of equipe's own holds it.
fn git_in_checkout(dir: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let began = std::time::Instant::now();
    let mut pause = Duration::from_millis(100);
    loop {
        match git_within(dir, args, timeout) {
            Err(err) => match lock_held(&err) {
                Some(lock) if crate::squad_home::clear_stale_lock_file(&lock, STALE_CHECKOUT_LOCK) => {}
                Some(_) if began.elapsed() < INDEX_LOCK_WAIT => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_secs(2));
                }
                _ => return Err(err),
            },
            done => return done,
        }
    }
}

/// The lock file git said another git holds, from its error.
pub(crate) fn lock_held(err: &str) -> Option<PathBuf> {
    let (_, rest) = err.split_once("Unable to create '")?;
    let (path, rest) = rest.split_once('\'')?;
    (path.ends_with(".lock") && rest.starts_with(": File exists")).then(|| PathBuf::from(path))
}

/// The checkout of `repo` that has `branch` checked out, if one does.
pub(crate) fn checked_out_at(repo: &Path, branch: &str) -> Option<PathBuf> {
    git(repo, &["worktree", "list", "--porcelain"])
        .ok()?
        .split("\n\n")
        .find(|entry| entry.lines().any(|l| l == format!("branch refs/heads/{branch}")))
        .and_then(|entry| entry.lines().find_map(|l| l.strip_prefix("worktree ")).map(PathBuf::from))
}

/// Commit one file — `rel` from the top of `repo`, holding `bytes` — onto
/// the main branch, and nothing else: worked out on a scratch index apart
/// from any checkout, then main moves as a merge does ([`move_main`]). A file
/// the checkout holds uncommitted at `rel` refuses it. Returns main's name;
/// `Ok` with nothing done when main holds those bytes there already.
pub fn commit_file_on_main(repo: &Path, rel: &str, bytes: &[u8], message: &str) -> Result<String> {
    off_the_loop("commit_file_on_main");
    one_landing_at_a_time(repo, || commit_file_on_main_now(repo, rel, bytes, message))
}

fn commit_file_on_main_now(repo: &Path, rel: &str, bytes: &[u8], message: &str) -> Result<String> {
    if rel.is_empty() || rel.starts_with('/') || rel.split('/').any(|p| p.is_empty() || p == "." || p == ".." || p == ".git") {
        return Err(format!("{rel} isn't a path inside the repository"));
    }
    let main = main_branch(repo)?;
    let tip = git(repo, &["rev-parse", &format!("refs/heads/{main}")])?;
    let scratch = scratch_path("equipe-doc", "");
    std::fs::create_dir_all(&scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
    let worked = (|| {
        let file = scratch.join("file");
        std::fs::write(&file, bytes).map_err(|e| format!("{}: {e}", file.display()))?;
        let blob = git(repo, &["hash-object", "-w", "--", &file.to_string_lossy()])?;
        let index = scratch.join("index");
        let in_index = |args: &[&str]| -> Result<String> {
            let mut command = git_command(repo);
            command.env("GIT_INDEX_FILE", &index).args(args);
            let out = output_within(command, GIT_TIMEOUT)?;
            if out.status.success() {
                Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
            } else {
                Err(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
            }
        };
        in_index(&["read-tree", &tip])?;
        in_index(&["update-index", "--add", "--cacheinfo", &format!("100644,{blob},{rel}")])?;
        in_index(&["write-tree"])
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    let tree = worked?;
    if git(repo, &["rev-parse", &format!("{tip}^{{tree}}")]).is_ok_and(|t| t == tree) {
        return Ok(main);
    }
    let commit = commit_tree(repo, &[&tree, "-p", &tip, "-m", message])?;
    move_main(repo, &main, &tip, &commit, "committed")?;
    Ok(main)
}

/// Commit files equipe wrote in the checkout `checkout` — the one main is
/// checked out in — as they are on disk there, onto main, and nothing else:
/// `rels` from the top of the repository. Worked out on a scratch index, then
/// the checkout follows by a fast-forward; each file committed is staged
/// there first as it is on disk, so the fast-forward finds nothing of its own
/// to keep — and should it refuse anyway, the checkout's index is put back
/// and main stays. A file the person staged otherwise, or one gone, isn't
/// committed. The files committed; none when main holds them already.
pub fn commit_checkout_files_on_main(repo: &Path, checkout: &Path, rels: &[String], message: &str) -> Result<Vec<String>> {
    off_the_loop("commit_checkout_files_on_main");
    one_landing_at_a_time(repo, || commit_checkout_files_now(repo, checkout, rels, message))
}

fn commit_checkout_files_now(repo: &Path, checkout: &Path, rels: &[String], message: &str) -> Result<Vec<String>> {
    let main = main_branch(repo)?;
    let tip = git(repo, &["rev-parse", &format!("refs/heads/{main}")])?;
    let mut blobs: Vec<(String, String, String)> = Vec::new();
    for rel in rels {
        if rel.is_empty() || rel.starts_with('/') || rel.split('/').any(|p| p.is_empty() || p == "." || p == ".." || p == ".git") {
            continue;
        }
        let file = checkout.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&file) else { continue };
        if !meta.is_file() {
            continue;
        }
        let committed = git(repo, &["rev-parse", "-q", "--verify", &format!("{tip}:{rel}")]).ok();
        // What the checkout's index holds there: main's, or nothing yet — never the person's own staging.
        let staged = git(checkout, &["ls-files", "-s", "--", rel]).unwrap_or_default();
        let staged = staged.lines().next().and_then(|l| l.split_whitespace().nth(1)).map(str::to_owned);
        if staged.is_some() && staged != committed {
            continue;
        }
        let blob = git(repo, &["hash-object", "-w", "--", &file.to_string_lossy()])?;
        if committed.as_deref() == Some(blob.as_str()) {
            continue;
        }
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt as _;
            if meta.permissions().mode() & 0o111 != 0 { "100755" } else { "100644" }
        };
        #[cfg(not(unix))]
        let mode = "100644";
        blobs.push((rel.clone(), blob, mode.to_owned()));
    }
    if blobs.is_empty() {
        return Ok(Vec::new());
    }
    let index = scratch_path("equipe-own", ".index");
    let tree = (|| {
        git_bytes(repo, &["read-tree", &tip], Some(&index), None)?;
        for (rel, blob, mode) in &blobs {
            git_bytes(repo, &["update-index", "--add", "--cacheinfo", &format!("{mode},{blob},{rel}")], Some(&index), None)?;
        }
        let out = git_bytes(repo, &["write-tree"], Some(&index), None)?;
        Ok::<_, String>(String::from_utf8_lossy(&out).trim().to_owned())
    })();
    let _ = std::fs::remove_file(&index);
    let tree = tree?;
    let commit = commit_tree(repo, &[&tree, "-p", &tip, "-m", message])?;
    if checked_out_at(repo, &main).is_none_or(|at| !same_dir(&at, checkout)) {
        return Err(format!("{main} isn't checked out in {}: nothing was committed", checkout.display()));
    }
    let paths: Vec<&str> = blobs.iter().map(|(rel, ..)| rel.as_str()).collect();
    for (rel, blob, mode) in &blobs {
        if let Err(err) = git_in_checkout(checkout, &["update-index", "--add", "--cacheinfo", &format!("{mode},{blob},{rel}")], GIT_TIMEOUT) {
            unstage(checkout, &paths);
            return Err(err);
        }
    }
    if let Err(err) = move_main(repo, &main, &tip, &commit, "committed") {
        unstage(checkout, &paths);
        return Err(err);
    }
    Ok(blobs.into_iter().map(|(rel, ..)| rel).collect())
}

/// The checkout's index for `paths` back to what its `HEAD` has.
fn unstage(checkout: &Path, paths: &[&str]) {
    let mut args = vec!["reset", "-q", "--"];
    args.extend(paths);
    let _ = git_in_checkout(checkout, &args, GIT_TIMEOUT);
}

/// Whether two paths are the same folder.
fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The names of the files right in folder `dir` (from the top of `repo`) on
/// the main branch; none when it isn't there.
pub fn names_on_main(repo: &Path, dir: &str) -> Result<Vec<String>> {
    off_the_loop("names_on_main");
    let main = main_branch(repo)?;
    let listed = git(repo, &["-c", "core.quotepath=off", "ls-tree", "--name-only", &format!("refs/heads/{main}"), "--", &format!("{}/", dir.trim_end_matches('/'))])?;
    Ok(listed.lines().filter_map(|l| l.rsplit('/').next()).filter(|n| !n.is_empty()).map(str::to_owned).collect())
}

/// Push the main branch to `origin`. When origin's main has moved on — pushed
/// from another checkout — its work comes in first with a merge commit (never a
/// rebase) if it merges cleanly, and the push goes again; if it conflicts,
/// nothing changes on either side and the error names the files
/// ([`conflicts_with_origin`]).
pub fn push_main(repo: &Path) -> Result<String> {
    off_the_loop("push_main");
    // Two pushes at once would turn one away; a landing meanwhile would move what is pushed.
    one_landing_at_a_time(repo, || push_main_now(repo))
}

fn push_main_now(repo: &Path) -> Result<String> {
    if !has_origin(repo) {
        return Err(NO_ORIGIN.into());
    }
    let main = main_branch(repo)?;
    let push = || git_within(repo, &["push", "-q", "origin", &main], PUSH_TIMEOUT).map_err(|err| without_hints(&err));
    match push() {
        Ok(_) => return Ok(main),
        Err(err) if !err.contains("[rejected]") => return Err(err),
        Err(_) => {}
    }
    let theirs = format!("refs/remotes/origin/{main}");
    git_within(repo, &["fetch", "-q", "origin", &format!("+refs/heads/{main}:{theirs}")], PUSH_TIMEOUT).map_err(|err| without_hints(&err))?;
    let conflict = format!("{theirs} conflicts with {main} in ");
    merge_into_main(repo, &theirs, &format!("Merge origin/{main} into {main}")).map_err(|err| match err.strip_prefix(&conflict).and_then(|rest| rest.strip_suffix(" — nothing was merged")) {
        Some(files) => format!("{BEHIND}{files}"),
        None => err,
    })?;
    push()?;
    Ok(main)
}

/// How `push_main`'s error begins when origin's main has commits this one
/// lacks and they conflict; the files follow, comma-separated.
const BEHIND: &str = "origin's main has commits this one doesn't, and they conflict in ";

/// The files a push failed on because origin's main conflicts with this one.
pub fn conflicts_with_origin(err: &str) -> Option<Vec<&str>> {
    err.strip_prefix(BEHIND).map(|files| files.split(", ").collect())
}

/// Git's error without its "hint:" lines, which tell a terminal user what to
/// type next and only crowd a message in the app.
fn without_hints(err: &str) -> String {
    err.lines().filter(|line| !line.trim_start().starts_with("hint:")).collect::<Vec<_>>().join("\n")
}

/// What `push_main` says when the repository has nowhere to push to: a
/// local-only project, merged and kept here, not a failure.
pub const NO_ORIGIN: &str = "no remote named origin";

/// Whether `repo` has a remote named `origin` to push main to.
pub fn has_origin(repo: &Path) -> bool {
    git(repo, &["remote", "get-url", "origin"]).is_ok_and(|url| !url.trim().is_empty())
}

/// Run a git command that makes a commit, as the user — or as equipe when no
/// identity is configured on this machine.
pub(crate) fn with_identity(dir: &Path, args: &[&str]) -> Result<String> {
    git(dir, args).or_else(|_| {
        // A failed merge must not be retried over its own leftovers. Only ever
        // in a worktree of equipe's: `dir` is one whenever `args` merge.
        if args.first() == Some(&"merge") {
            let _ = git(dir, &["merge", "--abort"]);
        }
        let mut with: Vec<&str> = FALLBACK_IDENTITY.to_vec();
        with.extend(args);
        git(dir, &with)
    })
}

/// `git commit-tree` with `args` (a tree, its parents, a message), signed
/// when `repo` asks for signed commits (`commit.gpgsign`) — `commit-tree`
/// ignores that setting on its own. `-S` signs with `user.signingkey` when it
/// is set. A signature that can't be made is an error, never a commit
/// without one.
fn commit_tree(repo: &Path, args: &[&str]) -> Result<String> {
    let sign = wants_signed(repo)?;
    let mut with = vec!["commit-tree"];
    if sign {
        with.push("-S");
    }
    with.extend(args);
    with_identity(repo, &with).map_err(|err| {
        if sign {
            format!("{} asks for signed commits (commit.gpgsign) and the commit couldn't be signed — check user.signingkey and gpg.format there ({err})", repo.display())
        } else {
            err
        }
    })
}

/// Whether `repo`'s git config (its own, the user's, the system's) asks for
/// signed commits. A value git can't read as true or false is an error.
fn wants_signed(repo: &Path) -> Result<bool> {
    let mut command = git_command(repo);
    command.args(["config", "--type=bool", "--get", "commit.gpgsign"]);
    let out = output_within(command, GIT_TIMEOUT)?;
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout).trim() == "true"),
        Some(1) => Ok(false),
        _ => Err(format!("couldn't read commit.gpgsign in {}: {}", repo.display(), String::from_utf8_lossy(&out.stderr).trim())),
    }
}

/// Who a commit is attributed to when the user's git identity isn't configured.
const FALLBACK_IDENTITY: [&str; 4] = ["-c", "user.name=equipe", "-c", "user.email=equipe@users.noreply.local"];

impl Sandbox {
    /// Commit everything the agent changed. `Ok(None)` when it changed nothing.
    pub fn commit_all(&self, message: &str) -> Result<Option<String>> {
        // Design captures stay out of git; their manifest goes in.
        if let Err(err) = crate::design::captures::prepare_commit(&self.path, &self.branch) {
            crate::daemon_log!("equipe: design captures in {}: {err}", self.path.display());
        }
        // In a sparse worktree (a squad home's), a file written where the
        // checkout leaves things out is refused without `--sparse`; files left
        // out are never taken as deleted either way.
        if let Err(err) = git(&self.path, &["add", "-A"]) {
            if !err.contains("sparse") {
                return Err(err);
            }
            git(&self.path, &["add", "-A", "--sparse"])?;
        }
        if git(&self.path, &["diff", "--cached", "--quiet"]).is_ok() {
            return Ok(None);
        }
        let commit = ["commit", "-q", "-m", message];
        if git(&self.path, &commit).is_err() {
            // Most often: no user.name/user.email on this machine. Hooks that
            // reject the commit fail again here and surface their message.
            let mut with_identity: Vec<&str> = FALLBACK_IDENTITY.to_vec();
            with_identity.extend(commit);
            git(&self.path, &with_identity)?;
        }
        git(&self.path, &["rev-parse", "HEAD"]).map(Some)
    }

    /// `git diff --stat` of the branch against where it started.
    pub fn diff_stat(&self) -> Result<String> {
        git(&self.repo, &["diff", "--stat", &format!("{}..{}", self.base, self.branch)])
    }

    /// The branch's changes since where it started, as a patch — what a
    /// reviewer reads. Runs git: off the core loop.
    pub fn diff(&self) -> Result<String> {
        off_the_loop("a branch's diff");
        git(&self.repo, &["-c", "core.quotePath=false", "diff", "--no-color", "--no-ext-diff", &format!("{}..{}", self.base, self.branch)])
    }

    /// The branch's own changes to `paths`, as a patch; empty with no paths. Measured as [`Self::changed_files`] counts
    /// them: once main (or `origin`'s) has been merged in, from where the branch meets it now, so what main brought
    /// into the same file is not in it. Runs git: off the core loop.
    pub fn diff_of(&self, paths: &[String]) -> Result<String> {
        off_the_loop("a branch's diff");
        if paths.is_empty() {
            return Ok(String::new());
        }
        // The latest of where it started and where it meets main and `origin`'s main now.
        let mut from = self.base.clone();
        if let Ok(main) = main_branch(&self.repo) {
            for target in [main.clone(), format!("origin/{main}")] {
                let Ok(start) = git(&self.repo, &["merge-base", &self.branch, &target]) else { continue };
                let start = start.trim().to_owned();
                if !start.is_empty() && git(&self.repo, &["merge-base", "--is-ancestor", &from, &start]).is_ok() {
                    from = start;
                }
            }
        }
        let range = format!("{from}..{}", self.branch);
        let mut args = vec!["-c", "core.quotePath=false", "diff", "--no-color", "--no-ext-diff", range.as_str(), "--"];
        args.extend(paths.iter().map(String::as_str));
        git(&self.repo, &args)
    }

    /// `path` as it is at `rev` (the base or the branch), or `None` where it is not there. Runs git: off the core loop.
    pub fn show(&self, rev: &str, path: &str) -> Option<String> {
        off_the_loop("a file at a commit");
        git(&self.repo, &["show", &format!("{rev}:{path}")]).ok()
    }

    /// The files the branch changed since where it started, by path. Once
    /// main has been merged or rebased in, what main's own commits brought in
    /// is not the branch's: a file counts only when it also differs from
    /// where the branch meets main (and `origin`'s main) now — else every
    /// member who merged main in would carry main's migrations, auth and
    /// infra files into what decides who lands its work.
    pub fn changed_files(&self) -> Result<Vec<String>> {
        let diff = |from: &str| -> Result<Vec<String>> {
            let out = git(&self.repo, &["-c", "core.quotePath=false", "diff", "--name-only", &format!("{from}..{}", self.branch)])?;
            Ok(out.lines().filter(|l| !l.is_empty() && !l.ends_with(".gitkeep")).map(str::to_owned).collect())
        };
        let mut files = diff(&self.base)?;
        if let Ok(main) = main_branch(&self.repo) {
            let starts = [main.clone(), format!("origin/{main}")]
                .iter()
                .filter_map(|target| git(&self.repo, &["merge-base", &self.branch, target]).ok())
                .filter(|start| *start != self.base)
                .collect::<Vec<_>>();
            for start in starts {
                if let Ok(since) = diff(&start) {
                    files.retain(|f| since.contains(f));
                }
            }
        }
        Ok(files)
    }

    /// The files the worktree differs in from where the branch started —
    /// committed or not, new files included — by path. Once main has been
    /// merged or rebased in, where the branch started is also where it meets
    /// main (or `origin`'s main) now: what main's own commits brought in is
    /// not the branch's, so a file counts only when it differs from each.
    pub fn touched_files(&self) -> Result<Vec<String>> {
        let quiet = ["-c", "core.quotePath=false"];
        let diff = |from: &str| -> Result<Vec<String>> {
            let out = git(&self.path, &[&quiet[..], &["diff", "--name-only", from]].concat())?;
            Ok(out.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect())
        };
        let mut tracked = diff(&self.base)?;
        if let Ok(main) = main_branch(&self.repo) {
            let starts = [main.clone(), format!("origin/{main}")]
                .iter()
                .filter_map(|target| git(&self.path, &["merge-base", "HEAD", target]).ok())
                .filter(|start| *start != self.base)
                .collect::<Vec<_>>();
            for start in starts {
                if let Ok(since) = diff(&start) {
                    tracked.retain(|f| since.contains(f));
                }
            }
        }
        let new = git(&self.path, &[&quiet[..], &["ls-files", "--others", "--exclude-standard"]].concat())?;
        let mut files: Vec<String> = tracked.into_iter().chain(new.lines().filter(|l| !l.is_empty()).map(str::to_owned)).collect();
        files.sort();
        files.dedup();
        Ok(files)
    }

    /// Whether the branch has any commit beyond where it started.
    pub fn has_commits(&self) -> bool {
        git(&self.repo, &["rev-list", "--count", &format!("{}..{}", self.base, self.branch)])
            .is_ok_and(|n| n != "0")
    }

    /// Remove the worktree directory; the branch stays.
    pub fn remove_worktree(&self) -> Result<()> {
        git(&self.repo, &["worktree", "remove", "--force", &self.path.to_string_lossy()]).map(|_| ())
    }

    /// Remove the branch as well, for a run that produced nothing.
    pub fn discard(&self) -> Result<()> {
        self.remove_worktree()?;
        git(&self.repo, &["branch", "-q", "-D", &self.branch]).map(|_| ())
    }
}

/// How long a worktree no ticket keeps and no one works in must be untouched
/// before [`tidy`] removes it, with nothing uncommitted in it: long enough
/// that one made for a ticket while tidy ran is never taken for a leftover.
const CLEAN_IDLE: Duration = Duration::from_secs(10 * 60);
/// … with uncommitted changes in it, which go with it.
const DIRTY_IDLE: Duration = Duration::from_secs(24 * 60 * 60);
/// … left locked by a `git worktree add` stopped half-way. A running add holds
/// the same lock, and none takes this long.
const HALF_MADE_IDLE: Duration = Duration::from_secs(60 * 60);
/// Build output in a worktree no one works in: rebuilt when wanted.
const BUILDS: [&str; 2] = ["target", ".next"];

/// Give back the space tickets' worktrees hold. In a worktree no one works in
/// now, build output ([`BUILDS`]) goes. A worktree no ticket keeps either —
/// its work landed, or it was dropped — goes too once untouched for a while
/// (its branch stays): [`CLEAN_IDLE`], or [`DIRTY_IDLE`] when something in
/// it is uncommitted, or [`HALF_MADE_IDLE`] when an add stopped half-way left
/// it locked. A folder there that isn't a worktree goes only when it is
/// named as a ticket's (`t12-…`) and untouched for [`DIRTY_IDLE`]; nothing
/// else is ever touched. `in_use` and `kept` are worktree paths. Returns what
/// it did, one line each. Gigabytes: off the loop.
pub fn tidy(home: &Path, in_use: &[PathBuf], kept: &[PathBuf]) -> Vec<String> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_owned());
    let in_use: Vec<PathBuf> = in_use.iter().map(|p| canon(p)).collect();
    let kept: Vec<PathBuf> = kept.iter().map(|p| canon(p)).collect();
    let now = std::time::SystemTime::now();
    let idle_for = |at: std::time::SystemTime| now.duration_since(at).unwrap_or_default();
    let mut done = Vec::new();
    let Ok(repos) = std::fs::read_dir(home.join("worktrees")) else {
        return done;
    };
    let dirs = repos.flatten().filter(|r| r.file_type().is_ok_and(|t| t.is_dir())).flat_map(|r| std::fs::read_dir(r.path()).into_iter().flatten().flatten());
    for dir in dirs.filter(|d| d.file_type().is_ok_and(|t| t.is_dir())) {
        let path = canon(&dir.path());
        if in_use.iter().any(|u| u.starts_with(&path) || path.starts_with(u)) {
            continue;
        }
        // A worktree's `.git` is a file pointing at its admin folder in its repository.
        let Some(admin) = admin_dir(&path).filter(|a| a.is_dir()) else {
            let name = dir.file_name().to_string_lossy().into_owned();
            if is_ticket_named(&name) && !kept.contains(&path) && idle_for(last_touched(&path, None)) >= DIRTY_IDLE && std::fs::remove_dir_all(&path).is_ok() {
                done.push(format!("removed {}, a ticket's folder that isn't a worktree", path.display()));
            }
            continue;
        };
        // Before anything here changes, and before git status rewrites the index.
        let idle = idle_for(last_touched(&path, Some(&admin)));
        for build in BUILDS.map(|b| path.join(b)) {
            if build.is_dir() && std::fs::remove_dir_all(&build).is_ok() {
                done.push(format!("cleared {}", build.display()));
            }
        }
        if kept.contains(&path) {
            continue;
        }
        let half_made = is_half_made(&admin);
        let clean = !half_made && git(&path, &["status", "--porcelain"]).is_ok_and(|s| s.is_empty());
        let wait = match (half_made, clean) {
            (true, _) => HALF_MADE_IDLE,
            (false, true) => CLEAN_IDLE,
            (false, false) => DIRTY_IDLE,
        };
        // `<repo>/.git/worktrees/<name>`: git runs from `<repo>/.git`.
        let Some(git_dir) = admin.parent().and_then(Path::parent).filter(|_| idle >= wait) else {
            continue;
        };
        // Twice forced: a locked worktree too. Gigabytes may take as long to remove as to add.
        if git_within(git_dir, &["worktree", "remove", "-f", "-f", &path.to_string_lossy()], WORKTREE_ADD_TIMEOUT).is_ok() {
            let _ = git(git_dir, &["worktree", "prune"]);
            done.push(match (half_made, clean) {
                (true, _) => format!("removed {}, a worktree left half-made", path.display()),
                (false, true) => format!("removed {}", path.display()),
                (false, false) => format!("removed {}; the uncommitted changes in it were dropped (its branch stays)", path.display()),
            });
        }
    }
    done
}

/// Remove the worktree at `path` whatever is in it — through git, from its
/// repository, when it is one (locked or not); a folder that isn't, as a
/// folder. Its branch stays. Gigabytes: off the loop.
pub fn remove_at(path: &Path) -> Result<()> {
    off_the_loop("remove_at");
    // `<repo>/.git/worktrees/<name>`: git runs from `<repo>/.git`.
    let git_dir = admin_dir(path).filter(|a| a.is_dir()).and_then(|a| a.parent().and_then(Path::parent).map(Path::to_owned));
    match git_dir {
        Some(git_dir) => {
            git_within(&git_dir, &["worktree", "remove", "-f", "-f", &path.to_string_lossy()], WORKTREE_ADD_TIMEOUT)?;
            let _ = git(&git_dir, &["worktree", "prune"]);
            Ok(())
        }
        None => std::fs::remove_dir_all(path).map_err(|e| format!("{}: {e}", path.display())),
    }
}

/// Whether `name` is how equipe names a ticket's worktree: `t<digits>-…`.
fn is_ticket_named(name: &str) -> bool {
    name.strip_prefix('t').and_then(|rest| rest.split_once('-')).is_some_and(|(digits, _)| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether the worktree whose admin folder is `admin` was left locked by a
/// `git worktree add` that never finished: locked while initializing, or
/// with no index yet (it is written once the checkout is done).
fn is_half_made(admin: &Path) -> bool {
    std::fs::read_to_string(admin.join("locked")).is_ok_and(|why| why.trim() == "initializing" || !admin.join("index").exists())
}

/// When folder `path` was last worked in, cheaply — never walking what may
/// be gigabytes: the newest of its entries (a file written or added there)
/// and of its git index (`admin`'s, which every `git add` writes); the
/// folder's own when it is empty.
fn last_touched(path: &Path, admin: Option<&Path>) -> std::time::SystemTime {
    let at = |p: &Path| std::fs::symlink_metadata(p).and_then(|m| m.modified()).ok();
    let entries = std::fs::read_dir(path).into_iter().flatten().flatten().filter_map(|e| at(&e.path()));
    let index = admin.and_then(|a| at(&a.join("index")));
    entries.chain(index).max().or_else(|| at(path)).unwrap_or(std::time::UNIX_EPOCH)
}

/// The bytes under `path`, links not followed.
fn size_of(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(path).into_iter().flatten().flatten().map(|e| size_of(&e.path())).sum()
}

/// Members' build caches (`~/.equipe/cache/build/<squad>/<member>`) kept
/// under `cap` bytes each: past it, a member not building now (`busy` are
/// those that may be) loses its incremental state first — what grows without
/// end — and, still past it, the whole cache, which its next build makes anew.
pub fn trim_builds(home: &Path, busy: &[PathBuf], cap: u64, budget: u64) -> Vec<String> {
    let mut done = Vec::new();
    let Ok(squads) = std::fs::read_dir(home.join("cache").join("build")) else {
        return done;
    };
    let dirs: Vec<PathBuf> = squads.flatten().flat_map(|s| std::fs::read_dir(s.path()).into_iter().flatten().flatten()).map(|d| d.path()).filter(|p| p.is_dir()).collect();
    for path in &dirs {
        if busy.contains(path) || size_of(path) <= cap {
            continue;
        }
        // `debug/incremental`, `release/incremental`, `<target>/debug/incremental`…
        let profiles = std::fs::read_dir(path).into_iter().flatten().flatten().flat_map(|p| {
            let nested: Vec<PathBuf> = std::fs::read_dir(p.path()).into_iter().flatten().flatten().map(|q| q.path()).collect();
            std::iter::once(p.path()).chain(nested)
        });
        for incremental in profiles.map(|p| p.join("incremental")).filter(|p| p.is_dir()).collect::<Vec<_>>() {
            if std::fs::remove_dir_all(&incremental).is_ok() {
                done.push(format!("cleared {}", incremental.display()));
            }
        }
        if size_of(path) > cap && std::fs::remove_dir_all(path).is_ok() {
            done.push(format!("cleared {}", path.display()));
        }
    }
    // All of them together within the budget: those built in longest ago go
    // first, whole — a member's next build makes its folder again.
    let mut kept: Vec<(PathBuf, u64, std::time::SystemTime)> = dirs.into_iter().filter(|p| p.exists()).map(|p| {
        let size = size_of(&p);
        let at = last_built(&p);
        (p, size, at)
    }).collect();
    let mut total: u64 = kept.iter().map(|(_, size, _)| size).sum();
    kept.sort_by_key(|(_, _, at)| *at);
    for (path, size, _) in kept {
        if total <= budget {
            break;
        }
        if busy.contains(&path) {
            continue;
        }
        if std::fs::remove_dir_all(&path).is_ok() {
            total = total.saturating_sub(size);
            done.push(format!("cleared {} (the squads' builds past their budget)", path.display()));
        }
    }
    done
}

/// When a build folder was last built in: the newest of it and the folders
/// one and two levels in (`debug`, `debug/deps`), where every build writes.
fn last_built(path: &Path) -> std::time::SystemTime {
    let at = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
    let mut newest = at(path);
    for child in std::fs::read_dir(path).into_iter().flatten().flatten() {
        newest = newest.max(at(&child.path()));
        for grandchild in std::fs::read_dir(child.path()).into_iter().flatten().flatten() {
            newest = newest.max(at(&grandchild.path()));
        }
    }
    newest
}

/// The files a merge that "conflicts with main in a, b — nothing was merged"
/// names, as the person reads them: by file name, the first three and how
/// many more. `None` for any other failure.
pub fn conflict_files(err: &str) -> Option<String> {
    let (_, rest) = err.split_once(" conflicts with ")?;
    let (_, files) = rest.split_once(" in ")?;
    let files = files.split(" — ").next().unwrap_or(files);
    let names: Vec<&str> = files.split(", ").map(str::trim).filter(|f| !f.is_empty()).map(|f| f.rsplit('/').next().unwrap_or(f)).collect();
    if names.is_empty() {
        return None;
    }
    let shown = names.iter().take(3).copied().collect::<Vec<_>>().join(", ");
    Some(if names.len() > 3 { format!("{shown} +{}", names.len() - 3) } else { shown })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conflict_is_told_by_its_files_names_not_git_words() {
        let err = "equipe/backend-2-t122-6ad71844 conflicts with main in src/audit.ts, src/http.ts, src/packs.ts, src/server.ts — nothing was merged";
        assert_eq!(conflict_files(err).as_deref(), Some("audit.ts, http.ts, packs.ts +1"));
        assert_eq!(conflict_files("b conflicts with main in README.md — nothing was merged").as_deref(), Some("README.md"));
        assert_eq!(conflict_files("git merge-tree failed: boom"), None);
    }

    #[test]
    fn a_members_build_cache_past_its_cap_loses_incremental_state_then_all_unless_it_builds() {
        let home = scratch("builds");
        let member = |name: &str| home.join("cache").join("build").join("acme").join(name);
        let fill = |dir: &Path, bytes: usize| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("blob"), vec![0u8; bytes]).unwrap();
        };
        // Mostly incremental state: trimming it is enough.
        fill(&member("frontend").join("debug").join("incremental"), 900);
        fill(&member("frontend").join("debug").join("deps"), 100);
        // Past the cap without it: all of it goes.
        fill(&member("backend").join("debug").join("deps"), 900);
        // Building now: untouched.
        fill(&member("pm").join("debug").join("incremental"), 900);
        let done = trim_builds(&home, &[member("pm")], 500, u64::MAX);
        assert!(!member("frontend").join("debug").join("incremental").exists() && member("frontend").join("debug").join("deps").exists(), "{done:?}");
        assert!(!member("backend").exists(), "{done:?}");
        assert!(member("pm").join("debug").join("incremental").exists());
    }

    #[test]
    fn the_squads_builds_together_keep_to_a_budget_the_longest_unbuilt_going_first() {
        let home = scratch("budget");
        let member = |name: &str| home.join("cache").join("build").join("acme").join(name);
        let fill = |dir: &Path, bytes: usize| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("blob"), vec![0u8; bytes]).unwrap();
        };
        for name in ["designer", "frontend", "backend"] {
            fill(&member(name).join("debug").join("deps"), 400);
        }
        // The designer built days ago, the frontend an hour ago; the backend builds now.
        let ago = |secs: u64| std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        for (name, secs) in [("designer", 3 * 86_400), ("frontend", 3_600)] {
            for dir in [member(name), member(name).join("debug"), member(name).join("debug").join("deps")] {
                std::fs::File::open(&dir).unwrap().set_modified(ago(secs)).unwrap();
            }
        }
        let done = trim_builds(&home, &[member("backend")], u64::MAX, 900);
        assert!(!member("designer").exists(), "built in longest ago: {done:?}");
        assert!(member("frontend").exists() && member("backend").exists(), "within the budget once one went: {done:?}");
        let done = trim_builds(&home, &[member("backend")], u64::MAX, 100);
        assert!(!member("frontend").exists() && member("backend").exists(), "a build under way is never taken: {done:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn main_merged_or_rebased_in_is_not_counted_among_the_branchs_changed_files() {
        let repo = repo();
        let home = scratch("changed");
        let commit = |dir: &Path, file: &str, message: &str| {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("{message}\n")).unwrap();
            git(dir, &["add", "-A"]).unwrap();
            git(dir, &["commit", "-qm", message]).unwrap();
        };
        let s = create(&repo, &home, "t1", "frontend").unwrap();
        commit(&s.path, "app/menu.css", "menu");
        // main lands a migration and an auth change; the branch merges it in.
        commit(&repo, "db/migrations/001.sql", "main migration");
        git(&s.path, &["merge", "-q", "--no-edit", "main"]).unwrap();
        assert_eq!(s.changed_files().unwrap(), vec!["app/menu.css".to_owned()], "main's files aren't the branch's");
        // main moves on again, and the branch is rebased onto it.
        commit(&repo, "src/auth/session.ts", "main auth");
        git(&s.path, &["rebase", "-q", "main"]).unwrap();
        assert_eq!(s.changed_files().unwrap(), vec!["app/menu.css".to_owned()]);
        // A file the branch itself changes still counts, even one main touched too.
        commit(&s.path, "db/migrations/001.sql", "branch edit");
        assert_eq!(s.changed_files().unwrap(), ["app/menu.css", "db/migrations/001.sql"].map(str::to_owned));
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn the_patch_of_a_branchs_files_leaves_out_what_main_brought_into_the_same_file() {
        let repo = repo();
        let home = scratch("patch");
        let write = |dir: &Path, file: &str, text: &str, message: &str| {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            git(dir, &["add", "-A"]).unwrap();
            git(dir, &["commit", "-qm", message]).unwrap();
        };
        write(&repo, "api/booking.js", "a\n", "start");
        let s = create(&repo, &home, "t1", "engineer").unwrap();
        // main adds a line to the file; the branch merges main in, then adds its own line to the same file.
        write(&repo, "api/booking.js", "a\nFROM_MAIN\n", "main");
        git(&s.path, &["merge", "-q", "--no-edit", "main"]).unwrap();
        write(&s.path, "api/booking.js", "a\nFROM_MAIN\nFROM_BRANCH\n", "branch");
        let patch = s.diff_of(&s.changed_files().unwrap()).unwrap();
        assert!(patch.contains("+FROM_BRANCH") && !patch.contains("+FROM_MAIN"), "{patch}");
        assert_eq!(s.diff_of(&[]).unwrap(), "");
        // `origin`'s main moves on while the local main stays behind; the branch merges `origin`'s main in.
        git(&repo, &["checkout", "-q", "-b", "upstream"]).unwrap();
        write(&repo, "api/booking.js", "FROM_ORIGIN\na\nFROM_MAIN\n", "origin");
        git(&repo, &["update-ref", "refs/remotes/origin/main", "upstream"]).unwrap();
        git(&repo, &["checkout", "-q", "main"]).unwrap();
        git(&s.path, &["merge", "-q", "--no-edit", "origin/main"]).unwrap();
        write(&s.path, "api/booking.js", "FROM_ORIGIN\na\nFROM_MAIN\nFROM_BRANCH\nAGAIN\n", "branch again");
        let patch = s.diff_of(&s.changed_files().unwrap()).unwrap();
        assert!(patch.contains("+AGAIN") && !patch.contains("+FROM_ORIGIN") && !patch.contains("+FROM_MAIN"), "{patch}");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn main_merged_or_rebased_in_is_not_counted_among_the_branchs_touched_files() {
        let repo = repo();
        let home = scratch("touched");
        let commit = |dir: &Path, file: &str, message: &str| {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("{message}\n")).unwrap();
            git(dir, &["add", "-A"]).unwrap();
            git(dir, &["commit", "-qm", message]).unwrap();
        };
        let s = create(&repo, &home, "t1", "designer").unwrap();
        commit(&s.path, "design/tokens.json", "tokens");
        // main moves on, and the branch merges it in.
        commit(&repo, "Cargo.toml", "main one");
        git(&s.path, &["merge", "-q", "--no-edit", "main"]).unwrap();
        assert_eq!(s.touched_files().unwrap(), vec!["design/tokens.json".to_owned()]);
        // main moves on again, and the branch is rebased onto it.
        commit(&repo, "crates/cli/src/main.rs", "main two");
        git(&s.path, &["rebase", "-q", "main"]).unwrap();
        assert_eq!(s.touched_files().unwrap(), vec!["design/tokens.json".to_owned()]);
        // A file the branch itself changes outside design/ still counts, committed or not.
        commit(&s.path, "README.md", "designer edit");
        std::fs::write(s.path.join("Cargo.toml"), "loose\n").unwrap();
        assert_eq!(s.touched_files().unwrap(), ["Cargo.toml", "README.md", "design/tokens.json"].map(str::to_owned));
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&repo);
    }

    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// A fresh directory; a counter, not the clock, keeps parallel tests apart.
    fn scratch(name: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("equipe-wt-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A repository with one commit and a configured identity.
    fn repo() -> PathBuf {
        let dir = scratch("repo");
        git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        git(&dir, &["config", "user.name", "Test"]).unwrap();
        git(&dir, &["config", "user.email", "test@example.com"]).unwrap();
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        git(&dir, &["add", "-A"]).unwrap();
        git(&dir, &["commit", "-q", "-m", "init"]).unwrap();
        dir
    }

    /// A JavaScript workspace: a root package with a lockfile and one nested
    /// package, `node_modules` and `.next` ignored.
    #[cfg(unix)]
    fn js_repo() -> PathBuf {
        let dir = repo();
        std::fs::write(dir.join(".gitignore"), "node_modules/\n.next\n").unwrap();
        std::fs::write(dir.join("package.json"), r#"{"name":"root","workspaces":["packages/*"]}"#).unwrap();
        std::fs::write(dir.join("package-lock.json"), "{\"lockfileVersion\":3}\n").unwrap();
        std::fs::create_dir_all(dir.join("packages/b")).unwrap();
        std::fs::write(dir.join("packages/b/package.json"), r#"{"name":"b"}"#).unwrap();
        git(&dir, &["add", "-A"]).unwrap();
        git(&dir, &["commit", "-q", "-m", "js"]).unwrap();
        dir
    }

    /// What an install leaves in `checkout`: a package and a relative `.bin`
    /// link at the root, one package in the nested one, a build cache.
    #[cfg(unix)]
    fn install(checkout: &Path) {
        let modules = checkout.join("node_modules");
        std::fs::create_dir_all(modules.join("x")).unwrap();
        std::fs::create_dir_all(modules.join(".bin")).unwrap();
        std::fs::write(modules.join("x/index.js"), "module.exports = 1;\n").unwrap();
        std::os::unix::fs::symlink("../x/index.js", modules.join(".bin/x")).unwrap();
        std::fs::create_dir_all(checkout.join("packages/b/node_modules/y")).unwrap();
        std::fs::write(checkout.join("packages/b/node_modules/y/index.js"), "module.exports = 2;\n").unwrap();
        std::fs::create_dir_all(checkout.join(".next/cache/images")).unwrap();
        std::fs::write(checkout.join(".next/cache/images/a.webp"), "img").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_new_worktree_gets_its_dependencies_cloned_from_a_checkout_with_the_same_lockfile() {
        if !CAN_CLONE {
            return;
        }
        let (repo, home) = (js_repo(), scratch("seed-home"));
        install(&repo);
        let sandbox = create(&repo, &home, "t1-a", "x").unwrap();
        let notes = seed_dependencies(&sandbox.path);
        let (wt, src) = (&sandbox.path, &repo);
        if cfg!(target_os = "linux") && notes.iter().all(|n| n.starts_with("couldn't")) {
            // No reflinks on this filesystem: nothing is copied in their place.
            assert!(!wt.join("node_modules").exists(), "{notes:?}");
            return;
        }
        assert_eq!(notes.len(), 3, "{notes:?}");
        assert_eq!(std::fs::read_to_string(wt.join("node_modules/x/index.js")).unwrap(), "module.exports = 1;\n");
        assert_eq!(std::fs::read_to_string(wt.join("packages/b/node_modules/y/index.js")).unwrap(), "module.exports = 2;\n", "the nested package's too");
        assert_eq!(std::fs::read_to_string(wt.join(".next/cache/images/a.webp")).unwrap(), "img");
        // The link is still a relative link, and leads into the worktree's own copy.
        assert_eq!(std::fs::read_link(wt.join("node_modules/.bin/x")).unwrap(), Path::new("../x/index.js"));
        assert_eq!(std::fs::read_to_string(wt.join("node_modules/.bin/x")).unwrap(), "module.exports = 1;\n");
        // A change in the clone stays there.
        std::fs::write(wt.join("node_modules/x/index.js"), "changed\n").unwrap();
        std::fs::write(wt.join("node_modules/.bin/x"), "through the link\n").unwrap();
        std::fs::write(wt.join("node_modules/new.js"), "new\n").unwrap();
        assert_eq!(std::fs::read_to_string(src.join("node_modules/x/index.js")).unwrap(), "module.exports = 1;\n");
        assert!(!src.join("node_modules/new.js").exists());
        // Nothing to commit, nothing left beside it.
        assert_eq!(git(wt, &["status", "--porcelain"]).unwrap(), "");
        let leftovers: Vec<_> = std::fs::read_dir(wt).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("equipe-seed")).collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn dependencies_come_only_from_a_checkout_whose_lockfile_is_the_same() {
        if !CAN_CLONE {
            return;
        }
        let (repo, home) = (js_repo(), scratch("seed-lock"));
        install(&repo);
        // The main checkout installed from a lockfile nobody committed.
        std::fs::write(repo.join("package-lock.json"), "{\"lockfileVersion\":3,\"x\":1}\n").unwrap();
        let sandbox = create(&repo, &home, "t1-a", "x").unwrap();
        assert!(seed_dependencies(&sandbox.path).is_empty());
        assert!(!sandbox.path.join("node_modules").exists() && !sandbox.path.join(".next").exists());
        // A sibling worktree installed from the committed one: it is the source.
        let sibling = create(&repo, &home, "t2-b", "x").unwrap();
        install(&sibling.path);
        let later = create(&repo, &home, "t3-c", "x").unwrap();
        let notes = seed_dependencies(&later.path);
        assert!(notes.iter().any(|n| n.contains(&sibling.path.display().to_string())), "{notes:?}");
        // No lockfile at all: never.
        std::fs::remove_file(later.path.join("package-lock.json")).unwrap();
        let _ = std::fs::remove_dir_all(later.path.join("node_modules"));
        let _ = std::fs::remove_dir_all(later.path.join("packages/b/node_modules"));
        let _ = std::fs::remove_dir_all(later.path.join(".next"));
        assert!(seed_dependencies(&later.path).is_empty());
        assert!(!later.path.join("node_modules").exists());
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn dependencies_never_go_where_something_already_is() {
        if !CAN_CLONE {
            return;
        }
        let (repo, home) = (js_repo(), scratch("seed-there"));
        install(&repo);
        let sandbox = create(&repo, &home, "t1-a", "x").unwrap();
        std::fs::create_dir_all(sandbox.path.join("node_modules")).unwrap();
        std::fs::write(sandbox.path.join("node_modules/mine.js"), "mine\n").unwrap();
        let notes = seed_dependencies(&sandbox.path);
        assert!(!notes.iter().any(|n| n.contains("cloned node_modules ")), "{notes:?}");
        let names: Vec<_> = std::fs::read_dir(sandbox.path.join("node_modules")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, ["mine.js"]);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn an_absolute_link_into_its_checkout_is_pointed_at_the_worktree_and_the_rest_cloned() {
        if !CAN_CLONE {
            return;
        }
        let (repo, home) = (js_repo(), scratch("seed-abs"));
        install(&repo);
        std::os::unix::fs::symlink(repo.join("packages/b"), repo.join("node_modules/b")).unwrap();
        let sandbox = create(&repo, &home, "t1-a", "x").unwrap();
        let notes = seed_dependencies(&sandbox.path);
        if cfg!(target_os = "linux") && notes.iter().all(|n| n.starts_with("couldn't")) {
            return;
        }
        assert!(notes.iter().any(|n| n.starts_with("cloned node_modules") && n.contains("1 links into it pointed at this worktree instead")), "{notes:?}");
        assert_eq!(std::fs::read_link(sandbox.path.join("node_modules/b")).unwrap(), sandbox.path.join("packages/b"), "never through to the checkout");
        assert!(sandbox.path.join("node_modules/x/index.js").is_file(), "the rest cloned");
        assert_eq!(std::fs::read_link(repo.join("node_modules/b")).unwrap(), repo.join("packages/b"), "the checkout's own link as it was");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_checkouts_node_modules_is_told_empty_stale_or_sound() {
        let dir = scratch("source-state");
        let modules = dir.join("node_modules");
        std::fs::create_dir_all(&modules).unwrap();
        std::fs::write(dir.join("package-lock.json"), r#"{"lockfileVersion":3,"packages":{"":{"name":"site"},"node_modules/react":{"version":"19.0.0"}}}"#).unwrap();
        assert_eq!(source_state(&modules, &dir), SourceState::Empty, "an install cut short");
        std::fs::create_dir_all(modules.join("react")).unwrap();
        std::fs::write(modules.join(".package-lock.json"), r#"{"packages":{"node_modules/react":{"version":"18.3.1"}}}"#).unwrap();
        assert_eq!(source_state(&modules, &dir), SourceState::Stale, "installed for another lockfile");
        std::fs::write(modules.join(".package-lock.json"), r#"{"packages":{"node_modules/react":{"version":"19.0.0"}}}"#).unwrap();
        assert_eq!(source_state(&modules, &dir), SourceState::Sound);
        assert_eq!(npm_installed_for_lockfile(&dir), Some(true));
        std::fs::remove_file(dir.join("package-lock.json")).unwrap();
        assert_eq!(source_state(&modules, &dir), SourceState::Sound, "no npm lockfile to tell by: what is there is used");
        assert_eq!(npm_installed_for_lockfile(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_clone_that_fails_leaves_the_worktree_as_it_was() {
        if !CAN_CLONE {
            return;
        }
        let (repo, home) = (js_repo(), scratch("seed-fail"));
        install(&repo);
        let sandbox = create(&repo, &home, "t1-a", "x").unwrap();
        // `.next` is a file here: `.next/cache` can't be made.
        std::fs::write(sandbox.path.join(".next"), "not a folder").unwrap();
        let notes = seed_dependencies(&sandbox.path);
        assert!(notes.iter().any(|n| n.starts_with("couldn't clone .next/cache")), "{notes:?}");
        assert_eq!(std::fs::read_to_string(sandbox.path.join(".next")).unwrap(), "not a folder");
        // The worktree works on: its branch, its files.
        assert_eq!(git(&sandbox.path, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap(), sandbox.branch);
        assert!(sandbox.path.join("package.json").is_file());
        let leftovers: Vec<_> = std::fs::read_dir(&sandbox.path).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("equipe-seed")).collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn idle_worktrees_give_back_their_builds_and_finished_ones_go() {
        let repo = repo();
        let home = scratch("tidy-home");
        let working = create(&repo, &home, "t1-a", "x").unwrap();
        let waiting = create(&repo, &home, "t2-b", "x").unwrap();
        let landed = create(&repo, &home, "t3-c", "x").unwrap();
        let unsaved = create(&repo, &home, "t4-d", "x").unwrap();
        for s in [&working, &waiting, &landed, &unsaved] {
            std::fs::create_dir_all(s.path.join("target/debug")).unwrap();
            std::fs::write(s.path.join("target/debug/app"), "binary").unwrap();
        }
        // An untracked target/ isn't a change worth keeping, but this is.
        std::fs::write(unsaved.path.join(".gitignore"), "target\n").unwrap();
        for s in [&working, &waiting, &landed] {
            std::fs::write(s.path.join(".gitignore"), "target\n").unwrap();
            git(&s.path, &["add", "-A"]).unwrap();
            git(&s.path, &["commit", "-q", "-m", "ignore builds"]).unwrap();
        }
        // Untouched for an hour: past the wait for a clean one, not a dirty one.
        for s in [&landed, &unsaved] {
            age(&s.path, 3_600);
        }

        let done = tidy(&home, std::slice::from_ref(&working.path), std::slice::from_ref(&waiting.path));
        assert!(working.path.join("target/debug/app").exists(), "the one at work keeps everything");
        assert!(waiting.path.exists() && !waiting.path.join("target").exists(), "kept, its build given back");
        assert!(!landed.path.exists(), "no ticket keeps it: gone");
        assert!(git(&repo, &["rev-parse", "--verify", "-q", &landed.branch]).is_ok(), "its branch stays");
        assert!(unsaved.path.exists() && !unsaved.path.join("target").exists(), "uncommitted work stays a day");
        assert_eq!(done.len(), 4, "{done:?}");
        assert!(tidy(&home, std::slice::from_ref(&working.path), std::slice::from_ref(&waiting.path)).is_empty(), "nothing more");
    }

    /// Make worktree (or folder) `path` look untouched for `secs`: its
    /// entries and its git index, as [`last_touched`] reads them.
    fn age(path: &Path, secs: u64) {
        let then = std::time::SystemTime::now() - Duration::from_secs(secs);
        let entries = std::fs::read_dir(path).unwrap().flatten().map(|e| e.path());
        let index = admin_dir(path).map(|a| a.join("index")).filter(|i| i.exists());
        for p in entries.chain(index).chain([path.to_owned()]) {
            std::fs::File::open(&p).unwrap().set_modified(then).unwrap();
        }
    }

    #[test]
    fn a_leftover_worktree_goes_once_untouched_even_dirty_or_locked_but_not_what_a_member_made() {
        let repo = repo();
        let home = scratch("tidy-leftovers");
        let dirty_old = create(&repo, &home, "t5-a", "x").unwrap();
        let dirty_fresh = create(&repo, &home, "t6-b", "x").unwrap();
        let locked_old = create(&repo, &home, "t7-c", "x").unwrap();
        let locked_fresh = create(&repo, &home, "t8-d", "x").unwrap();
        for s in [&dirty_old, &dirty_fresh] {
            std::fs::write(s.path.join("DRAFT.md"), "unsaved\n").unwrap();
        }
        // As a `git worktree add` stopped half-way leaves them.
        for s in [&locked_old, &locked_fresh] {
            std::fs::write(admin_dir(&s.path).unwrap().join("locked"), "initializing\n").unwrap();
        }
        let worktrees = worktrees_of(&repo, &home);
        // A half-made add with no `.git` yet, and an empty one.
        std::fs::create_dir_all(worktrees.join("t12-x/outputs")).unwrap();
        std::fs::create_dir_all(worktrees.join("t558-shots")).unwrap();
        // What a member made under worktrees/ is never touched, however old.
        let member = home.join("worktrees").join("t1188-mcp");
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::write(member.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::create_dir_all(worktrees.join("notes")).unwrap();
        age(&dirty_old.path, 25 * 3_600);
        age(&dirty_fresh.path, 3_600);
        age(&locked_old.path, 2 * 3_600);
        age(&locked_fresh.path, 60);
        for dir in [worktrees.join("t12-x"), worktrees.join("t558-shots"), member.join("src"), member.clone(), worktrees.join("notes")] {
            age(&dir, 3 * 86_400);
        }

        let done = tidy(&home, &[], &[]);
        assert!(!dirty_old.path.exists(), "dirty, untouched a day: gone {done:?}");
        assert!(git(&repo, &["rev-parse", "--verify", "-q", &dirty_old.branch]).is_ok(), "its branch stays");
        assert!(done.iter().any(|l| l.contains("t5-a") && l.contains("uncommitted")), "{done:?}");
        assert!(dirty_fresh.path.join("DRAFT.md").exists(), "dirty, touched an hour ago: stays");
        assert!(!locked_old.path.exists(), "locked half-made, untouched two hours: gone {done:?}");
        assert!(locked_fresh.path.exists(), "an add may still be at it");
        assert!(!worktrees.join("t12-x").exists() && !worktrees.join("t558-shots").exists(), "{done:?}");
        assert!(member.join("src/main.rs").exists() && worktrees.join("notes").exists(), "{done:?}");
        let listed = git(&repo, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(!listed.contains("t5-a") && !listed.contains("t7-c"), "pruned from git's list too: {listed}");
        // Kept by a ticket: stays, however old and dirty.
        age(&dirty_fresh.path, 3 * 86_400);
        assert!(tidy(&home, &[], std::slice::from_ref(&dirty_fresh.path)).is_empty());
        assert!(dirty_fresh.path.exists());
    }

    #[test]
    fn an_idle_worktree_gives_back_its_next_build_too() {
        let repo = repo();
        let home = scratch("tidy-next");
        let site = create(&repo, &home, "t9-site", "x").unwrap();
        std::fs::create_dir_all(site.path.join(".next/cache")).unwrap();
        std::fs::write(site.path.join(".next/cache/blob"), "x").unwrap();
        let done = tidy(&home, &[], std::slice::from_ref(&site.path));
        assert!(site.path.join("README.md").exists() && !site.path.join(".next").exists(), "{done:?}");
    }

    /// A squad home (`…/squads/acme/home`) with outputs of three tickets.
    fn squad_home() -> PathBuf {
        let dir = scratch("squad").join("squads").join("acme").join("home");
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        git(&dir, &["config", "user.name", "Test"]).unwrap();
        git(&dir, &["config", "user.email", "test@example.com"]).unwrap();
        for folder in ["outputs/T-1 brief", "outputs/T-12 site", "outputs/T-12", "outputs/T-123 other", "outputs/shared", "notes"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
            std::fs::write(dir.join(folder).join("a.md"), "a\n").unwrap();
        }
        std::fs::write(dir.join("outputs/T-5.md"), "md").unwrap();
        // As a squad's folder is made: what tasks hand over as pictures stays out of git.
        std::fs::write(dir.join(crate::design::captures::OUTPUTS.ignore_path), crate::design::captures::OUTPUTS.with_block("")).unwrap();
        std::fs::write(dir.join("README.md"), "home\n").unwrap();
        git(&dir, &["add", "-A"]).unwrap();
        git(&dir, &["commit", "-q", "-m", "init"]).unwrap();
        dir
    }

    /// Every file a checkout holds, from its top, `.git` left out.
    fn files(dir: &Path) -> Vec<String> {
        fn walk(dir: &Path, top: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.file_name().is_some_and(|n| n == ".git") {
                    continue;
                }
                if p.is_dir() {
                    walk(&p, top, out);
                } else {
                    out.push(p.strip_prefix(top).unwrap().to_string_lossy().into_owned());
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }

    #[test]
    fn a_squad_homes_worktree_leaves_out_other_tickets_outputs_and_only_its_own() {
        let home_repo = squad_home();
        let all = files(&home_repo);
        let home = scratch("sparse-home");
        let sandbox = create_after(&home_repo, &home, "t12-1", "writer", &[], &home_patterns(&[12, 1])).unwrap();
        assert!(is_sparse(&sandbox.path));
        assert_eq!(
            files(&sandbox.path),
            ["README.md", "notes/a.md", "outputs/.gitignore", "outputs/T-1 brief/a.md", "outputs/T-12 site/a.md", "outputs/T-12/a.md", "outputs/T-5.md", "outputs/shared/a.md"]
        );
        assert_eq!(git(&sandbox.path, &["status", "--porcelain"]).unwrap(), "", "nothing left out reads as deleted");

        // The member writes its own outputs, and one into another ticket's folder.
        std::fs::write(sandbox.path.join("outputs/T-12 site/b.md"), "b\n").unwrap();
        std::fs::create_dir_all(sandbox.path.join("outputs/T-123 other")).unwrap();
        std::fs::write(sandbox.path.join("outputs/T-123 other/note.md"), "n\n").unwrap();
        sandbox.commit_all("work").unwrap().unwrap();
        let changed = git(&home_repo, &["diff", "--name-status", &format!("{}..{}", sandbox.base, sandbox.branch)]).unwrap();
        assert_eq!(changed, "A\toutputs/T-12 site/b.md\nA\toutputs/T-123 other/note.md", "no deletions of what was left out");

        // The home's own checkout and config are whole.
        assert_eq!(files(&home_repo), all);
        assert!(!is_sparse(&home_repo));
        assert!(git(&home_repo, &["config", "--local", "--get", "core.sparseCheckout"]).is_err());
        assert_eq!(git(&home_repo, &["status", "--porcelain"]).unwrap(), "");
        // Another worktree of it, made the plain way, is whole too.
        let plain = create(&home_repo, &home, "t2-2", "writer").unwrap();
        assert!(!is_sparse(&plain.path));
        assert_eq!(files(&plain.path), all);

        // Accepted: only its changes land, every other output stays on main.
        merge_into_main(&home_repo, &sandbox.branch, "accept T-12").unwrap();
        let mut now = all.clone();
        now.extend(["outputs/T-12 site/b.md".to_owned(), "outputs/T-123 other/note.md".to_owned()]);
        now.sort();
        assert_eq!(files(&home_repo), now);
        let on_main = git(&home_repo, &["-c", "core.quotepath=off", "ls-tree", "-r", "--name-only", "main"]).unwrap();
        assert_eq!(on_main.lines().count(), now.len(), "{on_main}");

        // Checked out again later: sparse again.
        sandbox.remove_worktree().unwrap();
        let again = resume(&home_repo, &home, "t12-3", &sandbox.branch, &sandbox.base, &home_patterns(&[12])).unwrap();
        assert!(again.path.join("outputs/T-12 site/b.md").exists() && !again.path.join("outputs/T-1 brief").exists());
    }

    #[test]
    fn only_a_squad_homes_worktrees_are_ever_sparse() {
        let repo = repo();
        std::fs::create_dir_all(repo.join("outputs/T-3 x")).unwrap();
        std::fs::write(repo.join("outputs/T-3 x/a.md"), "a\n").unwrap();
        git(&repo, &["add", "-A"]).unwrap();
        git(&repo, &["commit", "-q", "-m", "outputs"]).unwrap();
        let sandbox = create_after(&repo, &scratch("code-home"), "t4-1", "dev", &[], &home_patterns(&[4])).unwrap();
        assert!(!is_sparse(&sandbox.path));
        assert!(sandbox.path.join("outputs/T-3 x/a.md").exists());
    }

    #[test]
    fn a_ticket_named_folder_is_t_digits_dash() {
        assert!(is_ticket_named("t12-x") && is_ticket_named("t558-shots") && is_ticket_named("t1-6ad3"));
        assert!(!is_ticket_named("t1188") && !is_ticket_named("src") && !is_ticket_named("t-1") && !is_ticket_named("tx1-a") && !is_ticket_named("T12-a"));
    }

    #[test]
    fn a_squad_homes_worktrees_are_named_by_its_squad() {
        assert_eq!(folder_name(Path::new("/h/.equipe/squads/acme/home")), "acme.home");
        assert_eq!(folder_name(Path::new("/code/site")), "site");
        assert_eq!(folder_name(Path::new("/code/home")), "home");
    }

    #[test]
    fn finds_the_repository_root_from_a_subdirectory() {
        let repo = repo();
        std::fs::create_dir_all(repo.join("a/b")).unwrap();
        let root = repo_root(&repo.join("a/b")).unwrap();
        assert_eq!(root.canonicalize().unwrap(), repo.canonicalize().unwrap());
    }

    #[test]
    fn a_worktree_removed_where_it_is_goes_with_what_is_in_it_and_its_branch_stays() {
        let repo = repo();
        let home = scratch("rm-home");
        let sandbox = create(&repo, &home, "t7-x", "dev").unwrap();
        std::fs::write(sandbox.path.join("WIP.md"), "half").unwrap();
        remove_at(&sandbox.path).unwrap();
        assert!(!sandbox.path.exists());
        assert!(!git(&repo, &["branch", "--list", &sandbox.branch]).unwrap().is_empty(), "its branch stays");
        assert!(!git(&repo, &["worktree", "list"]).unwrap().contains("t7-x"), "git forgot it");
        // A folder that isn't a worktree goes as a folder.
        let plain = home.join("worktrees").join("x").join("t8-y");
        std::fs::create_dir_all(plain.join("src")).unwrap();
        remove_at(&plain).unwrap();
        assert!(!plain.exists());
    }

    #[test]
    fn a_branch_whose_worktree_was_removed_can_be_checked_out_again() {
        let repo = repo();
        let home = scratch("home");
        let sandbox = create(&repo, &home, "t5", "frontend").unwrap();
        std::fs::write(sandbox.path.join("A.md"), "a").unwrap();
        sandbox.commit_all("a").unwrap();
        assert!(sandbox.has_commits());
        sandbox.remove_worktree().unwrap();
        let again = resume(&repo, &home, "t5-again", &sandbox.branch, &sandbox.base, &[]).unwrap();
        assert_eq!(std::fs::read_to_string(again.path.join("A.md")).unwrap(), "a");
        assert_eq!(again.branch, "equipe/frontend-t5");
    }

    #[test]
    fn a_command_that_never_ends_is_stopped_at_its_time_with_what_it_started() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & sleep 30"]);
        let started = std::time::Instant::now();
        let err = output_within(command, Duration::from_millis(300)).unwrap_err();
        assert!(err.contains("took more than"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        let mut quick = Command::new("echo");
        quick.arg("hi");
        assert_eq!(String::from_utf8_lossy(&output_within(quick, Duration::from_secs(10)).unwrap().stdout), "hi\n");
    }

    /// What another process holds of a command's pipe — an ssh master a push
    /// left running — doesn't keep the command going once it has exited: here
    /// its own child in the background, holding standard output open for half
    /// a minute.
    #[cfg(unix)]
    #[test]
    fn a_command_is_done_when_it_exits_even_if_something_else_holds_its_output_open() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & echo $!"]);
        let started = std::time::Instant::now();
        let out = output_within(command, Duration::from_secs(20)).unwrap();
        let elapsed = started.elapsed();
        let holder = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if let Ok(pid) = holder.parse::<libc::pid_t>() {
            // SAFETY: a signal to the `sleep` this test started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(out.status.success());
        assert!(!holder.is_empty(), "what it printed before it exited is kept");
        assert!(elapsed < Duration::from_secs(10), "waited on the holder: {elapsed:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_command_past_its_time_is_asked_to_stop_before_it_is_killed() {
        // git removes its lock files when terminated, never when killed.
        let dir = scratch("terminated");
        let said = dir.join("cleaned-up");
        let mut command = Command::new("sh");
        command.args(["-c", &format!("trap 'echo yes > \"{}\"; exit 1' TERM; sleep 30 & wait", said.display())]);
        let err = output_within(command, Duration::from_millis(300)).unwrap_err();
        assert!(err.contains("took more than"), "{err}");
        assert_eq!(std::fs::read_to_string(&said).unwrap_or_default().trim(), "yes", "it cleaned up after itself");
    }

    #[test]
    fn the_merged_sweep_answers_anew_when_main_or_a_branch_moves() {
        let repo = repo();
        let home = scratch("sweep-home");
        let made = |id: &str, file: &str| {
            let s = create(&repo, &home, id, "dev").unwrap();
            std::fs::write(s.path.join(file), "x\n").unwrap();
            s.commit_all(id).unwrap();
            s.remove_worktree().unwrap();
            s.branch
        };
        let (one, two) = (made("t1", "A.md"), made("t2", "B.md"));
        let mut cache = MergedCache::default();
        let both = [one.clone(), two.clone(), "equipe/gone".to_owned()];
        assert_eq!(cache.merged(&repo, &both), [Some(false), Some(false), None]);
        assert_eq!(cache.len(), 2);
        // Main takes one: both are asked again (main moved), and the answers change.
        merge_into_main(&repo, &one, "merge t1").unwrap();
        assert_eq!(cache.merged(&repo, &both), [Some(true), Some(false), None]);
        // Nothing moved: the remembered answers, the same.
        assert_eq!(cache.merged(&repo, &both), [Some(true), Some(false), None]);
        // Outside a repository: nothing can be told.
        assert_eq!(cache.merged(&scratch("not-a-repo"), &both[..1]), [None]);
    }

    #[test]
    fn a_branch_with_nothing_left_to_bring_counts_as_merged() {
        let repo = repo();
        let home = scratch("nothing-home");
        let branch = |name: &str, file: &str, text: &str| {
            let s = create(&repo, &home, name, "frontend").unwrap();
            std::fs::write(s.path.join(file), text).unwrap();
            s.commit_all(name).unwrap();
            s.remove_worktree().unwrap();
            s.branch
        };
        // Work of its own: not merged until it is.
        let real = branch("t1", "A.md", "a\n");
        assert_eq!(is_merged(&repo, &real), Ok(false));
        // In main already: an ancestor.
        merge_into_main(&repo, &real, "merge t1").unwrap();
        assert_eq!(is_merged(&repo, &real), Ok(true));
        // A branch that changed something and changed it back: +0 −0, not an ancestor.
        let s = create(&repo, &home, "t2", "frontend").unwrap();
        std::fs::write(s.path.join("B.md"), "b\n").unwrap();
        s.commit_all("add b").unwrap();
        std::fs::remove_file(s.path.join("B.md")).unwrap();
        s.commit_all("drop b").unwrap();
        s.remove_worktree().unwrap();
        assert!(git(&repo, &["merge-base", "--is-ancestor", &s.branch, "main"]).is_err());
        assert_eq!(is_merged(&repo, &s.branch), Ok(true), "merging it would change nothing");
        // Its change landed on main another way (cherry-picked, squashed).
        let picked = branch("t3", "C.md", "c\n");
        git(&repo, &["cherry-pick", &picked]).unwrap();
        assert_eq!(is_merged(&repo, &picked), Ok(true));
        // …and merging one makes no commit.
        let tip = git(&repo, &["rev-parse", "main"]).unwrap();
        merge_into_main(&repo, &s.branch, "merge t2").unwrap();
        assert_eq!(git(&repo, &["rev-parse", "main"]).unwrap(), tip);
        // A conflict is not "nothing".
        let theirs = branch("t4", "README.md", "theirs\n");
        std::fs::write(repo.join("README.md"), "ours\n").unwrap();
        git(&repo, &["commit", "-qam", "ours"]).unwrap();
        assert_eq!(is_merged(&repo, &theirs), Ok(false));
    }

    #[test]
    fn refuses_to_work_outside_a_repository() {
        assert!(repo_root(&scratch("plain")).unwrap_err().contains("not inside a git repository"));
    }

    #[test]
    fn changes_land_on_a_branch_and_leave_the_checkout_alone() {
        let repo = repo();
        let sandbox = create(&repo, &scratch("home"), "t1", "try").unwrap();
        assert!(sandbox.path.join("README.md").exists());

        std::fs::write(sandbox.path.join("README.md"), "hello\nworld\n").unwrap();
        let sha = sandbox.commit_all("equipe try: say world").unwrap();
        assert!(sha.is_some());
        assert!(sandbox.diff_stat().unwrap().contains("README.md"));

        sandbox.remove_worktree().unwrap();
        assert!(!sandbox.path.exists());
        // The branch carries the change; the user's checkout does not.
        assert_eq!(git(&repo, &["show", "equipe/try-t1:README.md"]).unwrap(), "hello\nworld");
        assert_eq!(std::fs::read_to_string(repo.join("README.md")).unwrap(), "hello\n");
        assert_eq!(git(&repo, &["status", "--porcelain"]).unwrap(), "");
    }

    #[test]
    fn new_files_are_committed_too() {
        let repo = repo();
        let sandbox = create(&repo, &scratch("home"), "t2", "try").unwrap();
        std::fs::write(sandbox.path.join("NEW.md"), "new\n").unwrap();
        assert!(sandbox.commit_all("add").unwrap().is_some());
        sandbox.remove_worktree().unwrap();
        assert_eq!(git(&repo, &["show", "equipe/try-t2:NEW.md"]).unwrap(), "new");
    }

    #[test]
    fn a_run_that_changed_nothing_leaves_no_branch_behind() {
        let repo = repo();
        let sandbox = create(&repo, &scratch("home"), "t3", "try").unwrap();
        assert_eq!(sandbox.commit_all("nothing").unwrap(), None);
        sandbox.discard().unwrap();
        assert!(git(&repo, &["rev-parse", "--verify", "-q", "equipe/try-t3"]).is_err());
    }

    #[test]
    fn commits_even_without_a_configured_identity() {
        let repo = repo();
        let sandbox = create(&repo, &scratch("home"), "t4", "try").unwrap();
        git(&repo, &["config", "--unset", "user.email"]).unwrap();
        git(&repo, &["config", "--unset", "user.name"]).unwrap();
        std::fs::write(sandbox.path.join("README.md"), "changed\n").unwrap();
        let result = sandbox.commit_all("no identity");
        // Either the global identity or the fallback must have made the commit.
        assert!(matches!(result, Ok(Some(_))), "{result:?}");
    }

    /// A finished ticket's branch, with `file` written on it.
    fn finished(repo: &Path, home: &Path, id: &str, file: &str, text: &str) -> String {
        let sandbox = create(repo, home, id, "dev").unwrap();
        std::fs::write(sandbox.path.join(file), text).unwrap();
        sandbox.commit_all(id).unwrap();
        sandbox.remove_worktree().unwrap();
        sandbox.branch
    }

    #[test]
    fn a_ticket_starts_with_the_unmerged_work_it_depends_on() {
        let repo = repo();
        let home = scratch("home");
        let one = finished(&repo, &home, "t1", "ONE.md", "one\n");
        let two = finished(&repo, &home, "t2", "TWO.md", "two\n");
        let after = [("T-1".to_owned(), one), ("T-2".to_owned(), two)];
        let sandbox = create_after(&repo, &home, "t3", "dev", &after, &[]).unwrap();
        assert_eq!(std::fs::read_to_string(sandbox.path.join("ONE.md")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(sandbox.path.join("TWO.md")).unwrap(), "two\n");
        // Its own change is what it shows, not the work it started from.
        assert!(!sandbox.has_commits());
        std::fs::write(sandbox.path.join("THREE.md"), "three\n").unwrap();
        sandbox.commit_all("three").unwrap();
        assert_eq!(sandbox.diff_stat().unwrap().matches('|').count(), 1, "{}", sandbox.diff_stat().unwrap());
        // main is untouched.
        assert!(!repo.join("ONE.md").exists());
    }

    #[test]
    fn work_already_in_head_or_gone_is_skipped() {
        let repo = repo();
        let home = scratch("home");
        let one = finished(&repo, &home, "t1", "ONE.md", "one\n");
        merge_into_main(&repo, &one, "merge").unwrap();
        let after = [("T-1".to_owned(), one), ("T-9".to_owned(), "equipe/gone-t9".to_owned())];
        let sandbox = create_after(&repo, &home, "t2", "dev", &after, &[]).unwrap();
        assert_eq!(sandbox.base, git(&repo, &["rev-parse", "main"]).unwrap());
    }

    #[test]
    fn dependencies_that_conflict_stop_the_start_and_leave_nothing() {
        let repo = repo();
        let home = scratch("home");
        let one = finished(&repo, &home, "t1", "README.md", "one\n");
        let two = finished(&repo, &home, "t2", "README.md", "two\n");
        let after = [("T-1".to_owned(), one), ("T-2".to_owned(), two)];
        let err = create_after(&repo, &home, "t3", "dev", &after, &[]).unwrap_err();
        assert!(err.contains("T-2") && err.contains("README.md"), "{err}");
        assert!(git(&repo, &["rev-parse", "--verify", "-q", "equipe/dev-t3"]).is_err());
        assert!(!home.join("worktrees").join(repo.file_name().unwrap()).join("t3").exists());
    }

    #[test]
    fn accepted_work_merges_into_the_checked_out_main() {
        let repo = repo();
        let home = scratch("home");
        let one = finished(&repo, &home, "t1", "ONE.md", "one\n");
        // The person's own uncommitted change stays where it is.
        std::fs::write(repo.join("NOTES.md"), "mine\n").unwrap();
        assert!(!is_merged(&repo, &one).unwrap());
        assert_eq!(merge_into_main(&repo, &one, "equipe: merge T-1").unwrap(), "main");
        assert!(is_merged(&repo, &one).unwrap());
        assert_eq!(std::fs::read_to_string(repo.join("ONE.md")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(repo.join("NOTES.md")).unwrap(), "mine\n");
        assert_eq!(git(&repo, &["status", "--porcelain"]).unwrap(), "?? NOTES.md");
        assert_eq!(git(&repo, &["log", "-1", "--format=%s%n%P"]).unwrap().lines().nth(1).unwrap().split(' ').count(), 2);
        // Merging again does nothing.
        let head = git(&repo, &["rev-parse", "main"]).unwrap();
        merge_into_main(&repo, &one, "again").unwrap();
        assert_eq!(git(&repo, &["rev-parse", "main"]).unwrap(), head);
    }

    /// Set `repo` up to sign its commits with a fresh ssh key, trusted for
    /// `git verify-commit`; returns the private key's path.
    #[cfg(unix)]
    fn signing(repo: &Path) -> PathBuf {
        let keys = scratch("keys");
        let key = keys.join("signing");
        let made = std::process::Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "test", "-f"]).arg(&key).status().unwrap();
        assert!(made.success());
        let public = std::fs::read_to_string(keys.join("signing.pub")).unwrap();
        std::fs::write(keys.join("allowed"), format!("test@example.com {public}")).unwrap();
        for (name, value) in [
            ("gpg.format", "ssh".to_owned()),
            ("user.signingkey", key.to_string_lossy().into_owned()),
            ("gpg.ssh.allowedSignersFile", keys.join("allowed").to_string_lossy().into_owned()),
            ("commit.gpgsign", "true".to_owned()),
        ] {
            git(repo, &["config", name, &value]).unwrap();
        }
        key
    }

    #[cfg(unix)]
    #[test]
    fn a_repository_that_asks_for_signed_commits_gets_signed_merges() {
        let repo = repo();
        let home = scratch("home");
        let one = finished(&repo, &home, "t1", "ONE.md", "one\n");
        signing(&repo);
        merge_into_main(&repo, &one, "equipe: merge T-1").unwrap();
        git(&repo, &["verify-commit", "main"]).unwrap();
        assert_eq!(git(&repo, &["log", "-1", "--format=%P", "main"]).unwrap().split(' ').count(), 2);
        // A file committed straight onto main is signed too.
        commit_file_on_main(&repo, "docs/plan.md", b"plan\n", "plan").unwrap();
        git(&repo, &["verify-commit", "main"]).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_signature_that_cant_be_made_stops_the_merge() {
        let repo = repo();
        let home = scratch("home");
        let one = finished(&repo, &home, "t1", "ONE.md", "one\n");
        let key = signing(&repo);
        std::fs::remove_file(&key).unwrap();
        let head = git(&repo, &["rev-parse", "main"]).unwrap();
        let err = merge_into_main(&repo, &one, "merge").unwrap_err();
        assert!(err.contains("commit.gpgsign") && err.contains("couldn't be signed"), "{err}");
        assert_eq!(git(&repo, &["rev-parse", "main"]).unwrap(), head, "nothing lands unsigned");
        assert!(commit_file_on_main(&repo, "docs/plan.md", b"plan\n", "plan").unwrap_err().contains("couldn't be signed"));
        assert_eq!(git(&repo, &["rev-parse", "main"]).unwrap(), head);
    }

    #[test]
    fn a_repository_that_doesnt_ask_for_signed_commits_merges_unsigned() {
        let repo = repo();
        let home = scratch("home");
        let one = finished(&repo, &home, "t1", "ONE.md", "one\n");
        // A key configured but signing not asked for: no signature, as before.
        git(&repo, &["config", "user.signingkey", "/nonexistent/key"]).unwrap();
        git(&repo, &["config", "gpg.format", "ssh"]).unwrap();
        let signs_globally = wants_signed(&repo).unwrap();
        merge_into_main(&repo, &one, "merge").unwrap();
        if !signs_globally {
            assert_eq!(git(&repo, &["log", "-1", "--format=%G?", "main"]).unwrap(), "N");
        }
        git(&repo, &["config", "commit.gpgsign", "false"]).unwrap();
        let two = finished(&repo, &home, "t2", "TWO.md", "two\n");
        merge_into_main(&repo, &two, "merge").unwrap();
        assert_eq!(git(&repo, &["log", "-1", "--format=%G?", "main"]).unwrap(), "N");
        let three = finished(&repo, &home, "t3", "THREE.md", "three\n");
        git(&repo, &["config", "commit.gpgsign", "maybe"]).unwrap();
        assert!(merge_into_main(&repo, &three, "merge").unwrap_err().contains("commit.gpgsign"));
    }

    #[test]
    fn main_moves_even_when_nothing_has_it_checked_out() {
        let repo = repo();
        let home = scratch("home");
        let one = finished(&repo, &home, "t1", "ONE.md", "one\n");
        git(&repo, &["checkout", "-q", "-b", "elsewhere"]).unwrap();
        merge_into_main(&repo, &one, "merge").unwrap();
        assert_eq!(git(&repo, &["show", "main:ONE.md"]).unwrap(), "one");
        assert!(!repo.join("ONE.md").exists(), "the checkout on another branch stays as it was");
    }

    #[test]
    fn a_conflicting_merge_changes_nothing() {
        let repo = repo();
        let home = scratch("home");
        let one = finished(&repo, &home, "t1", "README.md", "one\n");
        std::fs::write(repo.join("README.md"), "main moved\n").unwrap();
        git(&repo, &["commit", "-q", "-am", "main moved"]).unwrap();
        let head = git(&repo, &["rev-parse", "main"]).unwrap();
        let err = merge_into_main(&repo, &one, "merge").unwrap_err();
        assert!(err.contains("README.md") && err.contains("nothing was merged"), "{err}");
        assert_eq!(git(&repo, &["rev-parse", "main"]).unwrap(), head);
        assert_eq!(git(&repo, &["status", "--porcelain"]).unwrap(), "");
    }

    #[test]
    fn a_checkout_whose_changes_would_be_overwritten_refuses_the_merge() {
        let repo = repo();
        let home = scratch("home");
        let one = finished(&repo, &home, "t1", "README.md", "one\n");
        std::fs::write(repo.join("README.md"), "mine\n").unwrap();
        let head = git(&repo, &["rev-parse", "main"]).unwrap();
        assert!(merge_into_main(&repo, &one, "merge").unwrap_err().contains("nothing was merged"));
        assert_eq!(git(&repo, &["rev-parse", "main"]).unwrap(), head);
        assert_eq!(std::fs::read_to_string(repo.join("README.md")).unwrap(), "mine\n");
    }

    #[test]
    fn a_project_with_no_remote_has_nothing_to_push_to() {
        let repo = repo();
        assert!(!has_origin(&repo));
        assert_eq!(push_main(&repo).unwrap_err(), NO_ORIGIN);
    }

    #[test]
    fn main_is_pushed_to_origin() {
        let repo = repo();
        let remote = scratch("remote");
        git(&remote, &["init", "-q", "--bare"]).unwrap();
        git(&repo, &["remote", "add", "origin", &remote.to_string_lossy()]).unwrap();
        let one = finished(&repo, &scratch("home"), "t1", "ONE.md", "one\n");
        merge_into_main(&repo, &one, "merge").unwrap();
        push_main(&repo).unwrap();
        assert_eq!(git(&remote, &["rev-parse", "main"]).unwrap(), git(&repo, &["rev-parse", "main"]).unwrap());
    }

    /// A repository pushed to a bare origin, and a second clone of that origin
    /// that has pushed `file` (holding `text`) since — as a release pushed from
    /// another checkout moves origin's main on.
    fn behind_origin(file: &str, text: &str) -> (PathBuf, PathBuf) {
        let repo = repo();
        let remote = scratch("remote");
        git(&remote, &["init", "-q", "--bare", "-b", "main"]).unwrap();
        git(&repo, &["remote", "add", "origin", &remote.to_string_lossy()]).unwrap();
        push_main(&repo).unwrap();
        let other = scratch("other");
        git(&other, &["clone", "-q", &remote.to_string_lossy(), "."]).unwrap();
        git(&other, &["config", "user.name", "Other"]).unwrap();
        git(&other, &["config", "user.email", "other@example.com"]).unwrap();
        std::fs::write(other.join(file), text).unwrap();
        git(&other, &["add", "-A"]).unwrap();
        git(&other, &["commit", "-q", "-m", "elsewhere"]).unwrap();
        git(&other, &["push", "-q", "origin", "main"]).unwrap();
        (repo, remote)
    }

    #[test]
    fn main_behind_origin_takes_origins_work_in_with_a_merge_and_is_pushed() {
        let (repo, remote) = behind_origin("THEIRS.md", "theirs\n");
        let theirs = git(&remote, &["rev-parse", "main"]).unwrap();
        let one = finished(&repo, &scratch("home"), "t1", "ONE.md", "one\n");
        let main = merge_into_main(&repo, &one, "merge").unwrap();
        let ours = git(&repo, &["rev-parse", &main]).unwrap();
        push_main(&repo).unwrap();
        let now = git(&repo, &["rev-parse", "main"]).unwrap();
        assert_eq!(git(&remote, &["rev-parse", "main"]).unwrap(), now);
        // A merge commit over both, never a rebase: our commits keep their ids.
        let parents = git(&repo, &["rev-list", "--parents", "-n", "1", &now]).unwrap();
        assert!(parents.contains(&ours) && parents.contains(&theirs), "{parents}");
        assert_eq!(git(&repo, &["show", "main:THEIRS.md"]).unwrap(), "theirs");
    }

    #[test]
    fn main_that_conflicts_with_origin_stays_here_and_names_the_files() {
        let (repo, remote) = behind_origin("README.md", "theirs\n");
        let theirs = git(&remote, &["rev-parse", "main"]).unwrap();
        let one = finished(&repo, &scratch("home"), "t1", "README.md", "ours\n");
        merge_into_main(&repo, &one, "merge").unwrap();
        let ours = git(&repo, &["rev-parse", "main"]).unwrap();
        let err = push_main(&repo).unwrap_err();
        assert_eq!(conflicts_with_origin(&err), Some(vec!["README.md"]), "{err}");
        assert!(!err.contains("hint:"), "{err}");
        assert_eq!(git(&repo, &["rev-parse", "main"]).unwrap(), ours, "nothing changes here");
        assert_eq!(git(&remote, &["rev-parse", "main"]).unwrap(), theirs, "nor there");
    }

    // ── one landing at a time per repository ──

    #[test]
    fn five_landings_at_once_in_one_repository_all_land() {
        let repo = repo();
        let home = scratch("home");
        let branches: Vec<String> = (1..=5).map(|n| finished(&repo, &home, &format!("t{n}"), &format!("F{n}.md"), &format!("{n}\n"))).collect();
        // Each with equipe's own file written in the checkout meanwhile and
        // committed on main as its writers do: all of it in the same checkout at once.
        let landings: Vec<_> = branches
            .into_iter()
            .enumerate()
            .map(|(n, branch)| {
                let repo = repo.clone();
                std::thread::spawn(move || {
                    let own = format!("own-{n}.md");
                    std::fs::write(repo.join(&own), "own\n").unwrap();
                    let committed = commit_checkout_files_on_main(&repo, &repo, &[own], "own");
                    let merged = merge_into_main(&repo, &branch, &format!("merge {branch}"));
                    (committed, merged)
                })
            })
            .collect();
        for landing in landings {
            let (committed, merged) = landing.join().unwrap();
            assert_eq!(committed.map(|c| c.len()), Ok(1));
            assert_eq!(merged.as_deref(), Ok("main"));
        }
        for n in 1..=5 {
            assert_eq!(git(&repo, &["show", &format!("main:F{n}.md")]).unwrap(), n.to_string());
            assert_eq!(git(&repo, &["show", &format!("main:own-{}.md", n - 1)]).unwrap(), "own");
            assert!(repo.join(format!("F{n}.md")).exists(), "the checkout followed");
        }
        assert_eq!(git(&repo, &["status", "--porcelain"]).unwrap(), "", "nothing left half-staged");
    }

    #[test]
    fn a_checked_merge_main_moved_under_is_worked_out_again_unless_it_now_conflicts() {
        let repo = repo();
        let home = scratch("home");
        let one = finished(&repo, &home, "t1", "ONE.md", "one\n");
        let Prepared::Merge(merge) = prepare_merge(&repo, &one, "equipe: merge T-1").unwrap() else { panic!("a merge") };
        // Main moves on before it lands: another ticket landed meanwhile.
        let two = finished(&repo, &home, "t2", "TWO.md", "two\n");
        merge_into_main(&repo, &two, "merge t2").unwrap();
        assert!(land(&repo, &merge).unwrap_err().starts_with(MAIN_MOVED));
        let moved_to = git(&repo, &["rev-parse", "main"]).unwrap();
        assert_eq!(land_checked(&repo, &one, &merge).unwrap(), "main");
        assert!(is_merged(&repo, &one).unwrap());
        assert_eq!(git(&repo, &["rev-parse", "main^1"]).unwrap(), moved_to, "merged on the new main");
        assert_eq!(git(&repo, &["log", "-1", "--format=%s"]).unwrap(), "equipe: merge T-1", "with its message");
        // Main now changing what the branch changes: a real conflict merges nothing.
        let three = finished(&repo, &home, "t3", "README.md", "three\n");
        let Prepared::Merge(merge) = prepare_merge(&repo, &three, "merge t3").unwrap() else { panic!("a merge") };
        let four = finished(&repo, &home, "t4", "README.md", "four\n");
        merge_into_main(&repo, &four, "merge t4").unwrap();
        let before = git(&repo, &["rev-parse", "main"]).unwrap();
        assert!(land_checked(&repo, &three, &merge).unwrap_err().contains(" conflicts with "));
        assert_eq!(git(&repo, &["rev-parse", "main"]).unwrap(), before);
    }

    #[test]
    fn a_checkout_lock_held_a_moment_is_waited_for_and_one_left_long_ago_taken_away() {
        let repo = repo();
        let home = scratch("home");
        let lock = repo.join(".git").join("index.lock");
        // Left by a git that was killed, long ago.
        let one = finished(&repo, &home, "t1", "ONE.md", "one\n");
        std::fs::write(&lock, "").unwrap();
        std::fs::File::open(&lock).unwrap().set_modified(std::time::SystemTime::now() - STALE_CHECKOUT_LOCK - Duration::from_secs(60)).unwrap();
        merge_into_main(&repo, &one, "merge t1").unwrap();
        assert!(!lock.exists() && repo.join("ONE.md").exists());
        // Held by another git (the person's editor) for a moment: waited for.
        let two = finished(&repo, &home, "t2", "TWO.md", "two\n");
        std::fs::write(&lock, "").unwrap();
        let held = lock.clone();
        let other = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            std::fs::remove_file(held).unwrap();
        });
        merge_into_main(&repo, &two, "merge t2").unwrap();
        other.join().unwrap();
        assert!(repo.join("TWO.md").exists());
        assert_eq!(git(&repo, &["status", "--porcelain"]).unwrap(), "");
    }

    #[test]
    fn a_lock_another_git_holds_is_told_from_its_error_and_passes() {
        let err = "main is checked out in /p/site and couldn't move without touching its changes — nothing was merged (git merge -q --ff-only 1a2b failed: \
error: Unable to create '/p/site/.git/index.lock': File exists.\n\nAnother git process seems to be running in this repository)";
        assert_eq!(lock_held(err), Some(PathBuf::from("/p/site/.git/index.lock")));
        assert!(passing(err));
        assert!(passing("main moved on since the merge was worked out — nothing was merged"));
        assert!(passing("main is checked out in /p/site and couldn't move without touching its changes — nothing was merged (git merge -q --ff-only 1a2b failed: hint: Diverging branches can't be fast-forwarded, you need to either:)"));
        assert!(!passing("error: Your local changes to the following files would be overwritten by merge: app/styles/portfolio.css"));
        assert!(!passing("equipe/t1 conflicts with main in README.md — nothing was merged"));
    }
}
