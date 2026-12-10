//! The disk equipe writes to: how much room is left, what takes it, and what
//! equipe may give back (the shapes are [`equipe_protocol::disk`]).
//!
//! * [`probe`] — the free space of the tightest volume among `~/.equipe`, its
//!   worktrees and the squads' projects: one `statvfs` each, every minute or
//!   two, off the core loop. [`next_level`] turns it into a level, with room to
//!   spare before a level is left, so a disk on the edge doesn't flap.
//! * [`scan`] — what uses the space, among what equipe knows of: its members'
//!   worktrees (with their tickets' state and the build output in them), their
//!   build folders, equipe's own data, build output in the squads' project
//!   checkouts, and — to report only — the Mac's usual big caches. Bounded by a
//!   time budget; it never walks the whole disk.
//! * [`clean`] — gives back what a fresh look still says is safe, among the ids
//!   a screen asked for. Only under equipe's own folders, links never followed,
//!   a worktree only with nothing uncommitted (its branch stays).
//!
//! Each of them runs git or walks folders: never on the daemon's core loop
//! (`docs/INCIDENT-2026-10-16-daemon-hang.md`).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use equipe_protocol::disk::*;
use equipe_protocol::{TicketId, TicketStatus};

use crate::worktree::{GIT_TIMEOUT, git_command, output_within};

const GB: u64 = 1_000_000_000;
const MB: u64 = 1_000_000;

/// Under this much free, the disk is low — or under a tenth of it, if smaller.
pub const LOW_BELOW: u64 = 15 * GB;
pub const LOW_FRACTION: u64 = 10;
/// Under this much, builds fail soon: new build work waits — or under this
/// share of the disk, in percent, if smaller (a hosted team's 4 GB volume).
pub const CRITICAL_BELOW: u64 = 5 * GB;
pub const CRITICAL_PERCENT: u64 = 15;
/// Under this much, the disk is full — or under this share of it, in percent, if smaller.
pub const FULL_BELOW: u64 = GB;
pub const FULL_PERCENT: u64 = 5;
/// A level is left only past its threshold and this much more, in percent.
const LEAVE_MARGIN: u64 = 20;

/// Folder names that hold build output, rebuilt when wanted.
pub const BUILD_DIRS: [&str; 9] = ["target", "node_modules", ".next", "dist", "build", "DerivedData", ".turbo", ".build", ".gradle"];
/// How deep in a checkout build output is looked for (`packages/web/node_modules`).
const BUILD_DEPTH: usize = 3;
/// A member's build folder nobody built in for this long is stale.
const STALE_AFTER: Duration = Duration::from_secs(3 * 24 * 60 * 60);
/// A log past this size may be trimmed to its last `LOG_KEEP` bytes.
pub const LOG_PAST: u64 = 20 * MB;
const LOG_KEEP: u64 = MB;
/// The Mac's caches are listed from this size.
const CACHE_FROM: u64 = if cfg!(test) { MB } else { 500 * MB };
/// How long a look may take, all told.
pub const SCAN_BUDGET: Duration = Duration::from_secs(20);

/// How much debug information members' Rust builds carry
/// (`CARGO_PROFILE_DEV_DEBUG`, which the test profile follows). Debug
/// information is most of a debug target's size; line tables keep a
/// backtrace's files and lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BuildDebug {
    /// Line tables only: backtraces still say where. The default.
    #[default]
    Lines,
    /// None at all: the smallest builds.
    Off,
    /// What the project's own profile says.
    Full,
}

impl BuildDebug {
    pub const ALL: [BuildDebug; 3] = [BuildDebug::Lines, BuildDebug::Off, BuildDebug::Full];

    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.word() == word.trim())
    }

    /// As the person types it: `lines`, `off`, `full`.
    pub fn word(self) -> &'static str {
        match self {
            BuildDebug::Lines => "lines",
            BuildDebug::Off => "off",
            BuildDebug::Full => "full",
        }
    }

    /// What `CARGO_PROFILE_DEV_DEBUG` is set to; `None`: left alone.
    pub fn cargo_value(self) -> Option<&'static str> {
        match self {
            BuildDebug::Lines => Some("line-tables-only"),
            BuildDebug::Off => Some("none"),
            BuildDebug::Full => None,
        }
    }
}

/// The level for `free` bytes of `total`, entering a level at its threshold
/// times `percent`/100.
fn level_at(free: u64, total: u64, percent: u64) -> DiskLevel {
    let at = |threshold: u64| threshold / 100 * percent;
    // Each threshold scales down on a small disk, so a small volume isn't held for good.
    let share = |cap: u64, percent: u64| if total == 0 { cap } else { cap.min(total / 100 * percent) };
    let full = share(FULL_BELOW, FULL_PERCENT);
    let critical = share(CRITICAL_BELOW, CRITICAL_PERCENT);
    let low = if total == 0 { LOW_BELOW } else { LOW_BELOW.min(total / LOW_FRACTION) }.max(critical);
    if free < at(full) {
        DiskLevel::Full
    } else if free < at(critical) {
        DiskLevel::Critical
    } else if free < at(low) {
        DiskLevel::Low
    } else {
        DiskLevel::Ok
    }
}

/// The level after `prev`, now that `free` bytes of `total` are free. Worse
/// is at once; better only once past the better level's threshold by a fifth
/// more, so a disk hovering at an edge says so once. A write that just failed
/// for want of room (`no_room`) is full, whatever the count says.
pub fn next_level(prev: DiskLevel, free: u64, total: u64, no_room: bool) -> DiskLevel {
    if no_room {
        return DiskLevel::Full;
    }
    let now = level_at(free, total, 100);
    if now >= prev {
        return now;
    }
    level_at(free, total, 100 + LEAVE_MARGIN).min(prev).max(now)
}

/// The folders to watch: equipe's home (its worktrees and build folders are
/// under it) and every squad's projects.
pub fn watched(home: &Path, projects: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = vec![home.to_owned()];
    paths.extend(projects.iter().cloned());
    paths
}

/// What `statvfs` says of the volume `path` is on: (its id, free, total).
#[cfg(unix)]
fn volume(path: &Path) -> Option<(u64, u64, u64)> {
    use std::os::unix::ffi::OsStrExt as _;
    // A folder not made yet: the volume it will be on.
    let path = path.ancestors().find(|p| p.exists())?;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs writes only the struct it is given, and `c` is a valid C string.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    use std::os::unix::fs::MetadataExt as _;
    let dev = std::fs::metadata(path).ok()?.dev();
    #[allow(clippy::unnecessary_cast)]
    let (free, total) = (stat.f_bavail as u64 * stat.f_frsize as u64, stat.f_blocks as u64 * stat.f_frsize as u64);
    Some((dev, free, total))
}

#[cfg(windows)]
fn volume(path: &Path) -> Option<(u64, u64, u64)> {
    use std::hash::{Hash as _, Hasher as _};
    let path = path.ancestors().find(|p| p.exists())?;
    let mut drive = std::collections::hash_map::DefaultHasher::new();
    path.components().next()?.as_os_str().hash(&mut drive);
    Some((drive.finish(), fs2::available_space(path).ok()?, fs2::total_space(path).ok()?))
}

/// The free space of the tightest volume among `paths` (its level left
/// `Ok` for [`next_level`] to set). `None` when none could be looked at.
pub fn probe(paths: &[PathBuf]) -> Option<DiskStatus> {
    off_the_loop("disk::probe");
    let mut seen = Vec::new();
    let mut tightest: Option<DiskStatus> = None;
    for path in paths {
        let Some((dev, free, total)) = volume(path) else { continue };
        if seen.contains(&dev) {
            continue;
        }
        seen.push(dev);
        if tightest.as_ref().is_none_or(|t| free < t.free) {
            tightest = Some(DiskStatus { level: DiskLevel::Ok, free, total, path: path.clone(), container_free: None });
        }
    }
    tightest
}

/// The APFS container's free space for the volume `path` is on, as
/// `diskutil` says (macOS; `None` elsewhere or when it doesn't answer).
pub fn container_free(path: &Path) -> Option<u64> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let mut command = std::process::Command::new("/usr/sbin/diskutil");
    command.args(["info", "-plist"]).arg(path);
    let out = output_within(command, Duration::from_secs(10)).ok()?;
    plist_integer(&String::from_utf8_lossy(&out.stdout), "APFSContainerFree")
}

/// `<key>name</key><integer>n</integer>` in a plist.
fn plist_integer(plist: &str, name: &str) -> Option<u64> {
    let after = &plist[plist.find(&format!("<key>{name}</key>"))?..];
    let start = after.find("<integer>")? + "<integer>".len();
    let end = after[start..].find("</integer>")?;
    after[start..start + end].trim().parse().ok()
}

fn off_the_loop(what: &str) {
    debug_assert!(!crate::runtime::on_core_loop(), "{what} walks folders and must not run on the core loop: spawn_blocking it");
}

// ── what equipe knows ──

/// A ticket, as far as its worktree goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownTicket {
    pub squad: String,
    pub id: TicketId,
    pub status: TicketStatus,
    pub merged: Option<bool>,
    /// The worktree it keeps, while it keeps one.
    pub worktree: Option<PathBuf>,
    pub project: Option<PathBuf>,
}

/// What a look at the disk starts from: gathered by the daemon on its loop
/// (cheap: what it holds) and walked off it.
#[derive(Debug, Clone, Default)]
pub struct Known {
    /// equipe's home: everything it may remove is under it.
    pub home: PathBuf,
    pub tickets: Vec<KnownTicket>,
    /// Worktrees members work in now.
    pub in_use: Vec<PathBuf>,
    /// Members' build folders a turn under way may be building in.
    pub building: Vec<PathBuf>,
    /// Each squad's projects: (squad, checkout).
    pub projects: Vec<(String, PathBuf)>,
    /// The person's home folder, for the Mac's caches; `None`: not looked at.
    pub user_home: Option<PathBuf>,
    /// The system's temporary folders, for finished tickets' scratch folders
    /// there ([`temp_roots`]); empty: not looked at (a test's daemon, which
    /// must never touch the machine's real `/tmp`).
    pub temp: Vec<PathBuf>,
}

/// What equipe knows, read from the squads' journals — for `equipe disk`
/// with no daemon running (nothing is in use then).
pub fn known_from_journals(home: &Path) -> Known {
    let mut known = Known { home: home.to_owned(), user_home: std::env::var_os("HOME").map(PathBuf::from), temp: temp_roots(), ..Known::default() };
    for squad in crate::squads::list(home) {
        let Ok(journal) = crate::journal::Journal::for_squad(home, &squad.name) else { continue };
        for t in journal.tickets().unwrap_or_default() {
            let worktree = t.worktree.clone().or_else(|| journal.ticket_work(t.id).ok().and_then(|w| w.worktree));
            known.tickets.push(KnownTicket { squad: squad.name.clone(), id: t.id, status: t.status, merged: t.merged, worktree, project: t.project.clone() });
        }
        known.projects.extend(squad.projects.into_iter().map(|p| (squad.name.clone(), p)));
    }
    known
}

// ── measuring ──

/// A deadline every walk shares.
struct Budget {
    until: Instant,
    ran_out: bool,
}

impl Budget {
    fn new(budget: Duration) -> Self {
        Self { until: Instant::now() + budget, ran_out: false }
    }

    fn left(&mut self) -> bool {
        if Instant::now() >= self.until {
            self.ran_out = true;
        }
        !self.ran_out
    }
}

/// The bytes under `path` on disk, links not followed; `false` when the
/// budget ran out before the end. Blocks a copy-on-write clone shares with
/// its source (a worktree's seeded `node_modules`, see
/// [`crate::worktree::SHARED_DEPENDENCIES`]) count in both: neither APFS nor
/// a reflink filesystem tells cheaply which blocks are shared.
fn measure(path: &Path, budget: &mut Budget) -> (u64, bool) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (0, true);
    };
    let mut total = allocated_bytes(&meta);
    if !meta.is_dir() {
        return (total, true);
    }
    let mut stack = vec![path.to_owned()];
    let mut seen = 0u32;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            seen += 1;
            if seen.is_multiple_of(256) && !budget.left() {
                return (total, false);
            }
            let Ok(meta) = entry.metadata() else { continue };
            total += allocated_bytes(&meta);
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    (total, budget.left() || stack.is_empty())
}

/// Measures folders on disk as [`measure`] does, within one time budget all told.
pub struct Sizer(Budget);

impl Sizer {
    pub fn new(budget: Duration) -> Self {
        Self(Budget::new(budget))
    }

    /// The bytes under `path`; less than all of them once the budget ran out.
    pub fn size(&mut self, path: &Path) -> u64 {
        measure(path, &mut self.0).0
    }

    /// Whether every folder was measured whole so far.
    pub fn complete(&self) -> bool {
        !self.0.ran_out
    }
}

#[cfg(unix)]
fn allocated_bytes(meta: &std::fs::Metadata) -> u64 { use std::os::unix::fs::MetadataExt as _; meta.blocks() * 512 }
#[cfg(windows)]
fn allocated_bytes(meta: &std::fs::Metadata) -> u64 { meta.len() }

/// `path` with its folders' links resolved, `path` itself as it is: what a
/// removal would act on.
fn real(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?.canonicalize().ok()?;
    Some(parent.join(path.file_name()?))
}

/// Whether removing `path` stays under one of `roots`: its folders resolved,
/// and it neither a link nor a root itself.
pub fn removable(path: &Path, roots: &[PathBuf]) -> bool {
    let Some(at) = real(path) else { return false };
    let Ok(meta) = std::fs::symlink_metadata(&at) else { return false };
    if meta.file_type().is_symlink() {
        return false;
    }
    roots.iter().filter_map(|r| r.canonicalize().ok()).any(|root| at != root && at.starts_with(&root))
}

/// equipe's folders a clean may act under.
fn roots(home: &Path) -> Vec<PathBuf> {
    vec![home.join("worktrees"), home.join("cache").join("build"), home.to_owned()]
}

fn git_in(dir: &Path, args: &[&str]) -> Option<String> {
    let mut command = git_command(dir);
    command.args(args);
    let out = output_within(command, GIT_TIMEOUT).ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether a worktree has changes not committed (or git can't say).
fn uncommitted(worktree: &Path) -> bool {
    git_in(worktree, &["status", "--porcelain"]).is_none_or(|s| !s.trim().is_empty())
}

/// Build output folders in `checkout`, up to a few levels down — not inside
/// `.git`, another build folder, or a link — that git ignores there.
fn build_dirs(checkout: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut level = vec![checkout.to_owned()];
    for _ in 0..BUILD_DEPTH {
        let mut next = Vec::new();
        for dir in level {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else { continue };
                if !kind.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if BUILD_DIRS.contains(&name.as_str()) {
                    found.push(entry.path());
                } else if !name.starts_with('.') {
                    next.push(entry.path());
                }
            }
        }
        level = next;
    }
    if found.is_empty() {
        return found;
    }
    // Only what git ignores is build output; a `build/` of sources stays.
    let relative: Vec<String> = found.iter().filter_map(|p| p.strip_prefix(checkout).ok()).map(|p| format!("{}/", p.to_string_lossy())).collect();
    let mut command = git_command(checkout);
    command.arg("check-ignore").args(&relative);
    let ignored: Vec<String> = output_within(command, GIT_TIMEOUT)
        .map(|out| String::from_utf8_lossy(&out.stdout).lines().map(|l| l.trim_end_matches('/').to_owned()).collect())
        .unwrap_or_default();
    found.into_iter().filter(|p| p.strip_prefix(checkout).is_ok_and(|r| ignored.iter().any(|i| Path::new(i) == r))).collect()
}

/// `t24-6ad1cb4a` → 24.
fn ticket_of_folder(name: &str) -> Option<TicketId> {
    let rest = name.strip_prefix('t')?;
    rest.split('-').next()?.parse().ok()
}

fn id(kind: DiskKind, path: &Path) -> String {
    let kind = serde_json::to_value(kind).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
    format!("{kind}:{}", path.display())
}

fn shell_quote(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-~".contains(c)) { s.into_owned() } else { format!("'{}'", s.replace('\'', "'\\''")) }
}

struct Scan<'a> {
    known: &'a Known,
    budget: Budget,
    items: Vec<DiskItem>,
}

impl Scan<'_> {
    #[allow(clippy::too_many_arguments)]
    fn push(&mut self, group: DiskGroup, kind: DiskKind, label: String, path: &Path, bytes: u64, whole: bool, safe: bool, why: DiskWhy) -> usize {
        self.items.push(DiskItem {
            id: id(kind, path),
            group,
            kind,
            label,
            path: path.to_owned(),
            bytes,
            partial: !whole,
            safe,
            why,
            squad: None,
            ticket: None,
            command: None,
        });
        self.items.len() - 1
    }

    /// Members' worktrees: each with its ticket's state, and the build
    /// output in it apart.
    fn worktrees(&mut self) {
        let root = self.known.home.join("worktrees");
        let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_owned());
        let in_use: Vec<PathBuf> = self.known.in_use.iter().map(|p| canon(p)).collect();
        let Ok(repos) = std::fs::read_dir(&root) else { return };
        let mut dirs: Vec<PathBuf> = repos.flatten().flat_map(|r| std::fs::read_dir(r.path()).into_iter().flatten().flatten()).map(|d| d.path()).collect();
        dirs.sort();
        for dir in dirs {
            // Only a worktree, and never through a link.
            let is_link = std::fs::symlink_metadata(&dir).map(|m| m.file_type().is_symlink()).unwrap_or(true);
            if is_link || !dir.join(".git").is_file() || !self.budget.left() {
                continue;
            }
            let path = canon(&dir);
            let folder = dir.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let number = dir.file_name().and_then(|n| ticket_of_folder(&n.to_string_lossy()));
            let keeper = self.known.tickets.iter().find(|t| t.worktree.as_deref().is_some_and(|w| canon(w) == path));
            // A worktree no ticket keeps: the closed ticket of its number, on its repository.
            let closed = keeper.is_none().then(|| {
                self.known.tickets.iter().find(|t| {
                    Some(t.id) == number && t.status.is_closed() && {
                        let project = t.project.as_deref().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned());
                        project.as_deref() == Some(folder.as_str()) || folder == format!("{}.home", t.squad)
                    }
                })
            });
            let ticket = keeper.or(closed.flatten());
            let why = if in_use.iter().any(|u| u.starts_with(&path) || path.starts_with(u)) {
                DiskWhy::InUse
            } else if keeper.is_some_and(|t| !t.status.is_closed()) {
                DiskWhy::OpenTicket
            } else {
                match ticket {
                    Some(t) if t.status == TicketStatus::Cancelled => DiskWhy::Cancelled,
                    Some(t) if t.merged == Some(true) => DiskWhy::Merged,
                    Some(_) => DiskWhy::NotMerged,
                    None => DiskWhy::NoTicket,
                }
            };
            let finished = matches!(why, DiskWhy::Merged | DiskWhy::Cancelled | DiskWhy::NoTicket);
            // Asked of git only when it could matter.
            let why = if finished && uncommitted(&path) { DiskWhy::Uncommitted } else { why };
            let safe = matches!(why, DiskWhy::Merged | DiskWhy::Cancelled | DiskWhy::NoTicket);
            let name = number.map_or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), |n| format!("T-{n}"));
            let squad = ticket.map(|t| t.squad.clone());
            let mut builds_bytes = 0;
            for build in build_dirs(&path) {
                let (bytes, whole) = measure(&build, &mut self.budget);
                builds_bytes += bytes;
                if bytes < MB {
                    continue;
                }
                let inside = build.strip_prefix(&path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
                let at = self.push(DiskGroup::Worktrees, DiskKind::WorktreeBuild, format!("{name} · {folder} · {inside}/"), &build, bytes, whole, safe, why);
                self.items[at].squad = squad.clone();
                self.items[at].ticket = number;
            }
            let (bytes, whole) = measure(&path, &mut self.budget);
            let at = self.push(DiskGroup::Worktrees, DiskKind::Worktree, format!("{name} · {folder}"), &path, bytes.saturating_sub(builds_bytes), whole, safe, why);
            self.items[at].squad = squad;
            self.items[at].ticket = number;
        }
    }

    /// Members' build folders (`CARGO_TARGET_DIR`).
    fn builds(&mut self) {
        let root = self.known.home.join("cache").join("build");
        let Ok(squads) = std::fs::read_dir(&root) else { return };
        let building: Vec<PathBuf> = self.known.building.iter().map(|p| p.canonicalize().unwrap_or_else(|_| p.clone())).collect();
        for squad in squads.flatten() {
            let squad_name = squad.file_name().to_string_lossy().into_owned();
            for member in std::fs::read_dir(squad.path()).into_iter().flatten().flatten() {
                let path = member.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
                if !meta.is_dir() || !self.budget.left() {
                    continue;
                }
                let (bytes, whole) = measure(&path, &mut self.budget);
                if bytes < MB {
                    continue;
                }
                let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
                let stale = newest(&path).is_some_and(|at| at.elapsed().unwrap_or_default() > STALE_AFTER);
                let why = if building.contains(&canon) {
                    DiskWhy::InUse
                } else if stale {
                    DiskWhy::Stale
                } else {
                    DiskWhy::Rebuildable
                };
                let label = format!("{} · {squad_name}", member.file_name().to_string_lossy());
                // A working member's folder stays, but the incremental caches in
                // it may go between its builds: listed apart, not counted twice.
                let mut rest = bytes;
                if why == DiskWhy::InUse {
                    for cache in incremental_dirs(&path) {
                        let (size, whole) = measure(&cache, &mut self.budget);
                        if size < INCREMENTAL_FROM || !idle(cache.parent().unwrap_or(&cache)) {
                            continue;
                        }
                        rest = rest.saturating_sub(size);
                        let inside = cache.strip_prefix(&path).unwrap_or(&cache).display().to_string();
                        let at = self.push(DiskGroup::Builds, DiskKind::BuildCache, format!("{label} · {inside}/"), &cache, size, whole, true, DiskWhy::Rebuildable);
                        self.items[at].squad = Some(squad_name.clone());
                    }
                }
                let at = self.push(DiskGroup::Builds, DiskKind::BuildCache, label, &path, rest, whole, why != DiskWhy::InUse, why);
                self.items[at].squad = Some(squad_name.clone());
            }
        }
    }

    /// Build output in the squads' checkouts, and in other tools' worktrees
    /// there (`.claude/worktrees/*`): the person's, so only reported.
    fn projects(&mut self) {
        let mut seen: Vec<PathBuf> = Vec::new();
        for (squad, project) in &self.known.projects {
            let Ok(project) = project.canonicalize() else { continue };
            if seen.contains(&project) {
                continue;
            }
            seen.push(project.clone());
            let mut checkouts = vec![project.clone()];
            for tools in [".claude/worktrees", ".codex/worktrees", ".worktrees"] {
                let mut more: Vec<PathBuf> = std::fs::read_dir(project.join(tools)).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.join(".git").exists()).collect();
                more.sort();
                checkouts.extend(more);
            }
            let name = project.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            for checkout in checkouts {
                if !self.budget.left() {
                    return;
                }
                for build in build_dirs(&checkout) {
                    let (bytes, whole) = measure(&build, &mut self.budget);
                    if bytes < 50 * MB {
                        continue;
                    }
                    let inside = build.strip_prefix(&project).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
                    let at = self.push(DiskGroup::Projects, DiskKind::ProjectBuild, format!("{name} · {inside}/"), &build, bytes, whole, false, DiskWhy::NotEquipes);
                    self.items[at].squad = Some(squad.clone());
                    self.items[at].command = Some(format!("rm -rf {}", shell_quote(&build)));
                }
            }
        }
    }

    /// equipe's own: logs, the members' browser, journals, uploads.
    fn equipe(&mut self) {
        let home = self.known.home.clone();
        let mut logs: Vec<PathBuf> = Vec::new();
        for dir in [home.clone(), home.join("browser"), home.join("desktop")] {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let is_log = path.extension().is_some_and(|e| e == "log") || path.file_name().is_some_and(|n| n.to_string_lossy().contains(".log."));
                if is_log && entry.file_type().is_ok_and(|t| t.is_file()) {
                    logs.push(path);
                }
            }
        }
        logs.sort();
        for log in logs {
            let bytes = std::fs::symlink_metadata(&log).map(|m| m.len()).unwrap_or(0);
            if bytes < MB {
                continue;
            }
            let label = log.strip_prefix(&home).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            let old = bytes > LOG_PAST;
            self.push(DiskGroup::Equipe, DiskKind::Log, label, &log, if old { bytes - LOG_KEEP } else { bytes }, true, old, if old { DiskWhy::OldLog } else { DiskWhy::Needed });
        }
        let journals: Vec<PathBuf> = std::fs::read_dir(home.join("squads")).into_iter().flatten().flatten().map(|d| d.path()).collect();
        let mut journal_bytes = 0;
        for squad in &journals {
            for entry in std::fs::read_dir(squad).into_iter().flatten().flatten() {
                if entry.file_name().to_string_lossy().ends_with(".db") || entry.file_name().to_string_lossy().contains(".db-") {
                    journal_bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                }
            }
        }
        if journal_bytes >= MB {
            self.push(DiskGroup::Equipe, DiskKind::Journals, "squads/*/squad.db".into(), &home.join("squads"), journal_bytes, true, false, DiskWhy::Needed);
        }
        for (kind, folder) in [(DiskKind::Browser, "browser"), (DiskKind::Uploads, "uploads")] {
            let path = home.join(folder);
            if !path.is_dir() || !self.budget.left() {
                continue;
            }
            let (bytes, whole) = measure(&path, &mut self.budget);
            // What sent messages attached is told apart: kept, and the person's to remove.
            let kept = if kind == DiskKind::Uploads { crate::kept::usage(&home, std::time::SystemTime::now()) } else { crate::kept::Usage::default() };
            let rest = bytes.saturating_sub(kept.bytes);
            if rest >= MB {
                self.push(DiskGroup::Equipe, kind, format!("{folder}/"), &path, rest, whole, false, DiskWhy::Needed);
            }
            let recent = (kept.files - kept.old_files, kept.bytes - kept.old_bytes);
            if recent.0 > 0 {
                let at = self.push(DiskGroup::Equipe, DiskKind::Attachments, format!("{folder}/ ({})", recent.0), &path, recent.1, true, false, DiskWhy::Sent);
                self.items[at].id = format!("{}:sent", id(DiskKind::Attachments, &path));
            }
            if kept.old_files > 0 {
                let at = self.push(DiskGroup::Equipe, DiskKind::Attachments, format!("{folder}/ ({})", kept.old_files), &path, kept.old_bytes, true, true, DiskWhy::SentLongAgo);
                self.items[at].id = format!("{}:old", id(DiskKind::Attachments, &path));
            }
        }
        self.recordings();
        self.review_copies();
        self.ticket_temps();
        self.lane_temps();
    }

    /// Scratch folders members made for a ticket in the system's temporary
    /// folders, once that ticket is done with everywhere it exists. Named
    /// `equipe-t<N>-…` (equipe's way) or `t<N>`, `t<N>-…` (members' way):
    /// given back on equipe's own, after what is still running from one is
    /// stopped. Named `t<N>` run into letters: only a guess, so reported with
    /// the command that removes it, for the person to run. See [`ticket_temp_name`].
    fn ticket_temps(&mut self) {
        let mut seen: Vec<PathBuf> = Vec::new();
        // Where processes stand, read once for every folder looked at.
        let mut standing: Option<Vec<crate::leftovers::Standing>> = None;
        for root in self.known.temp.clone() {
            let Ok(canon) = root.canonicalize() else { continue };
            if seen.contains(&canon) {
                continue;
            }
            seen.push(canon.clone());
            let mut entries: Vec<(PathBuf, TempName)> = std::fs::read_dir(&canon)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| Some((e.path(), ticket_temp_name(&e.file_name().to_string_lossy())?)))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (path, name) in entries {
                let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
                if meta.file_type().is_symlink() || !self.budget.left() {
                    continue;
                }
                if !matches!(name, TempName::Equipe(_)) && !meta.is_dir() {
                    continue;
                }
                let id = name.ticket();
                let Some(why) = ticket_done_everywhere(&self.known.tickets, id) else { continue };
                let (bytes, whole) = measure(&path, &mut self.budget);
                // A process left running in it, of a ticket done everywhere, keeps
                // the folder fresh and holds it: it is what is left to stop.
                let all = standing.get_or_insert_with(crate::leftovers::running);
                let held = !crate::leftovers::standing_in(all, std::slice::from_ref(&path), &[]).is_empty();
                if bytes < MB && !held {
                    continue;
                }
                let idle = held || newest_entry(&path).and_then(|at| at.elapsed().ok()).is_some_and(|ago| ago >= TEMP_IDLE);
                let label = path.to_string_lossy().into_owned();
                match name {
                    TempName::Equipe(_) | TempName::Bare(_) => {
                        let (safe, why) = if idle { (true, why) } else { (false, DiskWhy::InUse) };
                        let at = self.push(DiskGroup::Equipe, DiskKind::TicketTemp, label, &path, bytes, whole, safe, why);
                        self.items[at].ticket = Some(id);
                    }
                    TempName::Loose(_) if idle => {
                        let at = self.push(DiskGroup::Caches, DiskKind::TicketTemp, label, &path, bytes, whole, false, DiskWhy::NotEquipes);
                        self.items[at].ticket = Some(id);
                        self.items[at].command = Some(format!("rm -rf {}", shell_quote(&path)));
                    }
                    TempName::Loose(_) => {}
                }
            }
        }
    }

    /// Lanes' own temporary folders (`<home>/tmp/<squad>/…`): a finished
    /// ticket's is given back, an open ticket's is in use, a desk's is given
    /// back once untouched for a day.
    fn lane_temps(&mut self) {
        let root = self.known.home.join("tmp");
        let mut squads: Vec<PathBuf> = std::fs::read_dir(&root).into_iter().flatten().flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
        squads.sort();
        for squad_dir in squads {
            let squad = squad_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let mut dirs: Vec<PathBuf> = std::fs::read_dir(&squad_dir).into_iter().flatten().flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
            dirs.sort();
            for path in dirs {
                if !self.budget.left() {
                    return;
                }
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let (bytes, whole) = measure(&path, &mut self.budget);
                let ticket = lane_tmp_ticket(&name);
                let (safe, why) = match ticket {
                    Some(id) => match self.known.tickets.iter().find(|t| t.squad == squad && t.id == id) {
                        Some(t) if !t.status.is_closed() => (false, DiskWhy::OpenTicket),
                        Some(t) if t.status == TicketStatus::Cancelled => (true, DiskWhy::Cancelled),
                        Some(_) => (true, DiskWhy::Merged),
                        None => (true, DiskWhy::NoTicket),
                    },
                    None if newest_deep(&path).and_then(|at| at.elapsed().ok()).is_some_and(|ago| ago >= DESK_TMP_IDLE) => (true, DiskWhy::Stale),
                    None => (false, DiskWhy::InUse),
                };
                if bytes < MB && !safe {
                    continue;
                }
                let at = self.push(DiskGroup::Equipe, DiskKind::LaneTemp, format!("tmp/{squad}/{name}"), &path, bytes, whole, safe, why);
                self.items[at].squad = Some(squad.clone());
                self.items[at].ticket = ticket;
            }
        }
    }

    /// Each ticket's phone recordings, in its squad's folder: given back once
    /// the ticket is done with.
    fn recordings(&mut self) {
        let home = self.known.home.clone();
        let squads: Vec<String> = std::fs::read_dir(home.join("squads")).into_iter().flatten().flatten().map(|d| d.file_name().to_string_lossy().into_owned()).collect();
        for squad in squads {
            let root = crate::squad_home::path(&home, &squad).join(crate::phone::RECORDINGS);
            let mut dirs: Vec<PathBuf> = std::fs::read_dir(&root).into_iter().flatten().flatten().map(|d| d.path()).collect();
            dirs.sort();
            for dir in dirs {
                let is_dir = std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
                let Some(id) = dir.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix("T-")).and_then(|n| n.parse::<TicketId>().ok()) else { continue };
                if !is_dir || !self.budget.left() {
                    continue;
                }
                let (bytes, whole) = measure(&dir, &mut self.budget);
                let ticket = self.known.tickets.iter().find(|t| t.squad == squad && t.id == id);
                let why = match ticket {
                    Some(t) if !t.status.is_closed() => DiskWhy::OpenTicket,
                    Some(t) if t.status == TicketStatus::Cancelled => DiskWhy::Cancelled,
                    Some(_) => DiskWhy::Merged,
                    None => DiskWhy::NoTicket,
                };
                let safe = why != DiskWhy::OpenTicket;
                let at = self.push(DiskGroup::Equipe, DiskKind::Recordings, format!("{squad} · T-{id} · {}/", crate::phone::RECORDINGS), &dir, bytes, whole, safe, why);
                self.items[at].squad = Some(squad.clone());
                self.items[at].ticket = Some(id);
            }
        }
    }

    /// Each review's copy of the change it checked, in its squad's folder
    /// (`review_gate::copy_dir`): given back once its review ticket is closed.
    /// Only folders named `T-<n>` exactly; one of a ticket newer than any known
    /// is a review just started, its ticket not read yet: in use.
    fn review_copies(&mut self) {
        let home = self.known.home.clone();
        let squads: Vec<String> = std::fs::read_dir(home.join("squads")).into_iter().flatten().flatten().map(|d| d.file_name().to_string_lossy().into_owned()).collect();
        for squad in squads {
            let last = self.known.tickets.iter().filter(|t| t.squad == squad).map(|t| t.id).max().unwrap_or(0);
            for (dir, id) in review_copies_in(&home, &squad) {
                if !self.budget.left() {
                    return;
                }
                let (bytes, whole) = measure(&dir, &mut self.budget);
                let why = match self.known.tickets.iter().find(|t| t.squad == squad && t.id == id) {
                    Some(t) if !t.status.is_closed() => DiskWhy::OpenTicket,
                    Some(t) if t.status == TicketStatus::Cancelled => DiskWhy::Cancelled,
                    Some(_) => DiskWhy::Merged,
                    None if id > last => DiskWhy::InUse,
                    None => DiskWhy::NoTicket,
                };
                let safe = !matches!(why, DiskWhy::OpenTicket | DiskWhy::InUse);
                let label = format!("{squad} · {}/T-{id}", crate::review_gate::COPIES);
                let at = self.push(DiskGroup::Equipe, DiskKind::ReviewCopy, label, &dir, bytes, whole, safe, why);
                self.items[at].squad = Some(squad.clone());
                self.items[at].ticket = Some(id);
            }
        }
    }

    /// The Mac's usual big caches, to report: the person clears them, with
    /// the command shown.
    fn caches(&mut self) {
        let Some(user) = self.known.user_home.clone() else { return };
        let library = user.join("Library");
        let listed: [(DiskKind, PathBuf, Option<&str>); 9] = [
            (DiskKind::DerivedData, library.join("Developer/Xcode/DerivedData"), Some("rm -rf ~/Library/Developer/Xcode/DerivedData")),
            (DiskKind::Simulators, library.join("Developer/CoreSimulator/Devices"), Some("xcrun simctl delete unavailable")),
            (DiskKind::Cargo, user.join(".cargo/registry"), Some("rm -rf ~/.cargo/registry/cache ~/.cargo/registry/src")),
            (DiskKind::Cargo, user.join(".cargo/git"), Some("rm -rf ~/.cargo/git/checkouts")),
            (DiskKind::Npm, user.join(".npm/_cacache"), Some("npm cache clean --force")),
            (DiskKind::Pnpm, library.join("pnpm/store"), Some("pnpm store prune")),
            (DiskKind::Pnpm, user.join(".local/share/pnpm/store"), Some("pnpm store prune")),
            (DiskKind::Yarn, library.join("Caches/Yarn"), Some("yarn cache clean")),
            (DiskKind::Docker, library.join("Containers/com.docker.docker/Data"), Some("docker system prune -f")),
        ];
        for (kind, path, command) in listed {
            if !path.is_dir() || !self.budget.left() {
                continue;
            }
            let (bytes, whole) = measure(&path, &mut self.budget);
            if bytes < CACHE_FROM {
                continue;
            }
            let label = path.strip_prefix(&user).map(|p| format!("~/{}", p.display())).unwrap_or_default();
            let at = self.push(DiskGroup::Caches, kind, label, &path, bytes, whole, false, DiskWhy::NotEquipes);
            self.items[at].command = command.map(str::to_owned);
        }
        // The biggest of the rest of `~/Library/Caches`: shown in Finder.
        let caches = library.join("Caches");
        let mut apps: Vec<(u64, bool, PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(&caches).into_iter().flatten().flatten() {
            if entry.file_name() == "Yarn" || !entry.file_type().is_ok_and(|t| t.is_dir()) || !self.budget.left() {
                continue;
            }
            let (bytes, whole) = measure(&entry.path(), &mut self.budget);
            apps.push((bytes, whole, entry.path()));
        }
        apps.sort_by_key(|(bytes, ..)| std::cmp::Reverse(*bytes));
        for (bytes, whole, path) in apps.into_iter().take(5).filter(|(bytes, ..)| *bytes >= CACHE_FROM) {
            let label = format!("~/Library/Caches/{}", path.file_name().unwrap_or_default().to_string_lossy());
            self.push(DiskGroup::Caches, DiskKind::LibraryCache, label, &path, bytes, whole, false, DiskWhy::NotEquipes);
        }
    }
}

/// When anything directly in `dir`, or `dir` itself, last changed.
fn newest(dir: &Path) -> Option<std::time::SystemTime> {
    let own = std::fs::metadata(dir).and_then(|m| m.modified()).ok();
    std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| e.metadata().and_then(|m| m.modified()).ok()).chain(own).max()
}

/// What uses the space among what equipe knows of, biggest first within the
/// order the panel shows: what equipe may give back, then what it keeps, then
/// what only the person can clear. Within `budget`; `partial` when it ran out.
pub fn scan(known: &Known, budget: Duration) -> (Vec<DiskItem>, bool) {
    off_the_loop("disk::scan");
    let mut scan = Scan { known, budget: Budget::new(budget), items: Vec::new() };
    scan.worktrees();
    scan.builds();
    scan.equipe();
    scan.projects();
    scan.caches();
    let ran_out = scan.budget.ran_out;
    let mut items = scan.items;
    items.retain(|i| i.bytes > 0 || i.kind == DiskKind::Worktree);
    items.sort_by(|a, b| b.safe.cmp(&a.safe).then(b.bytes.cmp(&a.bytes)));
    (items, ran_out)
}

/// A full report: the free space, with the container's, and what uses it.
pub fn report(known: &Known, mut status: DiskStatus, budget: Duration) -> DiskReport {
    let started = Instant::now();
    status.container_free = container_free(&status.path);
    let (items, partial) = scan(known, budget);
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    DiskReport { status, items, took_ms: started.elapsed().as_millis() as u64, partial, at }
}

// ── giving it back ──

/// Give back the items among `ids` that a fresh look still says equipe may
/// remove. Never anything outside equipe's own folders, never through a link,
/// a worktree only with nothing uncommitted, its branch kept. The status is
/// left for the caller to fill.
pub fn clean(known: &Known, ids: &[String]) -> DiskCleaned {
    off_the_loop("disk::clean");
    // Only equipe's own: what the person's caches hold is never looked at here.
    let fresh = Known { user_home: None, projects: Vec::new(), ..known.clone() };
    let (items, _) = scan(&fresh, Duration::from_secs(120));
    let roots = roots(&known.home);
    let mut done = DiskCleaned::default();
    // Build output before the worktree it is in, so each is counted once.
    let mut asked: Vec<&DiskItem> = ids.iter().filter_map(|id| items.iter().find(|i| &i.id == id)).collect();
    asked.sort_by_key(|i| i.kind == DiskKind::Worktree);
    for item in asked {
        let id = &item.id;
        if !item.safe {
            done.skipped.push((id.clone(), item.why));
            continue;
        }
        let gone = match item.kind {
            // Never under a build: cargo is kept out while it goes, or it stays.
            DiskKind::BuildCache if removable(&item.path, &roots) => match unbuilt(&item.path, || std::fs::remove_dir_all(&item.path).is_ok()) {
                Some(gone) => gone,
                None => {
                    done.skipped.push((id.clone(), DiskWhy::InUse));
                    continue;
                }
            },
            DiskKind::WorktreeBuild if removable(&item.path, &roots) => std::fs::remove_dir_all(&item.path).is_ok(),
            DiskKind::Worktree if removable(&item.path, &roots) => {
                if uncommitted(&item.path) {
                    done.skipped.push((id.clone(), DiskWhy::Uncommitted));
                    continue;
                }
                remove_worktree(&item.path)
            }
            DiskKind::Log if removable(&item.path, &roots) => trim_log(&item.path).is_ok(),
            DiskKind::Recordings if removable(&item.path, &roots) => std::fs::remove_dir_all(&item.path).is_ok(),
            DiskKind::ReviewCopy => match clear_review_copy_dir(&known.home, &item.path, &[]) {
                Ok(stopped) => {
                    for line in stopped {
                        crate::daemon_log!("equipe: {line}");
                    }
                    std::fs::symlink_metadata(&item.path).is_err()
                }
                Err(_) => false,
            },
            DiskKind::TicketTemp if temp_removable(&item.path, &known.temp) => {
                for line in stop_gradle_daemons(&item.path) {
                    crate::daemon_log!("equipe: {line}");
                }
                for line in crate::leftovers::stop_in(std::slice::from_ref(&item.path), &[]) {
                    crate::daemon_log!("equipe: {line}");
                }
                remove_any(&item.path)
            }
            DiskKind::LaneTemp if removable(&item.path, &lane_tmp_roots(&known.home)) => {
                for line in clear_lane_tmp(&known.home, &item.path, &[]) {
                    crate::daemon_log!("equipe: {line}");
                }
                !item.path.exists()
            }
            // Kept attachments sent long ago: the files go, their names with them.
            DiskKind::Attachments if item.why == DiskWhy::SentLongAgo => {
                let (files, bytes) = crate::kept::remove_old(&known.home, std::time::SystemTime::now());
                if files > 0 {
                    done.freed += bytes;
                    done.removed.push(id.clone());
                }
                continue;
            }
            _ => false,
        };
        if gone {
            // A worktree's own bytes: its build output was counted apart.
            let builds: u64 = if item.kind == DiskKind::Worktree {
                items.iter().filter(|i| i.kind == DiskKind::WorktreeBuild && i.path.starts_with(&item.path) && !ids.contains(&i.id)).map(|i| i.bytes).sum()
            } else {
                0
            };
            done.freed += item.bytes + builds;
            done.removed.push(id.clone());
        }
    }
    done
}

/// What equipe gives back on its own, without asking: what it may remove and
/// nobody needs again — a finished ticket's work (in main, or cancelled; its
/// branch stays), build folders nobody built in for days, a log's old part.
/// The rest it may remove (a working member's build folder, a worktree no
/// ticket keeps) waits for the person's yes.
pub fn certain(item: &DiskItem) -> bool {
    item.safe && matches!(item.why, DiskWhy::Merged | DiskWhy::Cancelled | DiskWhy::Stale | DiskWhy::OldLog)
}

/// Give back, on equipe's own, what one look finds [`certain`].
pub fn clean_certain(known: &Known) -> DiskCleaned {
    off_the_loop("disk::clean_certain");
    let fresh = Known { user_home: None, projects: Vec::new(), ..known.clone() };
    let (items, _) = scan(&fresh, Duration::from_secs(60));
    let ids: Vec<String> = items.iter().filter(|i| certain(i)).map(|i| i.id.clone()).collect();
    if ids.is_empty() {
        return DiskCleaned { auto: true, ..DiskCleaned::default() };
    }
    DiskCleaned { auto: true, ..clean(known, &ids) }
}

/// How long a cache's own command may take.
const COMMAND_WAIT: Duration = Duration::from_secs(10 * 60);

/// Clear what isn't equipe's — a cache of the Mac's, a project's build output —
/// with the command a fresh look lists for `id`, as the person said yes to
/// it: never a command a screen sends. What it gave back, measured.
pub fn clear_other(known: &Known, id: &str) -> DiskCleaned {
    off_the_loop("disk::clear_other");
    let (items, _) = scan(known, Duration::from_secs(120));
    let mut done = DiskCleaned::default();
    let Some((item, command)) = items.iter().find(|i| i.id == id).and_then(|i| Some((i, i.command.clone()?))) else {
        done.skipped.push((id.to_owned(), DiskWhy::Needed));
        return done;
    };
    let mut budget = Budget::new(Duration::from_secs(60));
    let (before, _) = measure(&item.path, &mut budget);
    let mut run = std::process::Command::new("/bin/sh");
    run.args(["-c", &command]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    if let Some(user) = &known.user_home {
        run.current_dir(user).env("HOME", user);
    }
    let ran = run.spawn().is_ok_and(|mut child| {
        let deadline = Instant::now() + COMMAND_WAIT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
                _ => {
                    let _ = child.kill();
                    break false;
                }
            }
        }
    });
    let mut budget = Budget::new(Duration::from_secs(60));
    let after = if item.path.exists() { measure(&item.path, &mut budget).0 } else { 0 };
    done.freed = before.saturating_sub(after);
    if ran || done.freed > 0 {
        done.removed.push(id.to_owned());
    } else {
        done.skipped.push((id.to_owned(), DiskWhy::NotEquipes));
    }
    done
}

/// From this size an incremental cache is worth listing apart.
const INCREMENTAL_FROM: u64 = if cfg!(test) { MB } else { 100 * MB };

/// The incremental caches in a build folder: `debug/incremental`, and per
/// target (`aarch64-apple-darwin/debug/incremental`).
fn incremental_dirs(build: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut look = |dir: &Path| {
        for profile in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let cache = profile.path().join("incremental");
            if std::fs::symlink_metadata(&cache).is_ok_and(|m| m.is_dir()) {
                found.push(cache);
            }
        }
    };
    look(build);
    for target in std::fs::read_dir(build).into_iter().flatten().flatten() {
        if target.file_name().to_string_lossy().contains('-') && target.path().is_dir() {
            look(&target.path());
        }
    }
    found
}

/// Cargo's locks in a build folder or one of its profiles (`debug/.cargo-lock`,
/// `.cargo-build-lock`, …): held while it builds there.
fn cargo_locks(dir: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, locks: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
            if meta.is_file() && name.starts_with(".cargo") && name.ends_with("lock") {
                locks.push(entry.path());
            } else if meta.is_dir() && depth > 0 && !matches!(name.as_str(), "deps" | "incremental" | "build" | ".fingerprint" | "examples") {
                walk(&entry.path(), depth - 1, locks);
            }
        }
    }
    let mut locks = Vec::new();
    walk(dir, 2, &mut locks);
    locks
}

/// Whether cargo is building nowhere in `dir` right now.
fn idle(dir: &Path) -> bool {
    unbuilt(dir, || ()).is_some()
}

/// `f`, with cargo kept out of the build folder `path` is (or is in) while it
/// runs: each of its locks taken, none waited for. `None` when cargo builds
/// there now. A cache inside a profile (`debug/incremental`) takes that
/// profile's locks.
fn unbuilt<T>(path: &Path, f: impl FnOnce() -> T) -> Option<T> {
    let dir = if path.file_name().is_some_and(|n| n == "incremental") { path.parent().unwrap_or(path) } else { path };
    let mut held = Vec::new();
    for lock in cargo_locks(dir) {
        let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(&lock) else { continue };
        if file.try_lock().is_err() {
            return None;
        }
        held.push(file);
    }
    let out = f();
    drop(held);
    Some(out)
}

/// When the disk runs short: the caches no build needs between builds go,
/// without asking — incremental caches in members' build folders; nearly
/// full, whole build folders nobody built in for days; full, every member's
/// build folder cargo isn't building in now, however recent (a build makes it
/// again; a full disk fails every build, and the work with it). Only where
/// cargo isn't building, kept out while they go. What went, for the log.
pub fn trim_builds(home: &Path, level: DiskLevel) -> (u64, Vec<String>) {
    let (deeper, whole) = (level >= DiskLevel::Critical, level >= DiskLevel::Full);
    off_the_loop("disk::trim_builds");
    let roots = roots(home);
    let mut freed = 0;
    let mut done = Vec::new();
    let mut give = |path: &Path, done: &mut Vec<String>| {
        let mut budget = Budget::new(Duration::from_secs(10));
        let (bytes, _) = measure(path, &mut budget);
        if removable(path, &roots) && unbuilt(path, || std::fs::remove_dir_all(path).is_ok()) == Some(true) {
            freed += bytes;
            done.push(format!("{} ({})", path.display(), size(bytes)));
        }
    };
    for squad in std::fs::read_dir(home.join("cache").join("build")).into_iter().flatten().flatten() {
        for member in std::fs::read_dir(squad.path()).into_iter().flatten().flatten() {
            let path = member.path();
            if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            if whole || (deeper && newest(&path).is_some_and(|at| at.elapsed().unwrap_or_default() > STALE_AFTER)) {
                give(&path, &mut done);
                continue;
            }
            for cache in incremental_dirs(&path) {
                give(&cache, &mut done);
            }
        }
    }
    (freed, done)
}

/// `git worktree remove` from its repository: the branch stays.
fn remove_worktree(path: &Path) -> bool {
    let Some(common) = git_in(path, &["rev-parse", "--path-format=absolute", "--git-common-dir"]) else {
        return false;
    };
    let repo = Path::new(common.trim()).parent().map(Path::to_owned).unwrap_or_default();
    git_in(&repo, &["worktree", "remove", "--force", &path.to_string_lossy()]).is_some()
}

/// Keep a log's last part: what is written next still goes at its end.
fn trim_log(path: &Path) -> std::io::Result<()> {
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
    let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    let mut tail = Vec::new();
    file.seek(SeekFrom::Start(len.saturating_sub(LOG_KEEP)))?;
    file.read_to_end(&mut tail)?;
    // From the start of a line.
    let from = tail.iter().position(|b| *b == b'\n').map_or(0, |n| n + 1);
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&tail[from..])
}

// ── finished tickets' temporary folders ──

/// How long a ticket's temporary folder must be left untouched before it
/// goes: a member or reviewer may still be finishing with it.
const TEMP_IDLE: Duration = Duration::from_secs(60 * 60);

/// The system's temporary folders members write scratch copies to: `/tmp`
/// (`/private/tmp` on a Mac) and the one this process is given (`$TMPDIR`).
pub fn temp_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(unix)]
    roots.push(PathBuf::from("/tmp"));
    roots.push(std::env::temp_dir());
    let mut seen: Vec<PathBuf> = Vec::new();
    roots.retain(|r| match r.canonicalize() {
        Ok(c) if !seen.contains(&c) => {
            seen.push(c);
            true
        }
        _ => false,
    });
    roots
}

/// How a temporary folder's name ties it to a ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TempName {
    /// `equipe-t<N>`, alone or followed by `-`, `_` or `.` (`equipe-t430-gradle`,
    /// `equipe-t506-apk.6kf9ay`): equipe's own way of naming one.
    Equipe(TicketId),
    /// `t<N>` alone or followed by `-`, `_` or `.` (`t757`, `t773-main`,
    /// `t105-design-qa.WXlKO4`): how members name a branch's copy.
    Bare(TicketId),
    /// `t<N>` run into letters (`t644src`): a member's, or a person's `t3d`.
    /// Only reported, with the command that removes it.
    Loose(TicketId),
}

impl TempName {
    pub fn ticket(self) -> TicketId {
        match self {
            TempName::Equipe(id) | TempName::Bare(id) | TempName::Loose(id) => id,
        }
    }
}

/// The ticket a temporary folder's name ties it to, if any — never `t1.png`
/// (a file's extension), `t0…` or `xt12-a`. A bare name ends right after the
/// number or goes on with `-`, `_` or `.`; run into letters it is only a
/// guess ([`TempName::Loose`]).
pub fn ticket_temp_name(name: &str) -> Option<TempName> {
    let number = |rest: &str| -> Option<(TicketId, char)> {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() || digits.starts_with('0') {
            return None;
        }
        let next = rest[digits.len()..].chars().next().unwrap_or('\0');
        Some((digits.parse().ok()?, next))
    };
    if let Some(rest) = name.strip_prefix("equipe-t") {
        let (id, next) = number(rest)?;
        return matches!(next, '\0' | '-' | '_' | '.').then_some(TempName::Equipe(id));
    }
    let (id, next) = number(name.strip_prefix('t')?)?;
    match next {
        '\0' | '-' | '_' => Some(TempName::Bare(id)),
        // `t1.png` is a file; `t510.adt4ab` is what `mktemp` makes.
        '.' => name.split_once('.').is_some_and(|(_, rest)| rest.len() >= 5).then_some(TempName::Bare(id)),
        c if c.is_ascii_alphabetic() => Some(TempName::Loose(id)),
        _ => None,
    }
}

/// Why ticket `id`'s scratch folders may go: it is done (or cancelled) in
/// every squad that has a T-`id`, and some squad has one. `None` while any
/// has it open, or none has it.
fn ticket_done_everywhere(tickets: &[KnownTicket], id: TicketId) -> Option<DiskWhy> {
    let with: Vec<&KnownTicket> = tickets.iter().filter(|t| t.id == id).collect();
    if with.is_empty() || with.iter().any(|t| !t.status.is_closed()) {
        return None;
    }
    Some(if with.iter().all(|t| t.status == TicketStatus::Cancelled) { DiskWhy::Cancelled } else { DiskWhy::Merged })
}

/// When `path` was last written: the newest of it and what is right in it.
fn newest_entry(path: &Path) -> Option<std::time::SystemTime> {
    let own = std::fs::symlink_metadata(path).and_then(|m| m.modified()).ok();
    std::fs::read_dir(path).into_iter().flatten().flatten().filter_map(|e| e.metadata().and_then(|m| m.modified()).ok()).chain(own).max()
}

/// Whether `path` may go as a ticket's temporary folder: right in one of
/// `temp` (its folders' links resolved), not a link, and named for a ticket
/// the sure way: `equipe-t<N>…`, `t<N>`, `t<N>-…` (not run into letters).
fn temp_removable(path: &Path, temp: &[PathBuf]) -> bool {
    let Some(at) = real(path) else { return false };
    let named = at.file_name().and_then(|n| n.to_str()).and_then(ticket_temp_name).is_some_and(|n| matches!(n, TempName::Equipe(_) | TempName::Bare(_)));
    let not_link = std::fs::symlink_metadata(&at).is_ok_and(|m| !m.file_type().is_symlink());
    named && not_link && temp.iter().filter_map(|r| r.canonicalize().ok()).any(|root| at.parent() == Some(root.as_path()))
}

/// Remove a folder, or a file.
fn remove_any(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path).is_ok(),
        Ok(_) => std::fs::remove_file(path).is_ok(),
        Err(_) => false,
    }
}

/// Stop the Gradle daemons still running from the Gradle home `home`
/// (`GRADLE_USER_HOME`; a ticket's `equipe-t<N>-gradle`), so that removing it
/// doesn't leave them running on files that are gone. A daemon writes
/// `daemon/<version>/daemon-<pid>.out.log` there; only a live process whose
/// command is a `GradleDaemon` is stopped — politely, then for good. What was
/// stopped, for the log.
pub fn stop_gradle_daemons(home: &Path) -> Vec<String> {
    let mut done = Vec::new();
    for pid in gradle_daemon_pids(home) {
        if !is_gradle_daemon(pid) {
            continue;
        }
        crate::group::end(pid, crate::group::Signal::Terminate);
        let deadline = Instant::now() + Duration::from_secs(5);
        while is_gradle_daemon(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        if is_gradle_daemon(pid) {
            crate::group::end(pid, crate::group::Signal::Kill);
        }
        done.push(format!("stopped Gradle daemon {pid} of {}", home.display()));
    }
    done
}

/// The pids of the daemons that wrote logs in Gradle home `home`.
fn gradle_daemon_pids(home: &Path) -> Vec<u32> {
    let mut pids: Vec<u32> = std::fs::read_dir(home.join("daemon"))
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|version| std::fs::read_dir(version.path()).into_iter().flatten().flatten())
        .filter_map(|log| log.file_name().to_str()?.strip_prefix("daemon-")?.strip_suffix(".out.log")?.parse().ok())
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// Whether `pid` is a live Gradle daemon.
fn is_gradle_daemon(pid: u32) -> bool {
    if !cfg!(unix) || pid <= 1 {
        return false;
    }
    let mut ps = std::process::Command::new("ps");
    ps.args(["-o", "command=", "-p", &pid.to_string()]);
    output_within(ps, Duration::from_secs(10)).is_ok_and(|out| out.status.success() && String::from_utf8_lossy(&out.stdout).contains("GradleDaemon"))
}

/// What ticket `id` left behind when it was done with: processes still
/// running in its worktrees (`worktrees`) or its scratch folders right in
/// `temp` ([`ticket_temp_name`]: `equipe-t<N>…`, `t<N>`, `t<N>-…`), stopped, then
/// those scratch folders removed. `temp` is empty while another squad has a
/// ticket of that number open: its folders can't be told from ours. Never
/// `keep`'s processes (the live sessions' engines). What went, for the log.
pub fn clear_ticket_leftovers(id: TicketId, temp: &[PathBuf], worktrees: &[PathBuf], keep: &[u32]) -> Vec<String> {
    off_the_loop("disk::clear_ticket_leftovers");
    let mut folders: Vec<PathBuf> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for root in temp {
        let Ok(canon) = root.canonicalize() else { continue };
        if seen.contains(&canon) {
            continue;
        }
        seen.push(canon.clone());
        for entry in std::fs::read_dir(&canon).into_iter().flatten().flatten() {
            let named = ticket_temp_name(&entry.file_name().to_string_lossy()).filter(|n| matches!(n, TempName::Equipe(_) | TempName::Bare(_)) && n.ticket() == id);
            if named.is_some() && entry.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push(entry.path());
            }
        }
    }
    folders.sort();
    let mut done = Vec::new();
    let in_worktrees: Vec<PathBuf> = worktrees.iter().filter(|w| w.join(".git").exists()).cloned().collect();
    let stand: Vec<PathBuf> = folders.iter().chain(&in_worktrees).cloned().collect();
    done.extend(crate::leftovers::stop_in(&stand, keep));
    for folder in &folders {
        for line in stop_gradle_daemons(folder) {
            done.push(line);
        }
        if temp_removable(folder, temp) && remove_any(folder) {
            done.push(format!("removed {}", folder.display()));
        }
    }
    done
}

// ── lanes' own temporary folders ──

/// How long a desk session's temporary folder must be left untouched before
/// tidy removes it: a member may come back to its desk the next day.
const DESK_TMP_IDLE: Duration = Duration::from_secs(24 * 60 * 60);
/// While the disk is low, a desk's things untouched this long go too.
const DESK_TMP_IDLE_LOW: Duration = Duration::from_secs(60 * 60);
/// A `tmp_pack_*` git left behind (a fetch or repack cut short) untouched
/// this long is garbage: git writes one without pause while it packs.
const GIT_TMP_PACK_AFTER: Duration = Duration::from_secs(30 * 60);

/// The environment that points a lane's temporary files at `dir`: `TMPDIR`
/// (macOS and Linux tools), `TMP` and `TEMP` (those that read the others).
pub fn lane_tmp_env(dir: &Path) -> Vec<(String, String)> {
    let at = dir.to_string_lossy().into_owned();
    ["TMPDIR", "TMP", "TEMP"].into_iter().map(|name| (name.to_owned(), at.clone())).collect()
}

/// The folders a lane's temporary folder may be removed under.
fn lane_tmp_roots(home: &Path) -> Vec<PathBuf> {
    vec![home.join("tmp")]
}

/// The ticket a lane's temporary folder is named for: `t<N>`, nothing else.
fn lane_tmp_ticket(name: &str) -> Option<TicketId> {
    let digits = name.strip_prefix('t')?;
    (!digits.starts_with('0') && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| digits.parse().ok()).flatten()
}

/// When anything in `dir` last changed, looking a few folders down.
fn newest_deep(dir: &Path) -> Option<std::time::SystemTime> {
    let mut budget = 20_000usize;
    let mut newest = std::fs::symlink_metadata(dir).and_then(|m| m.modified()).ok();
    let mut stack = vec![(dir.to_owned(), 0usize)];
    while let Some((at, depth)) = stack.pop() {
        for entry in std::fs::read_dir(&at).into_iter().flatten().flatten() {
            budget = budget.saturating_sub(1);
            if budget == 0 {
                return Some(std::time::SystemTime::now());
            }
            let Ok(meta) = entry.metadata() else { continue };
            newest = newest.max(meta.modified().ok());
            if meta.is_dir() && depth < 4 {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    newest
}

/// Stop what stands in a lane's temporary folder `dir` (never `keep`'s: the
/// live sessions' engines), then remove it. Only under `<home>/tmp`, never
/// through a link. What was done, for the log.
pub fn clear_lane_tmp(home: &Path, dir: &Path, keep: &[u32]) -> Vec<String> {
    off_the_loop("disk::clear_lane_tmp");
    if std::fs::symlink_metadata(dir).is_err() || !removable(dir, &lane_tmp_roots(home)) {
        return Vec::new();
    }
    let mut done = crate::leftovers::stop_in(std::slice::from_ref(&dir.to_owned()), keep);
    done.extend(crate::image_repeat::saved(dir));
    done.extend(crate::read_repeat::saved(dir));
    done.extend(stop_gradle_daemons(dir));
    if remove_any(dir) {
        done.push(format!("removed {}", dir.display()));
    }
    done
}

/// A ticket of squad `squad` is done with: its lane's temporary folder goes.
/// Exact: ticket numbers are per squad, and the folder is under the squad's.
pub fn clear_ticket_tmp(home: &Path, squad: &str, id: TicketId, keep: &[u32]) -> Vec<String> {
    clear_lane_tmp(home, &crate::journal::lane_tmp_dir(home, squad, Some(id), ""), keep)
}

// ── review copies ──

/// The review ticket a review copy is named for ([`crate::review_gate::copy_dir`]):
/// `T-<n>` exactly. Anything else in the folder (a person's or an operator's
/// `T-96x`, a note) was not made by equipe and is never removed.
fn review_copy_ticket(name: &str) -> Option<TicketId> {
    let digits = name.strip_prefix("T-")?;
    (!digits.starts_with('0') && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| digits.parse().ok()).flatten()
}

/// Squad `squad`'s review copies: each real folder (not a link) named for a ticket, sorted.
fn review_copies_in(home: &Path, squad: &str) -> Vec<(PathBuf, TicketId)> {
    let root = crate::journal::squad_dir(home, squad).join(crate::review_gate::COPIES);
    let mut dirs: Vec<(PathBuf, TicketId)> = std::fs::read_dir(&root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| Some((e.path(), review_copy_ticket(&e.file_name().to_string_lossy())?)))
        .collect();
    dirs.sort();
    dirs
}

/// Remove review copy `dir`: what its reviewer left running there (a dev
/// server, a test watcher) stopped first, never `keep`'s (the live sessions'
/// engines). Only under the squads' folders, never through a link. The
/// processes stopped, for the log; an error when the folder stays.
fn clear_review_copy_dir(home: &Path, dir: &Path, keep: &[u32]) -> Result<Vec<String>, String> {
    if std::fs::symlink_metadata(dir).is_err() || !removable(dir, &[home.join("squads")]) {
        return Ok(Vec::new());
    }
    let stopped = crate::leftovers::stop_in(std::slice::from_ref(&dir.to_owned()), keep);
    // A process stopped a moment ago may still write a last file into it: a
    // second try then, rather than a copy left for the next tidy.
    if remove_any(dir) || remove_any(dir) || std::fs::symlink_metadata(dir).is_err() {
        Ok(stopped)
    } else {
        Err(format!("couldn't remove the review copy {}", dir.display()))
    }
}

/// Review ticket `id` of squad `squad` is over: its copy of the change goes
/// (hundreds of megabytes with its dependencies: on a hosted team's small
/// volume, twenty kept copies once took 5.7 GB of 18.6). The processes
/// stopped in it, for the log; an error when it couldn't go.
pub fn clear_review_copy(home: &Path, squad: &str, id: TicketId, keep: &[u32]) -> Result<Vec<String>, String> {
    off_the_loop("disk::clear_review_copy");
    clear_review_copy_dir(home, &crate::review_gate::copy_dir(&crate::journal::squad_dir(home, squad), id), keep)
}

/// A squad's tickets, as the sweep of its review copies reads them.
#[derive(Debug, Clone, Default)]
pub struct SquadTickets {
    pub squad: String,
    /// Its tickets still open, and those a session works on.
    pub open: Vec<TicketId>,
    /// Its newest ticket when they were read: a copy of a later one is a
    /// review that started since, and stays.
    pub last: TicketId,
}

/// The safety net for review copies a close missed (one from before equipe
/// removed them, a removal that failed, a crash): each squad's copy whose
/// ticket is closed or gone is removed. An open ticket's stays, and so does
/// anything not named `T-<n>`. A squad not listed is left alone. What was
/// done, for the log.
pub fn tidy_review_copies(home: &Path, squads: &[SquadTickets], keep: &[u32]) -> Vec<String> {
    off_the_loop("disk::tidy_review_copies");
    let mut done = Vec::new();
    for squad in squads {
        for (dir, id) in review_copies_in(home, &squad.squad) {
            if id > squad.last || squad.open.contains(&id) {
                continue;
            }
            match clear_review_copy_dir(home, &dir, keep) {
                Ok(stopped) => {
                    done.extend(stopped);
                    if std::fs::symlink_metadata(&dir).is_err() {
                        done.push(format!("removed {} (its review is over)", dir.display()));
                    }
                }
                Err(why) => done.push(why),
            }
        }
    }
    done
}

/// Tidy lanes' temporary folders. `open` is, for each squad known, the tickets
/// it has open: a squad's `t<N>` folder of a ticket not among them goes, and a
/// member's desk folder untouched for [`DESK_TMP_IDLE`]. A squad not listed is
/// left alone. What was done, for the log.
pub fn tidy_lane_tmp(home: &Path, open: &[(String, Vec<TicketId>)], keep: &[u32]) -> Vec<String> {
    off_the_loop("disk::tidy_lane_tmp");
    let low = volume(home).is_some_and(|(_, free, total)| level_at(free, total, 100) >= DiskLevel::Low);
    tidy_lane_tmp_with(home, open, keep, if low { DESK_TMP_IDLE_LOW } else { DESK_TMP_IDLE })
}

/// [`tidy_lane_tmp`] with what a desk's entry must stand untouched for
/// before it goes given, not read off the volume.
fn tidy_lane_tmp_with(home: &Path, open: &[(String, Vec<TicketId>)], keep: &[u32], desk_idle: Duration) -> Vec<String> {
    let mut done = Vec::new();
    for (squad, tickets) in open {
        let root = home.join("tmp").join(squad);
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .collect();
        dirs.sort();
        for dir in dirs {
            let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let stale = match lane_tmp_ticket(&name) {
                Some(id) => !tickets.contains(&id),
                None => idle_for_a_day(&dir),
            };
            if stale {
                done.extend(clear_lane_tmp(home, &dir, keep));
            } else if lane_tmp_ticket(&name).is_none() {
                // A desk in daily use is never idle as a whole, so what it left
                // behind (a deploy's clone, a build) would pile up for good:
                // each thing in it untouched for a day goes on its own.
                done.extend(tidy_desk(home, &dir, keep, desk_idle));
            }
        }
    }
    done
}

/// Untouched for [`DESK_TMP_IDLE`], by what's newest inside.
fn idle_for_a_day(path: &Path) -> bool {
    idle_for(path, DESK_TMP_IDLE)
}

/// Untouched for `long`, by what's newest inside.
fn idle_for(path: &Path, long: Duration) -> bool {
    newest_deep(path).and_then(|at| at.elapsed().ok()).is_some_and(|ago| ago >= long)
}

/// What a member's desk folder holds, each entry untouched for `idle` (a day;
/// an hour while the disk is low) removed, what stands in it stopped first;
/// the rest stays.
fn tidy_desk(home: &Path, desk: &Path, keep: &[u32], idle: Duration) -> Vec<String> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(desk).into_iter().flatten().flatten().map(|e| e.path()).collect();
    entries.sort();
    let mut done = Vec::new();
    for entry in entries {
        if idle_for(&entry, idle) {
            done.extend(clear_lane_tmp(home, &entry, keep));
        }
    }
    done
}

/// A lane's temporary folder a ticket's lane works in past this, all told,
/// is told to its member and the PM, once.
pub const TICKET_TMP_BUDGET: u64 = 4 * GB;
/// While the disk is low, a copy of a project untouched this long goes, even
/// in an open ticket's temporary folder.
const COPY_IDLE_LOW: Duration = Duration::from_secs(30 * 60);
/// How many entries a look for a copy's newest change walks before it takes
/// the copy for touched now (and leaves it).
const COPY_LOOK_ENTRIES: usize = 300_000;

/// Whose temporary folder something is in: a ticket's lanes', or a member's desk.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LaneTmp {
    Ticket(TicketId),
    Desk(String),
}

/// A copy of a squad project in a lane's temporary folder: a clone or a
/// `cp -R` (its own `.git` directory), a copy without its `.git`, or a copy
/// of a worktree — where `git worktree add --detach` would share the
/// repository instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectCopy {
    pub squad: String,
    pub lane: LaneTmp,
    pub path: PathBuf,
    pub project: PathBuf,
    /// Removed now: the disk is low and it stood untouched.
    pub removed: bool,
}

/// An open ticket's temporary folder past [`TICKET_TMP_BUDGET`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmpOverBudget {
    pub squad: String,
    pub ticket: TicketId,
    pub bytes: u64,
}

/// One squad, as [`look_at_lane_tmp`] takes it: its projects and its open tickets.
#[derive(Debug, Clone, Default)]
pub struct LaneSquad {
    pub squad: String,
    pub projects: Vec<PathBuf>,
    pub open: Vec<TicketId>,
}

/// What a look at the lanes' temporary folders found, and what it did (`log`).
#[derive(Debug, Default)]
pub struct LaneTmpLook {
    pub copies: Vec<ProjectCopy>,
    pub over_budget: Vec<TmpOverBudget>,
    pub log: Vec<String>,
}

/// Look in the temporary folders of open tickets and members' desks for
/// copies of a squad's projects, and at how much each open ticket's holds.
/// While the disk is low, a copy untouched for [`COPY_IDLE_LOW`] goes — what
/// stands in it stopped first ([`clear_lane_tmp`]), never `keep`'s — even in
/// an open ticket's folder; a worktree checked out there never does, nor
/// anything touched lately. Off the loop.
pub fn look_at_lane_tmp(home: &Path, squads: &[LaneSquad], keep: &[u32]) -> LaneTmpLook {
    off_the_loop("disk::look_at_lane_tmp");
    let low = volume(home).is_some_and(|(_, free, total)| level_at(free, total, 100) >= DiskLevel::Low);
    look_at_lane_tmp_with(home, squads, keep, low.then_some(COPY_IDLE_LOW), TICKET_TMP_BUDGET)
}

/// [`look_at_lane_tmp`] with how long a copy must stand untouched to go
/// (`None`: none goes, the disk has room) and the budget given.
fn look_at_lane_tmp_with(home: &Path, squads: &[LaneSquad], keep: &[u32], remove_idle: Option<Duration>, budget: u64) -> LaneTmpLook {
    let mut look = LaneTmpLook::default();
    let mut sizer = Sizer::new(SCAN_BUDGET);
    for squad in squads {
        let signatures: Vec<Signature> = squad.projects.iter().map(|p| Signature::of(p.as_path())).collect();
        let mut lanes: Vec<(LaneTmp, PathBuf)> = std::fs::read_dir(home.join("tmp").join(&squad.squad))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let lane = match lane_tmp_ticket(&name) {
                    Some(id) if squad.open.contains(&id) => LaneTmp::Ticket(id),
                    Some(_) => return None,
                    None => LaneTmp::Desk(name),
                };
                Some((lane, e.path()))
            })
            .collect();
        lanes.sort();
        for (lane, dir) in lanes {
            for (path, project) in project_copies(&dir, &squad.projects, &signatures) {
                let mut removed = false;
                if let Some(idle) = remove_idle
                    && untouched_for(&path, idle)
                {
                    look.log.extend(clear_lane_tmp(home, &path, keep));
                    removed = std::fs::symlink_metadata(&path).is_err();
                }
                look.copies.push(ProjectCopy { squad: squad.squad.clone(), lane: lane.clone(), path, project, removed });
            }
            if let LaneTmp::Ticket(ticket) = lane {
                let bytes = sizer.size(&dir);
                if bytes > budget {
                    look.over_budget.push(TmpOverBudget { squad: squad.squad.clone(), ticket, bytes });
                }
            }
        }
    }
    look
}

/// What a project looks like at its top, to know a copy of it without a `.git`.
struct Signature {
    /// Its top-level names, build output and `.git` left out.
    names: Vec<String>,
    /// Its `package.json`'s `name`, if it has one.
    package: Option<String>,
}

impl Signature {
    fn of(dir: &Path) -> Self {
        Self { names: top_names(dir), package: package_name(dir) }
    }

    /// Whether `dir` is a copy of the project this is: the same `package.json`
    /// name, or four in five of its top-level names (of four at least).
    fn matches(&self, dir: &Path) -> bool {
        if self.package.is_some() && package_name(dir) == self.package {
            return true;
        }
        if self.names.len() < 4 {
            return false;
        }
        let theirs = top_names(dir);
        let shared = self.names.iter().filter(|n| theirs.contains(n)).count();
        shared * 5 >= self.names.len() * 4
    }
}

fn top_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != ".git" && n != ".DS_Store" && !BUILD_DIRS.contains(&n.as_str()))
        .collect();
    names.sort();
    names
}

fn package_name(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("name")?.as_str().map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned)
}

/// The copies of `projects` in a lane's temporary folder `dir`, at its top or
/// one level below, each with the project it copies: a full checkout (its own
/// `.git` directory) of the same origin or root commit; a worktree's `.git`
/// file carried along by a copy (the worktree it names is elsewhere); or a
/// folder without `.git` shaped like a project ([`Signature`]). A worktree
/// checked out there is never one, nor searched inside; links aren't followed.
fn project_copies(dir: &Path, projects: &[PathBuf], signatures: &[Signature]) -> Vec<(PathBuf, PathBuf)> {
    let mut found = Vec::new();
    let mut roots: Vec<Option<Vec<String>>> = vec![None; projects.len()];
    let mut stack = vec![(dir.to_owned(), 0)];
    while let Some((at, depth)) = stack.pop() {
        for entry in std::fs::read_dir(&at).into_iter().flatten().flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let path = entry.path();
            let git = std::fs::symlink_metadata(path.join(".git")).ok();
            let copy_of = match &git {
                Some(meta) if meta.is_dir() => clone_of(&path, projects, &mut roots),
                Some(_) => worktree_copy_of(&path, projects),
                None => projects.iter().zip(signatures).find(|(_, sig)| sig.matches(&path)).map(|(p, _)| p.clone()),
            };
            match copy_of {
                Some(project) => found.push((path, project)),
                None if git.is_none() && depth < 1 => stack.push((path, depth + 1)),
                None => {}
            }
        }
    }
    found.sort();
    found
}

/// The project a full checkout at `checkout` is a clone or copy of: the same
/// origin however written, the project's path as its origin, or a root
/// commit in common.
fn clone_of(checkout: &Path, projects: &[PathBuf], roots: &mut [Option<Vec<String>>]) -> Option<PathBuf> {
    let origin = origin_url(&checkout.join(".git"));
    let by_origin = projects.iter().find(|repo| {
        origin.as_deref().is_some_and(|url| origin_url(&repo.join(".git")).is_some_and(|theirs| same_remote(url, &theirs)) || same_remote(url, &repo.to_string_lossy()))
    });
    if let Some(repo) = by_origin {
        return Some(repo.clone());
    }
    let mine = root_commits(checkout);
    if mine.is_empty() {
        return None;
    }
    for (i, repo) in projects.iter().enumerate() {
        let theirs = roots[i].get_or_insert_with(|| root_commits(repo));
        if mine.iter().any(|c| theirs.contains(c)) {
            return Some(repo.clone());
        }
    }
    None
}

/// A folder whose `.git` file points into one of `projects`' worktrees, but
/// a worktree that isn't this folder: a copy of a worktree, the project it is
/// of. A worktree checked out here, or one of anything else, is `None`.
fn worktree_copy_of(dir: &Path, projects: &[PathBuf]) -> Option<PathBuf> {
    let text = std::fs::read_to_string(dir.join(".git")).ok()?;
    let gitdir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    let project = projects.iter().find(|p| {
        let worktrees = p.join(".git").join("worktrees");
        gitdir.starts_with(&worktrees) || worktrees.canonicalize().ok().zip(gitdir.canonicalize().ok()).is_some_and(|(w, g)| g.starts_with(w))
    })?;
    // Its back link gone, it is no one's worktree any more: left alone, not taken for a copy.
    let back = PathBuf::from(std::fs::read_to_string(gitdir.join("gitdir")).ok()?.trim());
    let here = dir.join(".git");
    let same = back == here || back.canonicalize().ok().zip(here.canonicalize().ok()).is_some_and(|(a, b)| a == b);
    (!same).then(|| project.clone())
}

/// Nothing under `path` written or created for `long`, by its files' change
/// times as well as their modification times — `rsync -a` and `cp -p` keep
/// the original's modification time, never its change time. A tree too big
/// to look through is taken as touched now.
fn untouched_for(path: &Path, long: Duration) -> bool {
    fn changed(meta: &std::fs::Metadata) -> Option<std::time::SystemTime> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let ctime = std::time::UNIX_EPOCH + Duration::new(meta.ctime().max(0) as u64, meta.ctime_nsec().clamp(0, 999_999_999) as u32);
            meta.modified().ok().max(Some(ctime))
        }
        #[cfg(not(unix))]
        {
            meta.modified().ok()
        }
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else { return false };
    let mut newest = changed(&meta);
    let mut budget = COPY_LOOK_ENTRIES;
    let mut stack = vec![path.to_owned()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            budget = budget.saturating_sub(1);
            if budget == 0 {
                return false;
            }
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
            newest = newest.max(changed(&meta));
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    newest.and_then(|at| at.elapsed().ok()).is_some_and(|ago| ago >= long)
}

/// The `origin` remote's URL in a repository's `.git` directory, read from
/// its config.
fn origin_url(git_dir: &Path) -> Option<String> {
    let config = std::fs::read_to_string(git_dir.join("config")).ok()?;
    let mut in_origin = false;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            in_origin = line.split_whitespace().collect::<String>() == "[remote\"origin\"]";
        } else if in_origin && let Some((key, value)) = line.split_once('=') && key.trim() == "url" {
            return Some(value.trim().to_owned());
        }
    }
    None
}

/// Whether two remotes name the same repository, however written: https or
/// ssh, with or without a user or `.git`, or a local path.
fn same_remote(a: &str, b: &str) -> bool {
    fn plain(url: &str) -> String {
        let url = url.trim().trim_end_matches('/').to_ascii_lowercase();
        let url = url.strip_suffix(".git").unwrap_or(&url);
        let url = url.split_once("://").map_or(url, |(_, rest)| rest);
        let url = url.rsplit_once('@').map_or(url, |(_, rest)| rest);
        url.trim_end_matches('/').replacen(':', "/", 1)
    }
    let (a, b) = (plain(a), plain(b));
    !a.is_empty() && a == b
}

/// A repository's root commits (none where git can't say).
fn root_commits(repo: &Path) -> Vec<String> {
    git_in(repo, &["rev-list", "--max-parents=0", "HEAD"]).map(|out| out.lines().map(str::to_owned).collect()).unwrap_or_default()
}

/// Packs git began and never finished (`objects/pack/tmp_pack_*`, from a
/// fetch, a gc or a repack cut short — often by a disk running out of room)
/// in each of `repos` — a project, a squad's folder, or a worktree of either
/// (its repository's common git folder is the one looked in): removed once
/// untouched for [`GIT_TMP_PACK_AFTER`], or at once while the disk is low,
/// and only while no git process works in that repository. Gigabytes each,
/// and git itself only prunes them after two weeks. What went, one line
/// each, for the log.
pub fn clear_git_garbage(repos: &[PathBuf]) -> Vec<String> {
    off_the_loop("disk::clear_git_garbage");
    let running = crate::leftovers::running();
    let mut done = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for repo in repos {
        let Some(git_dir) = common_git_dir(repo) else { continue };
        if seen.contains(&git_dir) {
            continue;
        }
        seen.push(git_dir.clone());
        let low = volume(&git_dir).is_some_and(|(_, free, total)| level_at(free, total, 100) >= DiskLevel::Low);
        done.extend(clear_tmp_packs(&git_dir, if low { Duration::ZERO } else { GIT_TMP_PACK_AFTER }, &running));
    }
    done
}

/// The common git folder of the checkout `repo` — its own `.git` folder, or
/// for a linked worktree the repository's, read from git's files (no git run).
fn common_git_dir(repo: &Path) -> Option<PathBuf> {
    let dot = repo.join(".git");
    let meta = std::fs::symlink_metadata(&dot).ok()?;
    if meta.is_dir() {
        return Some(dot);
    }
    let link = std::fs::read_to_string(&dot).ok()?;
    let admin = PathBuf::from(link.trim().strip_prefix("gitdir:")?.trim());
    let admin = if admin.is_relative() { repo.join(admin) } else { admin };
    let common = std::fs::read_to_string(admin.join("commondir")).ok()?;
    let common = PathBuf::from(common.trim());
    let common = if common.is_relative() { admin.join(common) } else { common };
    std::fs::canonicalize(&common).ok().filter(|c| c.join("objects").is_dir())
}

/// The folders git may work in for the repository whose common git folder
/// is `git_dir`: that folder, its main checkout, and its linked worktrees.
fn git_work_dirs(git_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![git_dir.to_owned()];
    if git_dir.file_name().is_some_and(|n| n == ".git")
        && let Some(main) = git_dir.parent()
    {
        dirs.push(main.to_owned());
    }
    for entry in std::fs::read_dir(git_dir.join("worktrees")).into_iter().flatten().flatten() {
        if let Ok(back) = std::fs::read_to_string(entry.path().join("gitdir"))
            && let Some(checkout) = Path::new(back.trim()).parent()
        {
            dirs.push(checkout.to_owned());
        }
    }
    dirs.iter().map(|d| std::fs::canonicalize(d).unwrap_or_else(|_| d.clone())).collect()
}

/// Whether a git process (`git`, `git-remote-https`, …) of `running` stands
/// in one of `dirs`: what writes a pack there may be it.
fn git_works_in(running: &[crate::leftovers::Standing], dirs: &[PathBuf]) -> bool {
    running.iter().any(|p| {
        let git = p.exe.as_deref().and_then(Path::file_name).is_some_and(|n| n.to_string_lossy().starts_with("git"));
        git && p.cwd.as_deref().is_some_and(|cwd| dirs.iter().any(|d| cwd.starts_with(d)))
    })
}

/// [`clear_git_garbage`] for one repository's common git folder: its
/// `tmp_pack_*` untouched for `after` removed, unless git works in it now.
fn clear_tmp_packs(git_dir: &Path, after: Duration, running: &[crate::leftovers::Standing]) -> Vec<String> {
    let pack = git_dir.join("objects").join("pack");
    let stale: Vec<(PathBuf, u64)> = std::fs::read_dir(&pack)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("tmp_pack_"))
        .filter_map(|e| {
            let meta = e.metadata().ok().filter(std::fs::Metadata::is_file)?;
            let old = meta.modified().ok().and_then(|at| at.elapsed().ok()).is_some_and(|ago| ago >= after);
            old.then(|| (e.path(), meta.len()))
        })
        .collect();
    if stale.is_empty() {
        return Vec::new();
    }
    if git_works_in(running, &git_work_dirs(git_dir)) {
        return vec![format!("left {} unfinished git packs in {}: git is working there", stale.len(), pack.display())];
    }
    stale
        .into_iter()
        .filter(|(path, _)| std::fs::remove_file(path).is_ok())
        .map(|(path, bytes)| format!("removed {} ({} MB git left unfinished)", path.display(), bytes / MB))
        .collect()
}

/// What `git count-objects -v` says of a repository, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GitObjects {
    /// Loose objects, and their size.
    pub loose: u64,
    pub loose_bytes: u64,
    pub packs: u64,
    pub pack_bytes: u64,
}

impl GitObjects {
    /// Read from `git count-objects -v`'s lines (sizes in KiB).
    pub fn parse(text: &str) -> GitObjects {
        let mut out = GitObjects::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once(':') else { continue };
            let value: u64 = value.trim().parse().unwrap_or_default();
            match key.trim() {
                "count" => out.loose = value,
                "size" => out.loose_bytes = value * 1024,
                "packs" => out.packs = value,
                "size-pack" => out.pack_bytes = value * 1024,
                _ => {}
            }
        }
        out
    }
}

/// A repack equipe runs itself, now that a squad's folder never runs git's
/// own automatic gc: git's is started by any commit, whatever room is left,
/// and a repack that runs out of room leaves gigabytes of unfinished packs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repack {
    /// The loose objects into one new pack (`git repack -d`).
    Loose,
    /// Every pack into one (`git repack -a -d`).
    All,
}

/// Loose objects past this many get packed (git's own `gc.auto`).
pub const REPACK_LOOSE: u64 = 6700;
/// Packs past this many get packed into one (git's own `gc.autoPackLimit`).
pub const REPACK_PACKS: u64 = 50;
/// How long a repack may take before it is stopped (what it left is swept later).
const REPACK_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// The repack `objects` calls for, given `free` bytes on its disk at level
/// `level`: only while the disk is fine, and only with twice what it would
/// write free — a pack is written whole before the old ones go.
pub fn repack_plan(objects: GitObjects, free: u64, level: DiskLevel) -> Option<Repack> {
    repack_plan_past(objects, free, level, REPACK_LOOSE, REPACK_PACKS)
}

/// [`repack_plan`] with how many loose objects and packs call for one given.
fn repack_plan_past(objects: GitObjects, free: u64, level: DiskLevel, loose: u64, packs: u64) -> Option<Repack> {
    if level != DiskLevel::Ok {
        return None;
    }
    if objects.packs > packs && free >= 2 * (objects.pack_bytes + objects.loose_bytes) {
        return Some(Repack::All);
    }
    if objects.loose > loose && free >= 2 * objects.loose_bytes {
        return Some(Repack::Loose);
    }
    None
}

/// A squad's folder repacked when it calls for it and the disk has room
/// ([`repack_plan`]), git's own gc kept off meanwhile. What was done, for the log.
pub fn repack_if_room(repo: &Path) -> Option<String> {
    off_the_loop("disk::repack_if_room");
    let git_dir = common_git_dir(repo)?;
    let (_, free, total) = volume(&git_dir)?;
    repack_with(repo, free, level_at(free, total, 100), REPACK_LOOSE, REPACK_PACKS)
}

/// [`repack_if_room`] with the room given, not read off the volume, and
/// how many loose objects and packs call for a repack.
fn repack_with(repo: &Path, free: u64, level: DiskLevel, loose: u64, packs: u64) -> Option<String> {
    let quiet = ["-c", "gc.auto=0", "-c", "maintenance.auto=false"];
    let mut count = git_command(repo);
    count.args(quiet).args(["count-objects", "-v"]);
    let out = output_within(count, GIT_TIMEOUT).ok().filter(|o| o.status.success())?;
    let objects = GitObjects::parse(&String::from_utf8_lossy(&out.stdout));
    let plan = repack_plan_past(objects, free, level, loose, packs)?;
    let mut repack = git_command(repo);
    repack.args(quiet).args(["repack", "-d", "-q"]);
    if plan == Repack::All {
        repack.arg("-a");
    }
    let started = Instant::now();
    let what = match plan {
        Repack::Loose => format!("{} loose objects ({} MB)", objects.loose, objects.loose_bytes / MB),
        Repack::All => format!("{} packs ({} MB)", objects.packs, objects.pack_bytes / MB),
    };
    Some(match output_within(repack, REPACK_TIMEOUT) {
        Ok(o) if o.status.success() => format!("repacked {what} in {} in {}s", repo.display(), started.elapsed().as_secs()),
        Ok(o) => format!("couldn't repack {what} in {}: {}", repo.display(), String::from_utf8_lossy(&o.stderr).trim()),
        Err(err) => format!("couldn't repack {what} in {}: {err}", repo.display()),
    })
}

/// How long design QA's pictures of a ticket that isn't open are kept.
pub const DESIGN_QA_KEPT: Duration = Duration::from_secs(3 * 24 * 60 * 60);

/// A squad's design QA folder (`<squad>/design-qa`: each precheck's `T-<n>`
/// and each daily batch's `B-<n>`, gigabytes of screenshots each): those of
/// a ticket not among `open` untouched for `kept` removed. What went and
/// what stays, with their sizes, for the log.
pub fn sweep_design_qa(dir: &Path, open: &[TicketId], kept: Duration) -> Vec<String> {
    off_the_loop("disk::sweep_design_qa");
    let mut gone = (0usize, 0u64);
    let mut stays = (0usize, 0u64);
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_prefix("T-").or_else(|| name.strip_prefix("B-")).and_then(|n| n.parse::<TicketId>().ok()) else { continue };
        let path = entry.path();
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let bytes = du(&path);
        if !open.contains(&id) && last_touched(&path).and_then(|t| t.elapsed().ok()).is_some_and(|ago| ago >= kept) && std::fs::remove_dir_all(&path).is_ok() {
            gone = (gone.0 + 1, gone.1 + bytes);
        } else {
            stays = (stays.0 + 1, stays.1 + bytes);
        }
    }
    if gone.0 == 0 {
        return Vec::new();
    }
    vec![format!(
        "removed {} design QA folders of tickets done with in {} ({} MB); {} stay ({} MB)",
        gone.0,
        dir.display(),
        gone.1 / MB,
        stays.0,
        stays.1 / MB
    )]
}

/// When a folder or what is right in it last changed.
fn last_touched(dir: &Path) -> Option<std::time::SystemTime> {
    let own = std::fs::metadata(dir).and_then(|m| m.modified()).ok();
    std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| e.metadata().and_then(|m| m.modified()).ok()).chain(own).max()
}

/// The bytes of the files under `dir`, links not followed.
fn du(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_owned()];
    while let Some(at) = stack.pop() {
        for entry in std::fs::read_dir(&at).into_iter().flatten().flatten() {
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total += meta.len();
            }
        }
    }
    total
}

/// Build output in a worktree whose ticket is done with — merged or
/// cancelled — given back at once; the worktree and branch stay. Returns what
/// went, one line each, for the log.
pub fn clear_builds(home: &Path, worktree: &Path) -> Vec<String> {
    off_the_loop("disk::clear_builds");
    let roots = [home.join("worktrees")];
    let mut done = Vec::new();
    if !worktree.join(".git").is_file() {
        return done;
    }
    for build in build_dirs(worktree) {
        if removable(&build, &roots) && std::fs::remove_dir_all(&build).is_ok() {
            done.push(format!("cleared {}", build.display()));
        }
    }
    done
}

/// The phone recordings of a squad's tickets that are done with, deleted:
/// `tickets` is every ticket of the squad, with whether it is still open and
/// its words — a recording an open ticket names (a bug filed with its clip)
/// stays until that ticket is done too. What went, for the log.
pub fn sweep_recordings(squad_home: &Path, tickets: &[(TicketId, bool, String)]) -> Vec<String> {
    off_the_loop("disk::sweep_recordings");
    let root = squad_home.join(crate::phone::RECORDINGS);
    let mut done = Vec::new();
    for entry in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        let dir = entry.path();
        let Some(id) = entry.file_name().to_str().and_then(|n| n.strip_prefix("T-")).and_then(|n| n.parse::<TicketId>().ok()) else { continue };
        if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let open = tickets.iter().any(|(t, open, _)| *t == id && *open);
        let named = tickets.iter().any(|(_, open, words)| *open && words.contains(&*dir.to_string_lossy()));
        let known = tickets.iter().any(|(t, ..)| *t == id);
        if known && !open && !named && std::fs::remove_dir_all(&dir).is_ok() {
            done.push(format!("deleted T-{id}'s phone recordings"));
        }
    }
    done
}

/// Whether an AVD named `name` is ticket `id`'s: `acme_T126_qa` (`squad`'s),
/// or a bare `T126_…` / `t126_…` when no other squad has that number open.
fn ticket_avd(name: &str, id: TicketId, squad: &str, shared: bool) -> bool {
    let own = crate::phone::android::avd_name(squad);
    let rest = match name.strip_prefix(&own).and_then(|r| r.strip_prefix('_')) {
        Some(rest) => rest,
        None if !shared => name,
        None => return false,
    };
    [format!("T{id}"), format!("t{id}")].iter().any(|tag| rest == tag || rest.strip_prefix(tag.as_str()).is_some_and(|r| r.starts_with(['_', '-', '.'])))
}

/// The Android emulators made for ticket `id`, stopped and deleted with it.
pub fn clear_avds(id: TicketId, squad: &str, shared: bool) -> Vec<String> {
    use crate::phone::{android, exec::Real};
    off_the_loop("disk::clear_avds");
    let dir = android::avd_home();
    let mut done = Vec::new();
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        let Some(name) = file.strip_suffix(".ini") else { continue };
        if !ticket_avd(name, id, squad, shared) {
            continue;
        }
        if let Some(adb) = android::adb_path()
            && let Some(serial) = android::serial_of(&Real, &adb, name)
        {
            android::shutdown(&Real, &adb, &serial);
        }
        let _ = std::fs::remove_dir_all(dir.join(format!("{name}.avd")));
        if std::fs::remove_file(entry.path()).is_ok() {
            done.push(format!("deleted emulator {name}"));
        }
    }
    done
}

/// Whether a simulator named `name` is ticket `id`'s: `T126 iPhone 17 Pro`,
/// `T-126 …`, `acme T126 …` (`squad` given) — not `T1260 …`.
fn ticket_simulator(name: &str, id: TicketId, squad: Option<&str>) -> bool {
    let name = squad.and_then(|s| name.strip_prefix(s)).map_or(name, str::trim_start);
    [format!("T{id}"), format!("T-{id}")].iter().any(|tag| name == tag || name.strip_prefix(tag.as_str()).is_some_and(|rest| rest.starts_with([' ', '-', '_', '·'])))
}

/// The simulators made for ticket `id` (named for it, as the mobile role is
/// told to), shut down and deleted once the ticket is done with: each holds a
/// booted iPhone's memory and gigabytes of disk. `squad`'s own names always;
/// a bare `T<id>` only when `shared` is false (no other squad has that
/// number open). What went, for the log.
pub fn clear_simulators(id: TicketId, squad: &str, shared: bool) -> Vec<String> {
    off_the_loop("disk::clear_simulators");
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    let simctl = |args: &[&str]| {
        let mut command = std::process::Command::new("xcrun");
        command.arg("simctl").args(args);
        output_within(command, Duration::from_secs(60)).ok().filter(|o| o.status.success())
    };
    let Some(list) = simctl(&["list", "devices", "-j"]) else { return Vec::new() };
    let Ok(list) = serde_json::from_slice::<serde_json::Value>(&list.stdout) else { return Vec::new() };
    let mut done = Vec::new();
    for device in list["devices"].as_object().into_iter().flat_map(|runtimes| runtimes.values()).filter_map(|d| d.as_array()).flatten() {
        let (Some(name), Some(udid)) = (device["name"].as_str(), device["udid"].as_str()) else { continue };
        let ours = ticket_simulator(name, id, Some(squad)) && (name.starts_with(squad) || !shared);
        if !ours {
            continue;
        }
        if device["state"].as_str() == Some("Booted") {
            simctl(&["shutdown", udid]);
        }
        if simctl(&["delete", udid]).is_some() {
            done.push(format!("deleted simulator {name} ({udid})"));
        }
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_simulator_is_a_tickets_by_its_name() {
        assert!(ticket_simulator("T126 iPhone 17 Pro", 126, None));
        assert!(ticket_simulator("T-126 Media", 126, None));
        assert!(ticket_simulator("T126", 126, None));
        assert!(ticket_simulator("acme T126 iPhone", 126, Some("acme")));
        assert!(!ticket_simulator("T1260 iPhone", 126, None));
        assert!(!ticket_simulator("iPhone 17 Pro", 126, None));
        assert!(!ticket_simulator("Test T126", 126, None));
        assert!(ticket_simulator("acme T126 qa iPhone 17 Pro", 126, Some("acme")), "the phone tools' own name");
    }

    #[test]
    fn an_emulator_is_a_tickets_by_its_name() {
        assert!(ticket_avd("acme_T126_qa", 126, "acme", true), "the squad's own, even when the number is shared");
        assert!(ticket_avd("t126_api35", 126, "acme", false), "one made by hand, the number not shared");
        assert!(!ticket_avd("t126_api35", 126, "acme", true));
        assert!(!ticket_avd("acme_T1260_qa", 126, "acme", false));
        assert!(!ticket_avd("other_T126_qa", 126, "acme", true));
        assert!(!ticket_avd("Pixel_9", 126, "acme", false));
    }

    #[test]
    fn recordings_go_with_their_ticket_unless_an_open_ticket_names_them() {
        let home = std::env::temp_dir().join(format!("equipe-disk-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let root = home.join(crate::phone::RECORDINGS);
        for id in [5, 6, 7, 8] {
            std::fs::create_dir_all(root.join(format!("T-{id}"))).unwrap();
            std::fs::write(root.join(format!("T-{id}/flow.mp4")), b"v").unwrap();
        }
        let clip = root.join("T-7/flow.mp4").to_string_lossy().into_owned();
        let tickets = [(5, false, String::new()), (6, true, String::new()), (7, false, String::new()), (9, true, format!("Pay fails: see {clip}"))];
        let gone = sweep_recordings(&home, &tickets);
        assert_eq!(gone, vec!["deleted T-5's phone recordings".to_owned()]);
        assert!(root.join("T-6").is_dir(), "its ticket is open");
        assert!(root.join("T-7").is_dir(), "an open bug names its clip");
        assert!(root.join("T-8").is_dir(), "no ticket known of that number: left alone");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `<home>/squads/<squad>/review-copies/<name>`, made with a file in it.
    fn review_copy(home: &Path, squad: &str, name: &str) -> PathBuf {
        let dir = crate::journal::squad_dir(home, squad).join(crate::review_gate::COPIES).join(name);
        fill(&dir.join("node_modules"), 2 * MB as usize);
        dir
    }

    #[test]
    fn only_a_folder_named_t_and_digits_is_a_review_copy() {
        assert_eq!(review_copy_ticket("T-12"), Some(12));
        for name in ["T-96x", "T-012", "T-", "t-12", "T12", "T-12.bak", "T--3", "notes"] {
            assert_eq!(review_copy_ticket(name), None, "{name}");
        }
        assert_eq!(crate::review_gate::copy_dir(Path::new("/h/squads/acme"), 7).file_name().and_then(|n| n.to_str()).and_then(review_copy_ticket), Some(7), "what copy_dir makes reads back");
    }

    #[test]
    fn a_closed_reviews_copy_is_removed_and_a_link_is_never_followed() {
        let root = scratch("review-copy");
        let home = root.join("equipe");
        let copy = review_copy(&home, "acme", "T-7");
        let kept = clear_review_copy(&home, "acme", 7, &[]);
        assert_eq!(kept, Ok(Vec::new()));
        assert!(std::fs::symlink_metadata(&copy).is_err(), "the copy is gone");
        assert_eq!(clear_review_copy(&home, "acme", 7, &[]), Ok(Vec::new()), "none there: nothing to do");
        // A link in its place (made by hand) goes nowhere: what it points at stays.
        let elsewhere = root.join("persons");
        fill(&elsewhere, 4096);
        std::os::unix::fs::symlink(&elsewhere, copy.parent().unwrap().join("T-8")).unwrap();
        assert_eq!(clear_review_copy(&home, "acme", 8, &[]), Ok(Vec::new()));
        assert!(elsewhere.join("blob").exists(), "never through a link");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_sweep_removes_closed_and_gone_reviews_copies_and_keeps_open_ones_and_other_names() {
        let root = scratch("review-sweep");
        let home = root.join("equipe");
        let done = review_copy(&home, "acme", "T-3");
        let cancelled = review_copy(&home, "acme", "T-4");
        let gone = review_copy(&home, "acme", "T-5");
        let open = review_copy(&home, "acme", "T-6");
        let newer = review_copy(&home, "acme", "T-9");
        let odd = review_copy(&home, "acme", "T-96x");
        let note = crate::journal::squad_dir(&home, "acme").join(crate::review_gate::COPIES).join("T-10");
        std::fs::write(&note, b"a file, not a copy").unwrap();
        let others = review_copy(&home, "other", "T-3");
        // T-3 done and T-4 cancelled (not open), T-5 never made or long pruned, T-6 open; T-9 came after the read.
        let squads = [SquadTickets { squad: "acme".into(), open: vec![6], last: 8 }];
        let lines = tidy_review_copies(&home, &squads, &[]);
        for dir in [&done, &cancelled, &gone] {
            assert!(std::fs::symlink_metadata(dir).is_err(), "{} stays: {lines:?}", dir.display());
            assert!(lines.iter().any(|l| l.contains(&*dir.to_string_lossy()) && l.contains("removed")), "{lines:?}");
        }
        assert!(open.join("node_modules/blob").exists(), "its review is still open");
        assert!(newer.join("node_modules/blob").exists(), "a review started after its tickets were read");
        assert!(odd.join("node_modules/blob").exists(), "not named T-<n>: not equipe's");
        assert!(note.is_file(), "a file is never a copy");
        assert!(others.join("node_modules/blob").exists(), "a squad not listed is left alone");
        assert!(tidy_review_copies(&home, &squads, &[]).is_empty(), "nothing more to do");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_disk_cleaner_gives_back_closed_reviews_copies_on_its_own() {
        let tree = Tree::new();
        let closed = review_copy(&tree.home, "acme", "T-2");
        let cancelled = review_copy(&tree.home, "acme", "T-3");
        let open = review_copy(&tree.home, "acme", "T-4");
        let started = review_copy(&tree.home, "acme", "T-9");
        let odd = review_copy(&tree.home, "acme", "T-96x");
        let known = Known {
            home: tree.home.clone(),
            tickets: vec![
                tree.ticket(2, TicketStatus::Done, None, None),
                tree.ticket(3, TicketStatus::Cancelled, None, None),
                tree.ticket(4, TicketStatus::Review, None, None),
            ],
            ..Known::default()
        };
        let (items, _) = scan(&known, SCAN_BUDGET);
        let canon = |p: &Path| p.parent().unwrap().canonicalize().unwrap().join(p.file_name().unwrap());
        let item = |p: &Path| items.iter().find(|i| i.kind == DiskKind::ReviewCopy && (i.path == p || i.path == canon(p))).unwrap_or_else(|| panic!("no copy at {}: {items:#?}", p.display()));
        assert!(certain(item(&closed)) && certain(item(&cancelled)), "{items:#?}");
        assert!(item(&closed).bytes >= MB && item(&closed).ticket == Some(2));
        assert_eq!((item(&open).safe, item(&open).why), (false, DiskWhy::OpenTicket));
        assert_eq!((item(&started).safe, item(&started).why), (false, DiskWhy::InUse), "a ticket newer than any known: just started");
        assert!(!items.iter().any(|i| i.path.ends_with("T-96x")), "not named T-<n>: never listed");
        let cleaned = clean_certain(&known);
        assert_eq!(cleaned.removed.len(), 2, "{cleaned:?}");
        assert!(std::fs::symlink_metadata(&closed).is_err() && std::fs::symlink_metadata(&cancelled).is_err());
        assert!(open.exists() && started.exists() && odd.exists());
    }

    const G: u64 = GB;

    #[test]
    fn levels_enter_at_their_threshold() {
        let total = 500 * G;
        assert_eq!(next_level(DiskLevel::Ok, 40 * G, total, false), DiskLevel::Ok);
        assert_eq!(next_level(DiskLevel::Ok, 14 * G, total, false), DiskLevel::Low);
        assert_eq!(next_level(DiskLevel::Ok, 4 * G, total, false), DiskLevel::Critical);
        assert_eq!(next_level(DiskLevel::Ok, G / 2, total, false), DiskLevel::Full);
        // A small disk is low at a tenth of it.
        assert_eq!(next_level(DiskLevel::Ok, 9 * G, 100 * G, false), DiskLevel::Low);
        assert_eq!(next_level(DiskLevel::Ok, 11 * G, 100 * G, false), DiskLevel::Ok);
    }

    #[test]
    fn a_small_volume_builds_with_what_it_has() {
        // A hosted team's 4 GB volume: critical under 600 MB, full under 200 MB — not 5 GB and 1 GB.
        let total = 4 * G;
        assert_eq!(next_level(DiskLevel::Ok, 2 * G, total, false), DiskLevel::Ok);
        assert_eq!(next_level(DiskLevel::Ok, 500 * MB, total, false), DiskLevel::Critical);
        assert_eq!(next_level(DiskLevel::Ok, 150 * MB, total, false), DiskLevel::Full);
        assert_eq!(next_level(DiskLevel::Critical, 3 * G, total, false), DiskLevel::Ok, "a clean clears it");
        // A big disk keeps the fixed thresholds.
        assert_eq!(next_level(DiskLevel::Ok, 4 * G, 500 * G, false), DiskLevel::Critical);
    }

    #[test]
    fn a_level_is_left_only_with_room_to_spare() {
        let total = 500 * G;
        // Just past 5 GB: still critical; past 6 GB, low.
        assert_eq!(next_level(DiskLevel::Critical, 5 * G + G / 2, total, false), DiskLevel::Critical);
        assert_eq!(next_level(DiskLevel::Critical, 6 * G + G / 2, total, false), DiskLevel::Low);
        // Low until 18 GB.
        assert_eq!(next_level(DiskLevel::Low, 16 * G, total, false), DiskLevel::Low);
        assert_eq!(next_level(DiskLevel::Low, 19 * G, total, false), DiskLevel::Ok);
        // A big clean goes all the way at once.
        assert_eq!(next_level(DiskLevel::Full, 40 * G, total, false), DiskLevel::Ok);
        // Full holds until 1.2 GB.
        assert_eq!(next_level(DiskLevel::Full, G + G / 10, total, false), DiskLevel::Full);
        assert_eq!(next_level(DiskLevel::Full, 2 * G, total, false), DiskLevel::Critical);
        // Worse is at once, whatever the margin.
        assert_eq!(next_level(DiskLevel::Low, 4 * G, total, false), DiskLevel::Critical);
    }

    #[test]
    fn a_write_with_no_room_is_full_whatever_the_count() {
        assert_eq!(next_level(DiskLevel::Ok, 40 * G, 500 * G, true), DiskLevel::Full);
    }

    #[test]
    fn hovering_at_an_edge_changes_the_level_once() {
        let total = 500 * G;
        let mut level = DiskLevel::Ok;
        let mut changes = 0;
        for free in [15 * G + 1, 15 * G - 1, 15 * G + 1, 15 * G - 1, 16 * G, 14 * G, 17 * G] {
            let next = next_level(level, free, total, false);
            changes += usize::from(next != level);
            level = next;
        }
        assert_eq!((level, changes), (DiskLevel::Low, 1));
    }

    #[test]
    fn the_plist_says_the_containers_free_space() {
        let plist = "<dict>\n\t<key>APFSContainerFree</key>\n\t<integer>12861775872</integer>\n\t<key>APFSContainerSize</key>\n\t<integer>494384795648</integer>";
        assert_eq!(plist_integer(plist, "APFSContainerFree"), Some(12_861_775_872));
        assert_eq!(plist_integer(plist, "Nope"), None);
    }

    #[test]
    fn the_tightest_volume_is_the_one_told() {
        let dir = scratch("probe");
        let status = probe(&[dir.clone(), dir.join("not-yet")]).unwrap();
        assert!(status.total > 0 && status.free <= status.total);
        assert_eq!(status.path, dir);
    }

    // ── a temporary tree ──

    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn scratch(name: &str) -> PathBuf {
        static SWEPT: std::sync::Once = std::sync::Once::new();
        crate::scratch::sweep_once(&SWEPT, "equipe-disk-");
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("equipe-disk-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn fill(dir: &Path, bytes: usize) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("blob"), vec![7u8; bytes]).unwrap();
    }

    /// equipe's home with a repository `site` and a worktree per ticket.
    struct Tree {
        home: PathBuf,
        repo: PathBuf,
        outside: PathBuf,
    }

    impl Tree {
        fn new() -> Self {
            let root = scratch("tree");
            let (home, repo, outside) = (root.join("equipe"), root.join("site"), root.join("persons"));
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "-q", "-b", "main"]);
            git(&repo, &["config", "user.name", "T"]);
            git(&repo, &["config", "user.email", "t@example.com"]);
            std::fs::write(repo.join(".gitignore"), "target\nnode_modules\ndist/\n").unwrap();
            std::fs::create_dir_all(repo.join("build")).unwrap();
            std::fs::write(repo.join("build/release.sh"), "echo ok\n").unwrap();
            git(&repo, &["add", "-A"]);
            git(&repo, &["commit", "-q", "-m", "init"]);
            fill(&outside, 4096);
            Tree { home, repo, outside }
        }

        /// A worktree for ticket `id`, with a `target/` of `bytes`.
        fn worktree(&self, id: TicketId, bytes: usize) -> PathBuf {
            let path = self.home.join("worktrees").join("site").join(format!("t{id}-6ad1cb4a"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            git(&self.repo, &["worktree", "add", "-q", "-b", &format!("equipe/t{id}"), &path.to_string_lossy()]);
            fill(&path.join("target").join("debug"), bytes);
            path.canonicalize().unwrap()
        }

        fn ticket(&self, id: TicketId, status: TicketStatus, merged: Option<bool>, worktree: Option<&Path>) -> KnownTicket {
            KnownTicket { squad: "acme".into(), id, status, merged, worktree: worktree.map(Path::to_owned), project: Some(self.repo.clone()) }
        }
    }

    // Its folder goes with it: one run left 140 MB of them.
    impl Drop for Tree {
        fn drop(&mut self) {
            if let Some(root) = self.home.parent() {
                let _ = std::fs::remove_dir_all(root);
            }
        }
    }

    fn find<'a>(items: &'a [DiskItem], kind: DiskKind, path: &Path) -> &'a DiskItem {
        items.iter().find(|i| i.kind == kind && i.path == path).unwrap_or_else(|| panic!("no {kind:?} at {}: {items:#?}", path.display()))
    }

    #[test]
    fn only_a_finished_tickets_work_goes_on_its_own_and_the_rest_waits_for_a_yes() {
        let tree = Tree::new();
        let merged = tree.worktree(1, 3 * MB as usize);
        let cancelled = tree.worktree(2, 2 * MB as usize);
        let orphan = tree.worktree(5, 2 * MB as usize);
        let not_merged = tree.worktree(7, 2 * MB as usize);
        let known = Known {
            home: tree.home.clone(),
            tickets: vec![
                tree.ticket(1, TicketStatus::Done, Some(true), None),
                tree.ticket(2, TicketStatus::Cancelled, None, None),
                tree.ticket(7, TicketStatus::Done, Some(false), None),
            ],
            ..Known::default()
        };
        let (items, _) = scan(&known, SCAN_BUDGET);
        assert!(certain(find(&items, DiskKind::Worktree, &merged)) && certain(find(&items, DiskKind::Worktree, &cancelled)));
        assert!(!certain(find(&items, DiskKind::Worktree, &orphan)), "no ticket keeps it: the person says");
        assert!(!certain(find(&items, DiskKind::Worktree, &not_merged)), "not in main yet: never");
        let cleaned = clean_certain(&known);
        assert!(cleaned.auto && cleaned.freed >= 5 * MB, "{cleaned:?}");
        assert!(!merged.exists() && !cancelled.exists(), "a finished ticket's work went");
        assert!(orphan.exists() && not_merged.exists(), "the rest stays for the person's yes");
    }

    #[test]
    fn what_isnt_equipes_is_cleared_only_with_the_command_a_look_lists() {
        let tree = Tree::new();
        let user = tree.home.parent().unwrap().join("user");
        let npm = user.join(".npm/_cacache");
        std::fs::create_dir_all(&npm).unwrap();
        std::fs::write(npm.join("blob"), vec![0u8; (CACHE_FROM + MB) as usize]).unwrap();
        let known = Known { home: tree.home.clone(), user_home: Some(user.clone()), ..Known::default() };
        let (items, _) = scan(&known, SCAN_BUDGET);
        let item = find(&items, DiskKind::Npm, &npm);
        assert!(!item.safe && item.command.as_deref() == Some("npm cache clean --force"));
        assert_eq!(clear_other(&known, "made-up").skipped, vec![("made-up".to_owned(), DiskWhy::Needed)], "an id no look lists runs nothing");
        // Whatever the command does here (npm may be missing), it's the listed one.
        let done = clear_other(&known, &item.id);
        assert_eq!(done.removed.len() + done.skipped.len(), 1);
    }

    #[test]
    fn worktrees_are_sized_and_told_safe_only_when_their_ticket_is_done_with() {
        let tree = Tree::new();
        let merged = tree.worktree(1, 3 * MB as usize);
        let cancelled = tree.worktree(2, 2 * MB as usize);
        let open = tree.worktree(3, 2 * MB as usize);
        let dirty = tree.worktree(4, 2 * MB as usize);
        std::fs::write(dirty.join("README.md"), "half done\n").unwrap();
        let orphan = tree.worktree(5, 2 * MB as usize);
        let busy = tree.worktree(6, 2 * MB as usize);
        let not_merged = tree.worktree(7, 2 * MB as usize);
        let known = Known {
            home: tree.home.clone(),
            tickets: vec![
                tree.ticket(1, TicketStatus::Done, Some(true), None),
                tree.ticket(2, TicketStatus::Cancelled, None, None),
                tree.ticket(3, TicketStatus::Review, None, Some(&open)),
                tree.ticket(4, TicketStatus::Done, Some(true), None),
                tree.ticket(6, TicketStatus::InProgress, None, Some(&busy)),
                tree.ticket(7, TicketStatus::Done, Some(false), None),
            ],
            in_use: vec![busy.clone()],
            ..Known::default()
        };
        let (items, partial) = scan(&known, SCAN_BUDGET);
        assert!(!partial);
        let build = find(&items, DiskKind::WorktreeBuild, &merged.join("target"));
        assert!(build.safe && build.why == DiskWhy::Merged && build.bytes >= 3 * MB && build.ticket == Some(1), "{build:?}");
        assert_eq!(build.label, "T-1 · site · target/");
        assert!(find(&items, DiskKind::Worktree, &merged).safe);
        assert_eq!(find(&items, DiskKind::Worktree, &cancelled).why, DiskWhy::Cancelled);
        assert_eq!(find(&items, DiskKind::Worktree, &orphan).why, DiskWhy::NoTicket);
        for (path, why) in [(&open, DiskWhy::OpenTicket), (&dirty, DiskWhy::Uncommitted), (&busy, DiskWhy::InUse), (&not_merged, DiskWhy::NotMerged)] {
            let item = find(&items, DiskKind::Worktree, path);
            assert!(!item.safe && item.why == why, "{item:?}");
            assert!(!find(&items, DiskKind::WorktreeBuild, &path.join("target")).safe);
        }
        // A worktree's own bytes leave out its build output.
        assert!(find(&items, DiskKind::Worktree, &merged).bytes < MB);
        // What equipe may give back comes first, biggest first.
        assert!(items[0].safe && items[0].path == merged.join("target"));
    }

    #[test]
    fn a_build_folder_of_sources_is_not_build_output() {
        let tree = Tree::new();
        let path = tree.worktree(1, MB as usize * 2);
        fill(&path.join("dist"), MB as usize * 2);
        fill(&path.join("packages").join("web").join("node_modules"), MB as usize * 2);
        let dirs = build_dirs(&path);
        assert!(dirs.contains(&path.join("target")) && dirs.contains(&path.join("dist")) && dirs.contains(&path.join("packages/web/node_modules")), "{dirs:?}");
        // `build/` holds a script git tracks: left alone.
        assert!(!dirs.contains(&path.join("build")));
    }

    #[test]
    fn cleaning_gives_back_what_is_safe_and_nothing_else() {
        let tree = Tree::new();
        let merged = tree.worktree(1, 3 * MB as usize);
        let open = tree.worktree(3, 2 * MB as usize);
        let dirty = tree.worktree(4, 2 * MB as usize);
        std::fs::write(dirty.join("README.md"), "half done\n").unwrap();
        let known = Known {
            home: tree.home.clone(),
            tickets: vec![tree.ticket(1, TicketStatus::Done, Some(true), None), tree.ticket(3, TicketStatus::Review, None, Some(&open)), tree.ticket(4, TicketStatus::Cancelled, None, None)],
            ..Known::default()
        };
        let (items, _) = scan(&known, SCAN_BUDGET);
        // Everything asked for, the unsafe too: only the safe goes.
        let ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
        let done = clean(&known, &ids);
        assert!(!merged.exists(), "the finished worktree went");
        assert!(open.join("target").exists() && dirty.join("target").exists() && dirty.join("README.md").exists());
        assert!(done.freed >= 3 * MB, "{done:?}");
        assert!(done.skipped.iter().any(|(id, why)| id.contains("t4-") && *why == DiskWhy::Uncommitted), "{done:?}");
        // Its branch stays.
        git(&tree.repo, &["rev-parse", "--verify", "equipe/t1"]);
        // A made-up id does nothing.
        let none = clean(&known, &[format!("worktree:{}", tree.outside.display()), format!("build_cache:{}", tree.repo.display())]);
        assert_eq!(none.removed.len(), 0);
        assert!(tree.outside.join("blob").exists() && tree.repo.join(".gitignore").exists());
    }

    #[test]
    fn attachments_the_person_sent_are_told_apart_and_go_only_when_they_pick_the_old_ones() {
        use std::io::Write as _;
        let tree = Tree::new();
        let home = &tree.home;
        let put = |name: &str, bytes: usize, days: u64| {
            let (mut file, path) = crate::gateway::create_upload(home, name, Some(equipe_protocol::rpc::UploadKind::File)).unwrap();
            file.write_all(&vec![1u8; bytes]).unwrap();
            file.set_modified(std::time::SystemTime::now() - Duration::from_secs(days * 24 * 3600)).unwrap();
            path
        };
        let draft = put("draft.txt", 2 * MB as usize, 0);
        let recent = put("recent.txt", 2 * MB as usize, 2);
        let old = put("old.txt", 3 * MB as usize, 31);
        crate::kept::keep(home, &format!("[file: {}] [file: {}]", recent.display(), old.display()));
        let known = Known { home: home.clone(), ..Known::default() };
        let (items, _) = scan(&known, SCAN_BUDGET);
        let uploads = crate::gateway::uploads_dir(home);
        let of = |why: DiskWhy| items.iter().find(|i| i.path == uploads && i.why == why).unwrap_or_else(|| panic!("no {why:?}: {items:#?}"));
        // The room each takes on disk: its bytes, and a block or so more.
        let about = |bytes: u64, n: u64| (n * MB..n * MB + 64 * 1024).contains(&bytes);
        let rest = of(DiskWhy::Needed);
        assert!(rest.kind == DiskKind::Uploads && about(rest.bytes, 2), "the draft, apart: {rest:?}");
        let sent = of(DiskWhy::Sent);
        assert!(sent.kind == DiskKind::Attachments && about(sent.bytes, 2) && !sent.safe, "{sent:?}");
        let long_ago = of(DiskWhy::SentLongAgo).clone();
        assert!(long_ago.kind == DiskKind::Attachments && about(long_ago.bytes, 3) && long_ago.safe, "{long_ago:?}");
        assert!(!certain(&long_ago), "never given back on equipe's own");
        assert_eq!(clean_certain(&known).freed, 0);
        assert!(old.exists());
        let report = DiskReport { items: items.clone(), ..DiskReport::default() };
        assert_eq!(report.reclaimable(), 0, "not part of everything equipe may give back");
        // The person picks them: only the old ones go, and are kept no more.
        let done = clean(&known, &[long_ago.id.clone(), sent.id.clone()]);
        assert_eq!((done.freed, done.removed.clone()), (long_ago.bytes, vec![long_ago.id.clone()]), "{done:?}");
        assert!(!old.exists() && recent.exists() && draft.exists());
        assert!(!crate::kept::names(home).contains(old.file_name().unwrap().to_str().unwrap()));
    }

    #[test]
    fn links_out_of_equipes_folders_are_never_followed() {
        let tree = Tree::new();
        let merged = tree.worktree(1, MB as usize * 2);
        // A link in the build output to the person's files, and a build folder that is a link.
        std::os::unix::fs::symlink(&tree.outside, merged.join("target").join("persons")).unwrap();
        std::os::unix::fs::symlink(&tree.outside, merged.join("node_modules")).unwrap();
        // A member's build folder that is a link out.
        let builds = tree.home.join("cache").join("build").join("acme");
        std::fs::create_dir_all(&builds).unwrap();
        std::os::unix::fs::symlink(&tree.outside, builds.join("frontend")).unwrap();
        let known = Known { home: tree.home.clone(), tickets: vec![tree.ticket(1, TicketStatus::Done, Some(true), None)], ..Known::default() };
        let (items, _) = scan(&known, SCAN_BUDGET);
        assert!(!items.iter().any(|i| i.path.starts_with(&tree.outside) || i.path == merged.join("node_modules") || i.path == builds.join("frontend")), "{items:#?}");
        let build = find(&items, DiskKind::WorktreeBuild, &merged.join("target"));
        assert!(build.bytes < 3 * MB, "the link's target isn't counted");
        let ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
        clean(&known, &ids);
        assert!(!merged.exists());
        assert!(tree.outside.join("blob").exists(), "the person's files stay");
    }

    #[test]
    fn nothing_outside_equipes_folders_is_removable() {
        let tree = Tree::new();
        let roots = roots(&tree.home);
        let inside = tree.home.join("cache").join("build").join("acme").join("pm");
        fill(&inside, 10);
        assert!(removable(&inside, &roots));
        assert!(!removable(&tree.outside, &roots));
        assert!(!removable(&tree.home, &roots), "never a root itself");
        assert!(!removable(&tree.home.join("..").join("persons"), &roots));
        // Through a linked folder that leads out.
        std::os::unix::fs::symlink(&tree.outside, tree.home.join("away")).unwrap();
        assert!(!removable(&tree.home.join("away").join("blob"), &roots));
    }

    #[test]
    fn members_build_folders_are_safe_unless_one_builds_now() {
        let tree = Tree::new();
        let builds = tree.home.join("cache").join("build").join("acme");
        fill(&builds.join("frontend").join("debug"), 2 * MB as usize);
        fill(&builds.join("backend").join("debug"), 2 * MB as usize);
        let known = Known { home: tree.home.clone(), building: vec![builds.join("backend")], ..Known::default() };
        let (items, _) = scan(&known, SCAN_BUDGET);
        let front = find(&items, DiskKind::BuildCache, &builds.join("frontend"));
        assert!(front.safe && front.why == DiskWhy::Rebuildable && front.label == "frontend · acme", "{front:?}");
        let back = find(&items, DiskKind::BuildCache, &builds.join("backend"));
        assert!(!back.safe && back.why == DiskWhy::InUse);
        let done = clean(&known, &[front.id.clone(), back.id.clone()]);
        assert!(!builds.join("frontend").exists() && builds.join("backend").exists());
        assert_eq!(done.removed, vec![front.id.clone()]);
    }

    /// Cargo building in `dir` (a profile): its lock held until dropped.
    fn building_in(dir: &Path) -> std::fs::File {
        std::fs::create_dir_all(dir).unwrap();
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(dir.join(".cargo-build-lock")).unwrap();
        lock.lock().unwrap();
        lock
    }

    #[test]
    fn a_working_members_incremental_cache_goes_between_its_builds() {
        let tree = Tree::new();
        let back = tree.home.join("cache").join("build").join("acme").join("backend");
        fill(&back.join("debug").join("deps"), 2 * MB as usize);
        fill(&back.join("debug").join("incremental"), 2 * MB as usize);
        let known = Known { home: tree.home.clone(), building: vec![back.clone()], ..Known::default() };
        let (items, _) = scan(&known, SCAN_BUDGET);
        let cache = find(&items, DiskKind::BuildCache, &back.join("debug").join("incremental"));
        assert!(cache.safe && cache.label == "backend · acme · debug/incremental/", "{cache:?}");
        let whole = find(&items, DiskKind::BuildCache, &back);
        assert!(!whole.safe && whole.bytes < 3 * MB, "the cache isn't counted twice: {whole:?}");

        // While cargo builds there it isn't offered, and a click from before takes nothing.
        let held = building_in(&back.join("debug"));
        assert!(!scan(&known, SCAN_BUDGET).0.iter().any(|i| i.path == cache.path));
        assert!(clean(&known, std::slice::from_ref(&cache.id)).removed.is_empty());
        assert!(back.join("debug").join("incremental").exists());
        drop(held);

        // Let go: free again — after a moment, if a fork elsewhere in this process held it too.
        let removed = (0..100).map(|_| clean(&known, std::slice::from_ref(&cache.id)).removed).find(|r| !r.is_empty() || { std::thread::sleep(Duration::from_millis(10)); false });
        assert_eq!(removed, Some(vec![cache.id.clone()]));
        assert!(!back.join("debug").join("incremental").exists() && back.join("debug").join("deps").exists());
    }

    #[test]
    fn a_build_folder_being_built_in_is_never_removed() {
        let tree = Tree::new();
        let front = tree.home.join("cache").join("build").join("acme").join("frontend");
        fill(&front.join("debug").join("deps"), 2 * MB as usize);
        let known = Known { home: tree.home.clone(), ..Known::default() };
        let item = find(&scan(&known, SCAN_BUDGET).0, DiskKind::BuildCache, &front).clone();
        // A build began after the look: the folder stays, and says why.
        let held = building_in(&front.join("debug"));
        let done = clean(&known, std::slice::from_ref(&item.id));
        assert!(done.removed.is_empty() && done.skipped == vec![(item.id.clone(), DiskWhy::InUse)] && front.exists());
        drop(held);
    }

    #[test]
    fn a_short_disk_trims_only_caches_no_build_needs() {
        let tree = Tree::new();
        let builds = tree.home.join("cache").join("build").join("acme");
        fill(&builds.join("pm").join("debug").join("incremental"), MB as usize);
        fill(&builds.join("pm").join("debug").join("deps"), MB as usize);
        fill(&builds.join("qa").join("aarch64-apple-darwin").join("debug").join("incremental"), MB as usize);
        fill(&builds.join("mobile").join("debug").join("incremental"), MB as usize);
        let held = building_in(&builds.join("mobile").join("debug"));
        let (freed, done) = trim_builds(&tree.home, DiskLevel::Low);
        assert!(!builds.join("pm").join("debug").join("incremental").exists() && builds.join("pm").join("debug").join("deps").exists());
        assert!(!builds.join("qa").join("aarch64-apple-darwin").join("debug").join("incremental").exists(), "per target too");
        assert!(builds.join("mobile").join("debug").join("incremental").exists(), "cargo builds there now");
        assert!(done.len() == 2 && freed >= 2 * MB, "{done:?} {freed}");
        drop(held);

        // Nearly full: a whole folder nobody built in for days goes too.
        let old = std::time::SystemTime::now() - STALE_AFTER - Duration::from_secs(60);
        for dir in [builds.join("pm"), builds.join("pm").join("debug")] {
            std::fs::File::open(&dir).unwrap().set_modified(old).unwrap();
        }
        trim_builds(&tree.home, DiskLevel::Low);
        assert!(builds.join("pm").exists(), "only when nearly full");
        trim_builds(&tree.home, DiskLevel::Critical);
        assert!(!builds.join("pm").exists() && builds.join("mobile").join("debug").exists());
    }

    #[test]
    fn a_full_disk_gives_back_every_build_folder_no_build_is_using_however_recent() {
        let tree = Tree::new();
        let builds = tree.home.join("cache").join("build").join("acme");
        for member in ["frontend", "backend", "mobile"] {
            fill(&builds.join(member).join("debug").join("deps"), MB as usize);
        }
        let held = building_in(&builds.join("mobile").join("debug"));
        trim_builds(&tree.home, DiskLevel::Critical);
        assert!(builds.join("frontend").exists(), "built today: kept while there is a little room");
        let (freed, done) = trim_builds(&tree.home, DiskLevel::Full);
        assert!(!builds.join("frontend").exists() && !builds.join("backend").exists(), "{done:?}");
        assert!(builds.join("mobile").join("debug").join("deps").exists(), "cargo builds there now");
        assert!(freed >= 2 * MB);
        drop(held);
    }

    #[test]
    fn an_old_log_keeps_its_last_part() {
        let tree = Tree::new();
        let log = tree.home.join("daemon.log");
        let line = "equipe: something happened\n";
        std::fs::write(&log, line.repeat((LOG_PAST as usize / line.len()) + 1000)).unwrap();
        let known = Known { home: tree.home.clone(), ..Known::default() };
        let (items, _) = scan(&known, SCAN_BUDGET);
        let item = find(&items, DiskKind::Log, &log);
        assert!(item.safe && item.why == DiskWhy::OldLog);
        clean(&known, std::slice::from_ref(&item.id));
        let kept = std::fs::read_to_string(&log).unwrap();
        assert!(kept.len() as u64 <= LOG_KEEP && kept.starts_with("equipe:") && kept.ends_with('\n'));
    }

    #[test]
    fn project_build_output_is_reported_with_its_command_never_cleaned() {
        let tree = Tree::new();
        fill(&tree.repo.join("target").join("debug"), 60 * MB as usize);
        let agent = tree.repo.join(".claude").join("worktrees").join("agent-1");
        git(&tree.repo, &["worktree", "add", "-q", "-b", "agent-1", &agent.to_string_lossy()]);
        fill(&agent.join("target").join("debug"), 60 * MB as usize);
        let known = Known { home: tree.home.clone(), projects: vec![("acme".into(), tree.repo.clone())], ..Known::default() };
        let (items, _) = scan(&known, SCAN_BUDGET);
        let own = find(&items, DiskKind::ProjectBuild, &tree.repo.join("target"));
        assert!(!own.safe && own.why == DiskWhy::NotEquipes && own.command.as_deref() == Some(format!("rm -rf {}", tree.repo.join("target").display()).as_str()));
        let theirs = find(&items, DiskKind::ProjectBuild, &agent.join("target"));
        assert_eq!(theirs.label, "site · .claude/worktrees/agent-1/target/");
        clean(&known, &[own.id.clone(), theirs.id.clone()]);
        assert!(tree.repo.join("target").exists() && agent.join("target").exists());
    }

    #[test]
    fn a_look_stops_at_its_budget_and_says_so() {
        let tree = Tree::new();
        let builds = tree.home.join("cache").join("build").join("acme").join("pm");
        for n in 0..2000 {
            std::fs::create_dir_all(builds.join(format!("d{n}"))).unwrap();
        }
        fill(&builds, 2 * MB as usize);
        let known = Known { home: tree.home.clone(), ..Known::default() };
        let (_, partial) = scan(&known, Duration::ZERO);
        assert!(partial);
    }

    #[test]
    fn a_finished_tickets_build_output_goes_and_its_worktree_stays() {
        let tree = Tree::new();
        let path = tree.worktree(1, 2 * MB as usize);
        std::fs::write(path.join("notes.md"), "kept\n").unwrap();
        let done = clear_builds(&tree.home, &path);
        assert_eq!(done.len(), 1);
        assert!(!path.join("target").exists() && path.join("notes.md").exists());
        // Never outside equipe's worktrees.
        fill(&tree.repo.join("target"), 10);
        assert!(clear_builds(&tree.home, &tree.repo).is_empty());
        assert!(tree.repo.join("target").exists());
    }

    // ── finished tickets' temporary folders ──

    /// Make `path` and what is right in it look untouched for `ago`.
    fn age(path: &Path, ago: Duration) {
        let at = std::time::SystemTime::now() - ago;
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            let _ = std::fs::File::open(entry.path()).and_then(|f| f.set_modified(at));
        }
        std::fs::File::open(path).and_then(|f| f.set_modified(at)).unwrap();
    }

    #[test]
    fn a_temporary_folder_is_a_tickets_only_by_a_name_made_for_it() {
        assert_eq!(ticket_temp_name("equipe-t430-gradle"), Some(TempName::Equipe(430)));
        assert_eq!(ticket_temp_name("equipe-t506-apk.6kf9ay"), Some(TempName::Equipe(506)));
        assert_eq!(ticket_temp_name("equipe-t510.adt4ab"), Some(TempName::Equipe(510)));
        assert_eq!(ticket_temp_name("equipe-t12"), Some(TempName::Equipe(12)));
        assert_eq!(ticket_temp_name("t105-design-qa.WXlKO4"), Some(TempName::Bare(105)));
        assert_eq!(ticket_temp_name("t1-review-9b640aa"), Some(TempName::Bare(1)));
        assert_eq!(ticket_temp_name("t757"), Some(TempName::Bare(757)));
        assert_eq!(ticket_temp_name("t773-main"), Some(TempName::Bare(773)));
        assert_eq!(ticket_temp_name("t67-build"), Some(TempName::Bare(67)));
        assert_eq!(ticket_temp_name("t510.adt4ab"), Some(TempName::Bare(510)));
        assert_eq!(ticket_temp_name("t644src"), Some(TempName::Loose(644)));
        assert_eq!(ticket_temp_name("t17venv"), Some(TempName::Loose(17)));
        for not in ["t1.png", "t1.json", "t-1", "t0", "t.x", "equipe-telemetry-1", "equipe-t", "equipe-tx-1", "equipe-t07-x", "t-12", "tmp", "equipe-t12x", "xt12-a"] {
            assert_eq!(ticket_temp_name(not), None, "{not}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_finished_tickets_temporary_folders_go_on_their_own_and_open_ones_stay() {
        let tree = Tree::new();
        let tmp = tree.home.parent().unwrap().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let old = Duration::from_secs(2 * 60 * 60);
        let folder = |name: &str, age_by: Duration| {
            let path = tmp.join(name);
            fill(&path, 2 * MB as usize);
            age(&path, age_by);
            path
        };
        let gradle = folder("equipe-t1-gradle", old);
        let reviewing = folder("equipe-t2-shots", old);
        let fresh = folder("equipe-t3-copy", Duration::ZERO);
        let cancelled = folder("equipe-t4.x1", old);
        let bare = folder("t1-design-qa.abc", old);
        let bare_alone = folder("t4", old);
        let loose = folder("t1src", old);
        let person = folder("t16", old);
        let elsewhere_open = folder("equipe-t9-copy", old);
        let unknown = folder("equipe-t77-copy", old);
        // A link named like one: never followed, never removed.
        std::os::unix::fs::symlink(&tree.outside, tmp.join("equipe-t1-link")).unwrap();
        let mut acme = vec![
            tree.ticket(1, TicketStatus::Done, Some(true), None),
            tree.ticket(2, TicketStatus::Review, None, None),
            tree.ticket(3, TicketStatus::Done, Some(true), None),
            tree.ticket(4, TicketStatus::Cancelled, None, None),
            tree.ticket(9, TicketStatus::Done, Some(true), None),
        ];
        // Another squad's T-9 is still open: its number's folders are left alone.
        acme.push(KnownTicket { squad: "other".into(), ..tree.ticket(9, TicketStatus::InProgress, None, None) });
        let known = Known { home: tree.home.clone(), tickets: acme, temp: vec![tmp.clone()], ..Known::default() };

        let (items, _) = scan(&known, SCAN_BUDGET);
        let temps: Vec<&DiskItem> = items.iter().filter(|i| i.kind == DiskKind::TicketTemp).collect();
        let at = |p: &Path| temps.iter().find(|i| i.path == p).copied();
        assert!(at(&gradle).is_some_and(|i| certain(i) && i.why == DiskWhy::Merged && i.ticket == Some(1) && i.bytes >= 2 * MB));
        assert!(at(&cancelled).is_some_and(|i| certain(i) && i.why == DiskWhy::Cancelled));
        assert!(at(&fresh).is_some_and(|i| !i.safe && i.why == DiskWhy::InUse), "touched within the hour: someone may still be on it");
        assert!(at(&bare).is_some_and(|i| certain(i) && i.why == DiskWhy::Merged), "a member's `t<N>-…` name goes on its own too");
        assert!(at(&bare_alone).is_some_and(|i| certain(i) && i.why == DiskWhy::Cancelled), "so does a bare `t<N>`");
        let listed = at(&loose).expect("a name run into letters is reported");
        assert!(!listed.safe && listed.why == DiskWhy::NotEquipes && listed.command.as_deref() == Some(format!("rm -rf {}", loose.display()).as_str()), "{listed:?}");
        for left in [&reviewing, &person, &elsewhere_open, &unknown] {
            assert!(at(left).is_none(), "{} isn't a finished ticket's", left.display());
        }
        assert!(at(&tmp.join("equipe-t1-link")).is_none());

        let cleaned = clean_certain(&known);
        assert!(cleaned.freed >= 8 * MB, "{cleaned:?}");
        assert!(!gradle.exists() && !cancelled.exists() && !bare.exists() && !bare_alone.exists(), "a finished ticket's own folders went");
        for kept in [&reviewing, &fresh, &loose, &person, &elsewhere_open, &unknown] {
            assert!(kept.exists(), "{} stays", kept.display());
        }
        assert!(tmp.join("equipe-t1-link").exists() && tree.outside.join("blob").exists(), "the link and what it points at stay");
        // Asked for by id, one run into letters isn't equipe's to remove either.
        let asked = clean(&known, std::slice::from_ref(&listed.id));
        assert!(asked.removed.is_empty() && loose.exists(), "{asked:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_temporary_folder_is_removed_only_right_in_a_temporary_root() {
        let tree = Tree::new();
        let tmp = tree.home.parent().unwrap().join("tmp");
        let deeper = tmp.join("nested").join("equipe-t1-copy");
        fill(&deeper, 10);
        fill(&tmp.join("equipe-t1-copy"), 10);
        let roots = vec![tmp.clone()];
        assert!(temp_removable(&tmp.join("equipe-t1-copy"), &roots));
        assert!(!temp_removable(&deeper, &roots), "only right in the root");
        assert!(!temp_removable(&tmp.join("equipe-t1-copy"), &[]), "no roots, nothing");
        fill(&tmp.join("t1-copy"), 10);
        assert!(temp_removable(&tmp.join("t1-copy"), &roots));
        fill(&tmp.join("t1copy"), 10);
        assert!(!temp_removable(&tmp.join("t1copy"), &roots), "a name run into letters is the person's to remove");
    }

    #[cfg(unix)]
    #[test]
    fn a_gradle_home_has_its_daemons_stopped_before_it_goes_and_no_other_process_is_touched() {
        use std::os::unix::fs::PermissionsExt as _;
        let tree = Tree::new();
        let root = tree.home.parent().unwrap().to_owned();
        // A stand-in Gradle daemon: its command line names GradleDaemon.
        let bin = root.join("GradleDaemon");
        std::fs::write(&bin, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut daemon = std::process::Command::new(&bin).spawn().unwrap();
        // And a bystander whose pid a log names too, but isn't a Gradle daemon.
        let mut bystander = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let home = root.join("tmp").join("equipe-t1-gradle");
        let logs = home.join("daemon").join("8.9");
        std::fs::create_dir_all(&logs).unwrap();
        for pid in [daemon.id(), bystander.id(), 999_999] {
            std::fs::write(logs.join(format!("daemon-{pid}.out.log")), "log").unwrap();
        }
        let stopped = stop_gradle_daemons(&home);
        assert_eq!(stopped.len(), 1, "{stopped:?}");
        assert!(daemon.wait().is_ok(), "the daemon ended");
        assert!(bystander.try_wait().unwrap().is_none(), "the bystander runs on");
        let _ = bystander.kill();
        let _ = bystander.wait();
    }

    #[test]
    fn swift_and_gradle_build_folders_in_a_worktree_are_build_output() {
        let tree = Tree::new();
        let path = tree.worktree(1, 10);
        std::fs::write(path.join(".gitignore"), "target\n.build/\n.gradle/\n").unwrap();
        fill(&path.join("ios").join("App").join(".build"), 10);
        fill(&path.join("android").join(".gradle"), 10);
        let found = build_dirs(&path);
        assert!(found.contains(&path.join("ios/App/.build")) && found.contains(&path.join("android/.gradle")), "{found:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_finished_ticket_s_leftovers_are_stopped_with_its_folders_but_not_another_squads() {
        use std::process::{Command, Stdio};
        let tree = Tree::new();
        let tmp = tree.home.parent().unwrap().join("tmp");
        let run_in = |dir: &Path| {
            fill(dir, 10);
            Command::new("sleep").arg("60").current_dir(dir).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap()
        };
        let (mine, shared) = (tmp.join("t60-build"), tmp.join("t61"));
        let (mut a, mut b) = (run_in(&mine), run_in(&shared));
        let mut elsewhere = run_in(&tmp.join("t600-build"));
        std::thread::sleep(Duration::from_millis(300));
        let worktree = tree.worktree(60, 10);
        let mut inside = run_in(&worktree.join("web"));
        let mut kept = Command::new("sleep").arg("60").current_dir(&worktree).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        // Ticket 60's folders and worktree; the engine of a live session stands in the worktree too.
        let lines = clear_ticket_leftovers(60, std::slice::from_ref(&tmp), std::slice::from_ref(&worktree), &[kept.id()]);
        assert!(a.wait().is_ok() && inside.wait().is_ok(), "{lines:?}");
        assert!(!mine.exists() && shared.exists(), "its folder went, ticket 61's stays");
        for running in [&mut b, &mut elsewhere, &mut kept] {
            assert!(running.try_wait().unwrap().is_none(), "another ticket's process, and a live session's engine, run on");
        }
        // Another squad has a ticket 60 open: no scratch folder is touched, the worktree's own still are.
        let again = tmp.join("t60-again");
        let mut c = run_in(&again);
        std::thread::sleep(Duration::from_millis(300));
        clear_ticket_leftovers(60, &[], &[], &[]);
        assert!(again.exists() && c.try_wait().unwrap().is_none());
        for p in [&mut b, &mut c, &mut elsewhere, &mut kept] {
            let _ = p.kill();
            let _ = p.wait();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_held_by_a_process_left_running_is_found_though_it_never_goes_idle() {
        use std::process::{Command, Stdio};
        let tree = Tree::new();
        let tmp = tree.home.parent().unwrap().join("tmp");
        let path = tmp.join("t757");
        fill(&path, 2 * MB as usize);
        let mut dev = Command::new("sleep").arg("60").current_dir(&path).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let known = Known { home: tree.home.clone(), tickets: vec![tree.ticket(757, TicketStatus::Done, Some(true), None)], temp: vec![tmp.clone()], ..Known::default() };
        let (items, _) = scan(&known, SCAN_BUDGET);
        assert!(items.iter().any(|i| i.path == path && certain(i)), "fresh, but held: it is what a clean stops and removes");
        let cleaned = clean_certain(&known);
        assert!(!path.exists() && dev.wait().is_ok(), "{cleaned:?}");
    }

    // ── lanes' own temporary folders ──

    fn aged(path: &Path, hours: u64) {
        let at = std::time::SystemTime::now() - Duration::from_secs(hours * 3600);
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            let _ = std::fs::File::open(entry.path()).and_then(|f| f.set_modified(at));
        }
        std::fs::File::open(path).unwrap().set_modified(at).unwrap();
    }

    #[test]
    fn a_lanes_temporary_environment_names_one_folder_three_ways() {
        let env = lane_tmp_env(Path::new("/h/tmp/acme/t84"));
        assert_eq!(env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["TMPDIR", "TMP", "TEMP"]);
        assert!(env.iter().all(|(_, v)| v == "/h/tmp/acme/t84"));
        let home = Path::new("/h");
        assert_eq!(crate::journal::lane_tmp_dir(home, "acme", Some(84), "backend"), Path::new("/h/tmp/acme/t84"));
        assert_eq!(crate::journal::lane_tmp_dir(home, "acme", None, "backend"), Path::new("/h/tmp/acme/backend"));
        assert_eq!(crate::journal::lane_tmp_dir(home, "other", Some(84), "backend"), Path::new("/h/tmp/other/t84"));
    }

    #[cfg(unix)]
    #[test]
    fn a_finished_ticket_clears_its_squads_folder_and_stops_what_runs_in_it_and_no_other_squads() {
        use std::process::{Command, Stdio};
        let tree = Tree::new();
        let (mine, theirs) = (crate::journal::lane_tmp_dir(&tree.home, "acme", Some(84), "x"), crate::journal::lane_tmp_dir(&tree.home, "beta", Some(84), "x"));
        for dir in [&mine, &theirs] {
            fill(&dir.join("app"), 1000);
        }
        let run = |cwd: &Path| Command::new("sleep").arg("60").current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap();
        let (mut a, mut b) = (run(&mine.join("app")), run(&theirs));
        std::thread::sleep(Duration::from_millis(300));
        let done = clear_ticket_tmp(&tree.home, "acme", 84, &[]);
        assert!(done.iter().any(|l| l.contains("stopped process")) && done.iter().any(|l| l.starts_with("removed ")), "{done:?}");
        assert!(!mine.exists() && a.wait().is_ok(), "the lane's folder is gone and what ran there stopped");
        assert!(theirs.join("app/blob").exists() && b.try_wait().unwrap().is_none(), "beta's T-84 is its own");
        assert!(clear_ticket_tmp(&tree.home, "acme", 84, &[]).is_empty(), "nothing to do twice");
        let _ = (b.kill(), b.wait());
    }

    #[test]
    fn a_cleared_lane_logs_the_repeated_reads_it_saved_and_drops_their_state() {
        let tree = Tree::new();
        let lane = crate::journal::lane_tmp_dir(&tree.home, "acme", Some(7), "x");
        std::fs::create_dir_all(&lane).unwrap();
        let file = lane.join("notes.md");
        std::fs::write(&file, vec![b'a'; 4096]).unwrap();
        let read = serde_json::json!({ "session_id": "s1", "tool_name": "Read", "tool_input": { "file_path": file }, "cwd": "/" });
        assert!(crate::read_repeat::answer(&read, &lane).is_none());
        assert!(crate::read_repeat::answer(&read, &lane).is_some(), "the repeat is refused");
        assert!(lane.join(crate::read_repeat::STATE_DIR).is_dir());
        let done = clear_ticket_tmp(&tree.home, "acme", 7, &[]);
        assert!(done.iter().any(|l| l == "saved 1 repeated file read in 1 conversation"), "{done:?}");
        assert!(!lane.exists(), "the reads' state goes with the lane");
    }

    #[test]
    fn tidy_removes_tickets_no_longer_open_and_idle_desks_and_keeps_the_rest() {
        let tree = Tree::new();
        let dir = |squad: &str, name: &str| tree.home.join("tmp").join(squad).join(name);
        for (squad, name) in [("acme", "t1"), ("acme", "t2"), ("acme", "t3"), ("acme", "backend"), ("acme", "frontend"), ("beta", "t1"), ("beta", "t2"), ("gone", "t9")] {
            fill(&dir(squad, name), 100);
        }
        aged(&dir("acme", "backend"), 30);
        aged(&dir("acme", "frontend"), 2);
        // acme has T-2 open; beta has T-1 open and T-2 not; `gone` isn't known: left alone.
        let open = vec![("acme".to_owned(), vec![2]), ("beta".to_owned(), vec![1])];
        let done = tidy_lane_tmp_with(&tree.home, &open, &[], DESK_TMP_IDLE);
        assert_eq!(done.iter().filter(|l| l.starts_with("removed ")).count(), 4, "{done:?}");
        for (squad, name, kept) in [
            ("acme", "t1", false),
            ("acme", "t2", true),
            ("acme", "t3", false),
            ("acme", "backend", false),
            ("acme", "frontend", true),
            ("beta", "t1", true),
            ("beta", "t2", false),
            ("gone", "t9", true),
        ] {
            assert_eq!(dir(squad, name).exists(), kept, "{squad}/{name}");
        }
        assert!(tidy_lane_tmp_with(&tree.home, &open, &[], DESK_TMP_IDLE).is_empty());
    }

    #[test]
    fn a_desk_in_daily_use_still_gives_back_what_it_left_untouched_for_a_day() {
        let tree = Tree::new();
        let desk = tree.home.join("tmp").join("acme").join("pm");
        for name in ["web-deploy-old", "web-deploy-new"] {
            fill(&desk.join(name), 100);
        }
        std::fs::write(desk.join("old.log"), "x").unwrap();
        aged(&desk.join("web-deploy-old"), 30);
        let old_log = std::fs::File::open(desk.join("old.log")).unwrap();
        old_log.set_modified(std::time::SystemTime::now() - Duration::from_secs(30 * 3600)).unwrap();
        let done = tidy_lane_tmp_with(&tree.home, &[("acme".to_owned(), Vec::new())], &[], DESK_TMP_IDLE);
        assert_eq!(done.iter().filter(|l| l.starts_with("removed ")).count(), 2, "{done:?}");
        assert!(!desk.join("web-deploy-old").exists() && !desk.join("old.log").exists(), "a day untouched: given back");
        assert!(desk.join("web-deploy-new").join("blob").exists(), "in use: kept, and the desk with it");
    }

    #[test]
    fn while_the_disk_is_low_a_desk_gives_back_what_it_left_untouched_for_an_hour() {
        let tree = Tree::new();
        let desk = tree.home.join("tmp").join("acme").join("pm");
        for name in ["two-hours", "half-an-hour"] {
            fill(&desk.join(name), 100);
        }
        aged(&desk.join("two-hours"), 2);
        let at = std::time::SystemTime::now() - Duration::from_secs(30 * 60);
        std::fs::File::open(desk.join("half-an-hour").join("blob")).unwrap().set_modified(at).unwrap();
        std::fs::File::open(desk.join("half-an-hour")).unwrap().set_modified(at).unwrap();
        let open = [("acme".to_owned(), Vec::new())];
        assert!(tidy_lane_tmp_with(&tree.home, &open, &[], DESK_TMP_IDLE).is_empty(), "a day's rule: both stay");
        let done = tidy_lane_tmp_with(&tree.home, &open, &[], DESK_TMP_IDLE_LOW);
        assert_eq!(done.iter().filter(|l| l.starts_with("removed ")).count(), 1, "{done:?}");
        assert!(!desk.join("two-hours").exists() && desk.join("half-an-hour").join("blob").exists(), "low: an hour untouched goes, the rest stays");
    }

    /// The squad `acme` with the tree's repository, its open tickets `open`.
    fn acme(tree: &Tree, open: &[TicketId]) -> Vec<LaneSquad> {
        vec![LaneSquad { squad: "acme".into(), projects: vec![tree.repo.clone()], open: open.to_vec() }]
    }

    #[test]
    fn copies_of_a_project_are_found_in_open_tickets_and_desks_and_a_worktree_or_another_repo_is_not() {
        let tree = Tree::new();
        git(&tree.repo, &["remote", "add", "origin", "https://github.com/acme/site.git"]);
        std::fs::write(tree.repo.join("package.json"), r#"{ "name": "acme-site", "private": true }"#).unwrap();
        for name in ["app", "lib", "public"] {
            std::fs::create_dir_all(tree.repo.join(name)).unwrap();
            std::fs::write(tree.repo.join(name).join("index.ts"), "export {}\n").unwrap();
        }
        git(&tree.repo, &["add", "-A"]);
        git(&tree.repo, &["commit", "-q", "-m", "app"]);
        let lane = |name: &str| tree.home.join("tmp").join("acme").join(name);
        let (desk, t5, t6) = (lane("pm"), lane("t5"), lane("t6"));
        let clone = |to: &Path| git(&tree.home, &["clone", "-q", "--no-hardlinks", &tree.repo.to_string_lossy(), &to.to_string_lossy()]);
        // A desk's clone from the network, by another spelling of the same remote.
        clone(&desk.join("net"));
        git(&desk.join("net"), &["remote", "set-url", "origin", "git@github.com:Acme/site"]);
        // A local clone one level down, and a copy whose origin is gone: the same root commit.
        std::fs::create_dir_all(desk.join("deploy-1")).unwrap();
        clone(&desk.join("deploy-1").join("site"));
        clone(&desk.join("bare-copy"));
        git(&desk.join("bare-copy"), &["remote", "remove", "origin"]);
        // In an open ticket's folder: a copy without its `.git` (by its package
        // name), one by its top-level files alone, and a worktree copied whole.
        std::fs::create_dir_all(&t5).unwrap();
        clone(&t5.join("no-git"));
        std::fs::remove_dir_all(t5.join("no-git").join(".git")).unwrap();
        clone(&t5.join("by-files"));
        std::fs::remove_dir_all(t5.join("by-files").join(".git")).unwrap();
        std::fs::remove_file(t5.join("by-files").join("package.json")).unwrap();
        git(&tree.repo, &["worktree", "add", "-q", "--detach", &t5.join("preview").to_string_lossy(), "main"]);
        let cp = std::process::Command::new("cp").arg("-R").arg(t5.join("preview")).arg(t5.join("preview-copy")).status().unwrap();
        assert!(cp.success());
        // Not copies: another repository, a worktree checked out here, a stray folder.
        std::fs::create_dir_all(desk.join("other")).unwrap();
        git(&desk.join("other"), &["init", "-q"]);
        git(&desk.join("other"), &["remote", "add", "origin", "https://github.com/acme/other.git"]);
        git(&tree.repo, &["worktree", "add", "-q", "--detach", &desk.join("wt").to_string_lossy(), "main"]);
        fill(&t5.join("screenshots"), 100);
        // A ticket no longer open is tidy's, not this look's.
        clone(&t6.join("site"));
        let look = look_at_lane_tmp_with(&tree.home, &acme(&tree, &[5]), &[], None, TICKET_TMP_BUDGET);
        let found: Vec<(LaneTmp, PathBuf)> = look.copies.iter().map(|c| (c.lane.clone(), c.path.clone())).collect();
        let desk_lane = LaneTmp::Desk("pm".into());
        assert_eq!(
            found,
            [
                (LaneTmp::Ticket(5), t5.join("by-files")),
                (LaneTmp::Ticket(5), t5.join("no-git")),
                (LaneTmp::Ticket(5), t5.join("preview-copy")),
                (desk_lane.clone(), desk.join("bare-copy")),
                (desk_lane.clone(), desk.join("deploy-1").join("site")),
                (desk_lane, desk.join("net")),
            ],
            "{look:?}"
        );
        assert!(look.copies.iter().all(|c| c.project == tree.repo && !c.removed && c.squad == "acme"));
        assert!(look.log.is_empty() && look.over_budget.is_empty(), "the disk has room: nothing removed");
        assert!(desk.join("net").join(".git").is_dir() && t5.join("no-git").exists());
    }

    #[test]
    fn while_the_disk_is_low_an_untouched_copy_goes_even_in_an_open_ticket_and_the_worktree_and_what_was_touched_stay() {
        let tree = Tree::new();
        let t5 = tree.home.join("tmp").join("acme").join("t5");
        let clone = |to: &Path| git(&tree.home, &["clone", "-q", "--no-hardlinks", &tree.repo.to_string_lossy(), &to.to_string_lossy()]);
        clone(&t5.join("old-copy"));
        clone(&t5.join("fresh-copy"));
        git(&tree.repo, &["worktree", "add", "-q", "--detach", &t5.join("preview").to_string_lossy(), "main"]);
        // An old modification time is no age: `rsync -a` keeps the original's.
        aged(&t5.join("fresh-copy"), 48);
        std::thread::sleep(Duration::from_millis(1500));
        std::fs::write(t5.join("fresh-copy").join("edited.txt"), "now").unwrap();
        let idle = Some(Duration::from_secs(1));
        let look = look_at_lane_tmp_with(&tree.home, &acme(&tree, &[5]), &[], idle, TICKET_TMP_BUDGET);
        let removed: Vec<&Path> = look.copies.iter().filter(|c| c.removed).map(|c| c.path.as_path()).collect();
        assert_eq!(removed, [t5.join("old-copy").as_path()], "{look:?}");
        assert!(look.log.iter().any(|l| l.starts_with("removed ")), "{:?}", look.log);
        assert!(!t5.join("old-copy").exists() && t5.join("fresh-copy").join("edited.txt").exists());
        assert!(t5.join("preview").join(".git").is_file(), "a worktree checked out there is never a copy");
        // With room on the disk, nothing goes however old.
        let look = look_at_lane_tmp_with(&tree.home, &acme(&tree, &[5]), &[], None, TICKET_TMP_BUDGET);
        assert!(look.copies.iter().all(|c| !c.removed) && t5.join("fresh-copy").exists());
    }

    #[test]
    fn an_open_tickets_temporary_folder_past_its_budget_is_found_and_a_desk_or_a_closed_tickets_is_not() {
        let tree = Tree::new();
        let lane = |name: &str| tree.home.join("tmp").join("acme").join(name);
        fill(&lane("t5"), 3 * MB as usize);
        fill(&lane("t7"), 100);
        fill(&lane("t6"), 3 * MB as usize);
        fill(&lane("backend"), 3 * MB as usize);
        let look = look_at_lane_tmp_with(&tree.home, &acme(&tree, &[5, 7]), &[], None, 2 * MB);
        assert_eq!(look.over_budget.len(), 1, "{:?}", look.over_budget);
        let over = &look.over_budget[0];
        assert_eq!((over.squad.as_str(), over.ticket), ("acme", 5));
        assert!(over.bytes >= 3 * MB, "{}", over.bytes);
    }

    #[test]
    fn remotes_compare_however_written() {
        assert!(same_remote("https://github.com/acme/web.git", "git@github.com:acme/web"));
        assert!(same_remote("https://x-access-token:abc@github.com/Acme/web/", "ssh://git@github.com/acme/web.git"));
        assert!(!same_remote("https://github.com/acme/web", "https://github.com/acme/web-old"));
        assert!(!same_remote("", ""));
    }

    #[test]
    fn packs_git_left_unfinished_go_after_half_an_hour_and_real_packs_stay() {
        let tree = Tree::new();
        let git_dir = tree.repo.join(".git");
        let pack = git_dir.join("objects").join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        for name in ["tmp_pack_old", "tmp_pack_new", "pack-abc.pack"] {
            std::fs::write(pack.join(name), vec![1u8; 10]).unwrap();
        }
        for name in ["tmp_pack_old", "pack-abc.pack"] {
            age(&pack.join(name), Duration::from_secs(40 * 60));
        }
        let done = clear_tmp_packs(&git_dir, GIT_TMP_PACK_AFTER, &[]);
        assert_eq!(done.len(), 1, "{done:?}");
        assert!(!pack.join("tmp_pack_old").exists(), "untouched for 40 minutes: garbage");
        assert!(pack.join("tmp_pack_new").exists(), "maybe a fetch going on");
        assert!(pack.join("pack-abc.pack").exists(), "a real pack is never touched");
    }

    #[test]
    fn while_the_disk_is_low_every_unfinished_pack_goes_unless_git_works_in_that_repository() {
        let tree = Tree::new();
        let git_dir = tree.repo.join(".git");
        let pack = git_dir.join("objects").join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::write(pack.join("tmp_pack_now"), vec![1u8; 10]).unwrap();
        let sandbox = tree.worktree(4, 0);
        let git = |cwd: &Path| crate::leftovers::Standing { pid: 1, cwd: Some(cwd.to_owned()), exe: Some(PathBuf::from("/usr/bin/git")) };
        // A git running in one of its worktrees: what it writes may be that pack.
        let held = clear_tmp_packs(&git_dir, Duration::ZERO, &[git(&sandbox)]);
        assert!(held.len() == 1 && held[0].contains("git is working there"), "{held:?}");
        assert!(pack.join("tmp_pack_now").exists());
        // Another program there, or git in another repository, holds nothing back.
        let editor = crate::leftovers::Standing { pid: 2, cwd: Some(sandbox.clone()), exe: Some(PathBuf::from("/usr/bin/vim")) };
        let done = clear_tmp_packs(&git_dir, Duration::ZERO, &[editor, git(&tree.outside)]);
        assert_eq!(done.len(), 1, "{done:?}");
        assert!(!pack.join("tmp_pack_now").exists(), "the disk is low: no waiting");
    }

    #[test]
    fn a_worktree_is_swept_through_its_repositorys_common_git_folder() {
        let tree = Tree::new();
        let sandbox = tree.worktree(5, 0);
        let common = common_git_dir(&sandbox).expect("a worktree's repository");
        assert_eq!(common, tree.repo.join(".git").canonicalize().unwrap());
        assert_eq!(common_git_dir(&tree.repo), Some(tree.repo.join(".git")));
        assert_eq!(common_git_dir(&tree.outside), None, "no repository");
        let dirs = git_work_dirs(&common);
        assert!(dirs.contains(&tree.repo.canonicalize().unwrap()) && dirs.contains(&sandbox.canonicalize().unwrap()), "{dirs:?}");
        // A squad's folder and a worktree of it count once.
        std::fs::create_dir_all(common.join("objects/pack")).unwrap();
        std::fs::write(common.join("objects/pack/tmp_pack_x"), b"x").unwrap();
        age(&common.join("objects/pack/tmp_pack_x"), Duration::from_secs(3600));
        let done = clear_git_garbage(&[tree.repo.clone(), sandbox]);
        assert!(done.len() <= 1, "{done:?}");
    }

    #[test]
    fn a_repack_runs_only_while_the_disk_is_fine_with_twice_its_size_free() {
        let objects = GitObjects::parse("count: 7000\nsize: 2048\nin-pack: 10\npacks: 3\nsize-pack: 10240\nprune-packable: 0\ngarbage: 0\nsize-garbage: 0\n");
        assert_eq!(objects, GitObjects { loose: 7000, loose_bytes: 2048 * 1024, packs: 3, pack_bytes: 10240 * 1024 });
        assert_eq!(repack_plan(objects, 100 * GB, DiskLevel::Ok), Some(Repack::Loose));
        assert_eq!(repack_plan(objects, 4 * 1024 * 1024 - 1, DiskLevel::Ok), None, "less than twice the loose objects free");
        assert_eq!(repack_plan(objects, 100 * GB, DiskLevel::Low), None, "never while the disk is low");
        let many = GitObjects { packs: 60, ..objects };
        assert_eq!(repack_plan(many, 100 * GB, DiskLevel::Ok), Some(Repack::All));
        assert_eq!(repack_plan(many, 20 * 1024 * 1024, DiskLevel::Ok), Some(Repack::Loose), "room for the loose objects only");
        assert_eq!(repack_plan(GitObjects { loose: 10, ..objects }, 100 * GB, DiskLevel::Ok), None, "nothing to do");
    }

    #[test]
    fn a_repack_packs_a_folders_loose_objects_and_leaves_them_when_there_is_no_room() {
        let tree = Tree::new();
        for n in 0..3 {
            std::fs::write(tree.repo.join(format!("note-{n}.md")), format!("{n}\n")).unwrap();
            git(&tree.repo, &["add", "-A"]);
            git(&tree.repo, &["commit", "-q", "-m", "note"]);
        }
        let loose = || {
            let out = std::process::Command::new("git").arg("-C").arg(&tree.repo).args(["count-objects", "-v"]).output().unwrap();
            GitObjects::parse(&String::from_utf8_lossy(&out.stdout))
        };
        let before = loose();
        assert!(before.loose > 2, "{before:?}");
        assert_eq!(repack_with(&tree.repo, 0, DiskLevel::Ok, 2, REPACK_PACKS), None, "no room: left as it is");
        assert_eq!(repack_with(&tree.repo, 100 * GB, DiskLevel::Critical, 2, REPACK_PACKS), None);
        assert_eq!(loose().loose, before.loose);
        let done = repack_with(&tree.repo, 100 * GB, DiskLevel::Ok, 2, REPACK_PACKS).expect("repacked");
        assert!(done.starts_with("repacked"), "{done}");
        let after = loose();
        assert!(after.loose < before.loose && after.packs >= 1, "{after:?}");
    }

    #[test]
    fn design_qa_folders_of_tickets_done_with_go_after_three_days() {
        let dir = scratch("design-qa");
        for name in ["T-1", "B-2", "T-3", "B-4", "notes"] {
            fill(&dir.join(name).join("shots"), 1000);
            std::fs::write(dir.join(name).join("report.json"), "{}").unwrap();
        }
        let old = Duration::from_secs(4 * 24 * 3600);
        for name in ["T-1", "T-3", "B-4", "notes"] {
            for entry in ["shots", "report.json", ""] {
                age(&dir.join(name).join(entry), old);
            }
        }
        // T-3 is open still; B-2 was looked at lately.
        let done = sweep_design_qa(&dir, &[3], DESIGN_QA_KEPT);
        assert_eq!(done.len(), 1, "{done:?}");
        assert!(done[0].contains("removed 2 design QA folders") && done[0].contains("2 stay"), "{done:?}");
        assert!(!dir.join("T-1").exists() && !dir.join("B-4").exists());
        assert!(dir.join("B-2").exists() && dir.join("T-3").exists() && dir.join("notes").exists());
        assert!(sweep_design_qa(&dir, &[3], DESIGN_QA_KEPT).is_empty(), "nothing more");
    }

    #[test]
    fn the_report_lists_every_lanes_folder_and_gives_back_a_finished_tickets() {
        let tree = Tree::new();
        let dir = |squad: &str, name: &str| tree.home.join("tmp").join(squad).join(name);
        for (squad, name) in [("acme", "t1"), ("acme", "t2"), ("beta", "t1"), ("acme", "backend")] {
            fill(&dir(squad, name), 2 * MB as usize);
        }
        let ticket = |squad: &str, id, status| KnownTicket { squad: squad.into(), ..tree.ticket(id, status, Some(true), None) };
        let known = Known {
            home: tree.home.clone(),
            tickets: vec![ticket("acme", 1, TicketStatus::Done), ticket("acme", 2, TicketStatus::InProgress), ticket("beta", 1, TicketStatus::InProgress)],
            ..Known::default()
        };
        let (items, _) = scan(&known, SCAN_BUDGET);
        let lane = |squad: &str, name: &str| find(&items, DiskKind::LaneTemp, &dir(squad, name));
        assert!(lane("acme", "t1").safe && lane("acme", "t1").why == DiskWhy::Merged && certain(lane("acme", "t1")), "done in acme");
        assert!(!lane("beta", "t1").safe && lane("beta", "t1").why == DiskWhy::OpenTicket, "open in beta, though done in acme");
        assert!(!lane("acme", "t2").safe && !lane("acme", "backend").safe);
        assert_eq!(lane("acme", "t2").squad.as_deref(), Some("acme"));
        let cleaned = clean_certain(&known);
        assert!(!dir("acme", "t1").exists() && dir("beta", "t1").exists() && dir("acme", "t2").exists(), "{cleaned:?}");
    }
}
