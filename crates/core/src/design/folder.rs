//! Where a squad's design systems are and what they hold. The squad's own is
//! `design/` in its folder (`~/.equipe/squads/<squad>/home/design`), which
//! the designer's tasks land in when the person accepts them; a project with
//! a look of its own keeps one in its repository (`<repo>/design`); a ticket
//! in review whose worktree changed one shows it as a draft, and a ticket
//! still at work on one shows what it has made so far (a draft `working`).
//!
//! A folder counts when it holds `tokens.json` or `guidelines.md`. Files are
//! read only inside it — links resolved, nothing bigger than a limit — and
//! its pictures are the images in `assets/` and `components/` that pass
//! [`visuals::check`], the same check `read_image` makes when a screen asks.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use equipe_protocol::design::{Asset, AssetKind, DesignSystem, DraftOf, FlowMap};
use equipe_protocol::{TicketKind, TicketStatus};

use super::tokens::{self, Problem};
use crate::i18n::Lang;
use crate::visuals;

/// The folder's name, in the squad's folder and in a project.
pub const DIR: &str = "design";
pub const TOKENS: &str = "tokens.json";
pub const GUIDELINES: &str = "guidelines.md";
/// The designer's brief, and the folder design QA's reports land in.
pub const BRIEF: &str = "brand.md";
pub const QA: &str = "qa";
const PICTURE_DIRS: [&str; 2] = ["assets", "components"];
/// Every folder the stamp follows: the pictures', then the UI map's and
/// design QA's and the decisions' — walked last, so a big map never crowds
/// the pictures out.
const WATCHED_DIRS: [&str; 5] = [crate::taste::store::DECISIONS_DIR, QA, super::flows::DIR, "assets", "components"];
/// The files right in the folder the stamp follows.
const WATCHED_FILES: [&str; 5] = [TOKENS, GUIDELINES, BRIEF, crate::taste::store::NOTES_FILE, crate::taste::store::DECISIONS_FILE];
/// The biggest `tokens.json` read.
pub const TOKENS_MAX: u64 = 1 << 20;
/// How much of `guidelines.md` is sent: past it, cut with a word.
pub const GUIDELINES_MAX: usize = 256 << 10;
/// How many pictures, and how many files looked at to find them.
pub const ASSETS_MAX: usize = 240;
const FILES_MAX: usize = 5000;
const DEPTH_MAX: usize = 5;

/// One place a design system may be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub project: Option<String>,
    pub draft: Option<DraftOf>,
    pub dir: PathBuf,
    /// Where the pictures of its map with the person's real data are
    /// (`flows::live_dir`): an accepted system's only — a draft shows the
    /// repository's.
    pub live: Option<PathBuf>,
    /// The desktop app the person uses, as the screen they used last told
    /// it (`crate::looks`): what the map's pictures are held to. None: the
    /// one installed on this machine.
    pub installed: Option<crate::looks::PersonApp>,
}

/// Whether `dir` is a design system: a folder (not a link to one) with
/// `tokens.json` or `guidelines.md` in it, or a brand link (`inherit`).
pub fn is_design_dir(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) && [TOKENS, GUIDELINES, super::inherit::FILE].iter().any(|f| dir.join(f).is_file())
}

/// Where `squad`'s design systems are, or may be: its own (always, there or
/// not), each project's that has one, each draft a ticket in review has —
/// and the work a ticket in progress (or waiting on the person) is making in
/// its worktree, marked `working`, so the screen fills in as it lands.
pub fn places(home: &Path, squad: &str) -> Vec<Place> {
    let valid = crate::squads::valid_name(squad);
    let live = |project: Option<&str>| valid.then(|| super::flows::live_dir(home, squad, project));
    let installed = person_app(home);
    let mut out = vec![Place { project: None, draft: None, dir: crate::squad_home::path(home, squad).join(DIR), live: live(None), installed: installed.clone() }];
    let db = crate::journal::squad_dir(home, squad).join("squad.db");
    if !valid || !db.exists() {
        return out;
    }
    let Ok(journal) = crate::journal::Journal::open(&db) else { return out };
    for project in journal.projects().unwrap_or_default() {
        let dir = project.join(DIR);
        if is_design_dir(&dir) {
            let name = crate::board::project_name(&project);
            out.push(Place { live: live(Some(&name)), project: Some(name), draft: None, dir, installed: installed.clone() });
        }
    }
    for ticket in journal.tickets().unwrap_or_default() {
        let working = match ticket.status {
            TicketStatus::Review => false,
            TicketStatus::InProgress | TicketStatus::Waiting => true,
            _ => continue,
        };
        let Some(worktree) = ticket.worktree.as_ref() else { continue };
        let dir = worktree.join(DIR);
        if is_design_dir(&dir) {
            let project = if ticket.kind == TicketKind::Code { ticket.project.as_deref().map(crate::board::project_name) } else { None };
            out.push(Place { project, draft: Some(DraftOf { ticket: ticket.id, title: ticket.title.clone(), working }), dir, live: None, installed: None });
        }
    }
    out
}

/// The version of the desktop app the person uses (`crate::looks`), read
/// again once a screen told this process something new, or after
/// [`PERSON_EVERY`]: the folders are looked at far more often, and it asks
/// every squad's journal.
fn person_app(home: &Path) -> Option<crate::looks::PersonApp> {
    use std::sync::Mutex;
    use std::time::Instant;
    /// For which home, after how many looks told, when, and what was read.
    type Kept = (PathBuf, u64, Instant, Option<crate::looks::PersonApp>);
    static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
    let told = crate::looks::told();
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, then, when, version)) = kept.as_ref()
        && at == home
        && *then == told
        && when.elapsed() < PERSON_EVERY
    {
        return version.clone();
    }
    let version = crate::looks::person_app(home, super::flows::DESKTOP_APP);
    *kept = Some((home.to_owned(), told, Instant::now(), version.clone()));
    version
}

/// How long the person's app is taken as read.
const PERSON_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Where `squad`'s accepted design system of `project` is (`None`: the
/// squad's own, there or not) — not a draft's.
pub fn accepted_dir(home: &Path, squad: &str, project: Option<&str>) -> Option<PathBuf> {
    places(home, squad).into_iter().find(|p| p.draft.is_none() && p.project.as_deref() == project).map(|p| p.dir)
}

/// The files under `dir`'s picture folders, its UI map's and design QA's, and
/// its own three files: path and what the disk says of each. Links are
/// listed, not followed.
fn files(dir: &Path) -> Vec<(PathBuf, std::fs::Metadata)> {
    let mut out = Vec::new();
    for name in WATCHED_FILES {
        if let Ok(meta) = std::fs::symlink_metadata(dir.join(name)) {
            out.push((dir.join(name), meta));
        }
    }
    let mut stack: Vec<(PathBuf, usize)> = WATCHED_DIRS.iter().map(|d| (dir.join(d), 0)).collect();
    while let Some((at, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&at) else { continue };
        let mut entries: Vec<_> = entries.flatten().filter(|e| !e.file_name().to_string_lossy().starts_with('.')).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if out.len() >= FILES_MAX {
                return out;
            }
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
            if meta.is_dir() {
                if depth < DEPTH_MAX {
                    stack.push((entry.path(), depth + 1));
                }
            } else {
                out.push((entry.path(), meta));
            }
        }
    }
    out
}

/// A number that changes whenever any of `places` does: one appears or goes,
/// a file in one is added, removed, grows or is saved again. Only looks at
/// the disk's metadata, so it can be asked often.
pub fn stamp(places: &[Place]) -> u64 {
    let mut h = DefaultHasher::new();
    for place in places {
        place.dir.hash(&mut h);
        place.project.hash(&mut h);
        place.draft.as_ref().map(|d| (d.ticket, &d.title, d.working)).hash(&mut h);
        is_design_dir(&place.dir).hash(&mut h);
        // The person's app updated: their pictures may have gone stale.
        place.installed.hash(&mut h);
        for (path, meta) in files(&place.dir) {
            path.hash(&mut h);
            meta.len().hash(&mut h);
            meta.modified().ok().hash(&mut h);
            // A link's target counts too: retargeted, it shows something else.
            std::fs::metadata(&path).ok().map(|m| (m.len(), m.modified().ok())).hash(&mut h);
        }
        // The screens' latest checks, which their map shows.
        for path in check_records(&place.dir) {
            path.hash(&mut h);
            std::fs::metadata(&path).ok().map(|m| (m.len(), m.modified().ok())).hash(&mut h);
        }
        // The components' records, and the repository's registry and folders.
        for path in super::gallery::watched(&place.dir, repo_of(place)) {
            path.hash(&mut h);
            std::fs::metadata(&path).ok().map(|m| (m.len(), m.modified().ok())).hash(&mut h);
        }
        // The person's real-data pictures, shot again or taken away.
        for (path, meta) in place.live.as_deref().map(super::flows::live_files).unwrap_or_default() {
            path.hash(&mut h);
            meta.len().hash(&mut h);
            meta.modified().ok().hash(&mut h);
        }
    }
    h.finish()
}

/// The checks kept in `dir` (`lint::record`): a screen's is
/// `checks/<flow>/<screen>.json`, the rest right under `checks/` — not the
/// pictures drawn beside them, which are many.
fn check_records(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(dir.join(super::lint::record::DIR), 0)];
    while let Some((at, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&at) else { continue };
        for entry in entries.flatten() {
            if out.len() >= FILES_MAX {
                return out;
            }
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if kind.is_dir() && depth == 0 {
                stack.push((path, 1));
            } else if kind.is_file() && path.extension().is_some_and(|e| e == "json") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// The repository a project's design folder is in, where its code is.
fn repo_of(place: &Place) -> Option<&Path> {
    place.project.as_ref().and_then(|_| place.dir.parent())
}

/// Where file `name` in `dir` really is, when it is one and stays in `dir`.
pub(crate) fn within(dir: &Path, name: &str) -> Option<PathBuf> {
    let root = std::fs::canonicalize(dir).ok()?;
    let real = std::fs::canonicalize(dir.join(name)).ok()?;
    (real.starts_with(&root) && std::fs::metadata(&real).is_ok_and(|m| m.is_file())).then_some(real)
}

/// A file inside `dir`, no bigger than `max` — a link only when it stays in `dir`.
pub(crate) fn inside(dir: &Path, name: &str, max: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let real = within(dir, name)?;
    let mut bytes = Vec::new();
    std::fs::File::open(&real).ok()?.take(max + 1).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// What a picture is, by where it is and what it is called.
pub(super) fn kind_of(name: &str) -> AssetKind {
    let lower = name.to_ascii_lowercase();
    let mut parts = lower.split('/');
    let top = parts.next().unwrap_or_default();
    let sub = if top == "assets" { parts.next().unwrap_or_default() } else { "" };
    let file = lower.rsplit('/').next().unwrap_or_default();
    if top == "components" {
        AssetKind::Component
    } else if sub.starts_with("logo") || sub == "brand" || file.contains("logo") || file.contains("wordmark") || file.starts_with("mark") {
        AssetKind::Logo
    } else if sub.starts_with("icon") || file.contains("icon") {
        AssetKind::Icon
    } else if sub.starts_with("illustration") || sub.starts_with("illus") || sub == "art" {
        AssetKind::Illustration
    } else {
        AssetKind::Other
    }
}

/// The pictures in `dir`: images in `assets/` and `components/` that are
/// what they say and stay inside it, logos first.
pub fn assets(dir: &Path) -> Vec<Asset> {
    let Ok(root) = std::fs::canonicalize(dir) else { return Vec::new() };
    let mut out: Vec<Asset> = Vec::new();
    for (path, _) in files(dir) {
        if out.len() >= ASSETS_MAX {
            break;
        }
        let Ok(rel) = path.strip_prefix(dir) else { continue };
        let name = rel.to_string_lossy().replace('\\', "/");
        if !PICTURE_DIRS.iter().any(|d| name.starts_with(&format!("{d}/"))) || !visuals::is_image_name(&name) {
            continue;
        }
        let Ok(real) = visuals::check(&path, std::slice::from_ref(&root)) else { continue };
        let size = std::fs::metadata(&real).map(|m| m.len()).unwrap_or(0);
        out.push(Asset { path: real.to_string_lossy().into_owned(), kind: kind_of(&name), name, size });
    }
    out.sort_by_key(|a| (a.kind != AssetKind::Logo, a.kind == AssetKind::Component, a.name.clone()));
    out
}

/// A problem with `tokens.json`, in the person's language.
pub fn say(problem: &Problem, lang: Lang) -> String {
    let words = crate::i18n::core(lang);
    match problem {
        Problem::NotJson { line, column } => words.fill("design.problem_not_json", &[("line", line.to_string()), ("column", column.to_string())]),
        Problem::NotGroups => words.get("design.problem_not_groups").to_owned(),
        Problem::Stray { path } => words.fill("design.problem_stray", &[("path", path.clone())]),
        Problem::Unresolved { token, reference } => words.fill("design.problem_unresolved", &[("token", token.clone()), ("reference", reference.clone())]),
        Problem::Cycle { token } => words.fill("design.problem_cycle", &[("token", token.clone())]),
        Problem::Invalid { token, kind, value } => words.fill("design.problem_invalid", &[("token", token.clone()), ("kind", kind.clone()), ("value", value.clone())]),
        Problem::TooMany => words.fill("design.problem_too_many", &[("limit", tokens::MAX_TOKENS.to_string())]),
    }
}

/// What `place` holds, read.
pub fn read(place: &Place, lang: Lang) -> DesignSystem {
    let (mut system, owed) = read_owed(place, lang);
    if let Some(map) = system.flows.as_mut() {
        owed.settle().apply(map);
    }
    system
}

/// [`read`], all but which of its map's screens' code changed after their
/// pictures, which is owed (`flows::Owed`): only worked out for a system
/// that is shown.
fn read_owed(place: &Place, lang: Lang) -> (DesignSystem, super::flows::Owed) {
    let words = crate::i18n::core(lang);
    let mut system = DesignSystem { project: place.project.clone(), draft: place.draft.clone(), dir: place.dir.to_string_lossy().into_owned(), ..DesignSystem::default() };
    if !is_design_dir(&place.dir) {
        return (system, super::flows::Owed::default());
    }
    // A brand-linked project shows its resolved system.
    let resolved = super::inherit::resolve(&super::inherit::root(), &place.dir).and_then(Result::ok).map(|r| r.text.into_bytes());
    match resolved.or_else(|| inside(&place.dir, TOKENS, TOKENS_MAX)) {
        Some(bytes) if bytes.len() as u64 > TOKENS_MAX => system.problems.push(words.fill("design.problem_too_big", &[("file", TOKENS.into()), ("limit", format!("{} MB", TOKENS_MAX >> 20))])),
        Some(bytes) => {
            let parsed = tokens::parse(&String::from_utf8_lossy(&bytes));
            system.modes = parsed.modes;
            system.tokens = parsed.tokens;
            system.problems.extend(parsed.problems.iter().map(|p| say(p, lang)));
        }
        None => {}
    }
    if let Some(bytes) = inside(&place.dir, GUIDELINES, GUIDELINES_MAX as u64) {
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if text.len() > GUIDELINES_MAX {
            let mut at = GUIDELINES_MAX;
            while !text.is_char_boundary(at) {
                at -= 1;
            }
            text.truncate(at);
            text.push_str(&format!("\n\n*{}*\n", words.get("design.guidelines_cut")));
        }
        system.guidelines = Some(text);
    }
    system.assets = assets(&place.dir);
    // A project's folder is in its repository, where the screens' code is.
    let repo = repo_of(place);
    system.components = super::gallery::read(&place.dir, repo, &system.assets);
    // Held to the app the person uses — on their own screen's Mac, which is
    // often not this one — else to the one installed here.
    let installed = |app: &str| match &place.installed {
        Some(person) if app == super::flows::DESKTOP_APP => Some(person.version.clone()),
        _ => super::flows::installed(app),
    };
    let (flows, owed) = super::flows::read_owed(&place.dir, repo, place.live.as_deref(), lang, &installed).unzip();
    system.flows = flows;
    if let (Some(map), Some(person)) = (system.flows.as_mut(), &place.installed)
        && map.installed.as_ref() == Some(&person.version)
    {
        map.installed_on = Some(person.machine.clone());
    }
    system.setup = super::flows::setup(&place.dir);
    system.stamp = stamp(std::slice::from_ref(place));
    (system, owed.unwrap_or_default())
}

/// How long a place read is taken as read while nothing in it changed: its
/// map's staleness also follows code outside it, which no stamp watches.
const READ_FOR: std::time::Duration = std::time::Duration::from_secs(120);
/// How many places read are kept before the list starts again.
const READS_KEPT: usize = 512;

/// A place as read, by its folder, the language and its stamp: when it was
/// read, the system, and what its map still owes (none once worked out).
type Kept = HashMap<(PathBuf, Lang, u64), (std::time::Instant, DesignSystem, Option<super::flows::Owed>)>;

fn reads() -> &'static std::sync::Mutex<Kept> {
    static READS: std::sync::OnceLock<std::sync::Mutex<Kept>> = std::sync::OnceLock::new();
    READS.get_or_init(Default::default)
}

/// [`read_owed`], kept: a place whose stamp is the same as a moment ago is
/// not read again — the folders are many (every ticket's worktree with a
/// copy of a system is one) and change one at a time.
fn read_kept(place: &Place, lang: Lang) -> (DesignSystem, Option<super::flows::Owed>) {
    let key = (place.dir.clone(), lang, stamp(std::slice::from_ref(place)));
    if let Some((at, system, owed)) = reads().lock().unwrap_or_else(|e| e.into_inner()).get(&key)
        && at.elapsed() < READ_FOR
    {
        return (system.clone(), owed.clone());
    }
    let (system, owed) = read_owed(place, lang);
    let owed = (!owed.is_empty()).then_some(owed);
    let mut kept = reads().lock().unwrap_or_else(|e| e.into_inner());
    if kept.len() >= READS_KEPT {
        kept.retain(|_, (at, ..)| at.elapsed() < READ_FOR);
        if kept.len() >= READS_KEPT {
            kept.clear();
        }
    }
    // Kept by the stamp it was read at: a change while it was read makes the next look read it again.
    kept.insert((key.0, key.1, system.stamp), (std::time::Instant::now(), system.clone(), owed.clone()));
    (system, owed)
}

/// The copy kept of `system`, read at the same stamp, changed by `change`.
fn keep_back(system: &DesignSystem, lang: Lang, change: impl FnOnce(&mut DesignSystem, &mut Option<super::flows::Owed>)) {
    let key = (PathBuf::from(&system.dir), lang, system.stamp);
    if let Some((_, kept, owed)) = reads().lock().unwrap_or_else(|e| e.into_inner()).get_mut(&key) {
        change(kept, owed);
    }
}

/// What a place's map owed, worked out, said on it and on the copy kept.
fn settle_kept(system: &mut DesignSystem, settled: &super::flows::Settled, lang: Lang) {
    if let Some(map) = system.flows.as_mut() {
        settled.apply(map);
    }
    keep_back(system, lang, |kept, owing| {
        if owing.is_some() {
            if let Some(map) = kept.flows.as_mut() {
                settled.apply(map);
            }
            *owing = None;
        }
    });
}

/// The pictures of a map, in order, to change.
fn pictures(map: &mut FlowMap) -> Vec<&mut equipe_protocol::design::Picture> {
    map.flows.iter_mut().flat_map(|f| &mut f.screens).flat_map(|s| &mut s.states).flat_map(|s| &mut s.pictures).collect()
}

/// The pictures of a map, in order.
fn pictures_of(map: &FlowMap) -> impl Iterator<Item = &equipe_protocol::design::Picture> {
    map.flows.iter().flat_map(|f| &f.screens).flat_map(|s| &s.states).flat_map(|s| &s.pictures)
}

/// The names [`fingerprint`] gave `system`'s pictures, kept with its copy:
/// a board of worktrees holds many pictures, each read whole to be named.
fn hashes_kept(system: &DesignSystem, lang: Lang) {
    let Some(map) = system.flows.as_ref() else { return };
    let hashes: Vec<Option<String>> = pictures_of(map).map(|p| p.hash.clone()).collect();
    keep_back(system, lang, |kept, _| {
        let Some(map) = kept.flows.as_mut() else { return };
        let pictures = pictures(map);
        if pictures.len() == hashes.len() {
            for (picture, hash) in pictures.into_iter().zip(hashes) {
                picture.hash = hash;
            }
        }
    });
}

/// The biggest picture a hash is worked out for; past it, none.
const HASH_MAX: u64 = 32 << 20;
/// How many pictures' hashes are kept before the list starts again.
const HASHES_KEPT: usize = 20_000;

/// How much of git's name for a picture is sent: enough to tell two apart.
const HASH_LEN: usize = 16;

/// What a picture holds, as the start of git's name for its bytes (`git
/// hash-object`: a SHA-1 of `blob <length>\0` and the bytes) — read once
/// while its length and time stay the same. `None`: not a file, or too big.
pub fn picture_hash(path: &Path) -> Option<String> {
    use std::sync::Mutex;
    type Kept = HashMap<PathBuf, (u64, Option<std::time::SystemTime>, String)>;
    static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_file() && m.len() <= HASH_MAX)?;
    let (len, modified) = (meta.len(), meta.modified().ok());
    if let Some((_, _, hash)) = KEPT.lock().ok()?.get_or_insert_with(HashMap::new).get(path).filter(|(l, m, _)| *l == len && *m == modified) {
        return Some(hash.clone());
    }
    let bytes = std::fs::read(path).ok()?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    digest.update(format!("blob {}\0", bytes.len()).as_bytes());
    digest.update(&bytes);
    let hash: String = digest.finish().as_ref().iter().take(HASH_LEN / 2).map(|b| format!("{b:02x}")).collect();
    let mut kept = KEPT.lock().ok()?;
    let kept = kept.get_or_insert_with(HashMap::new);
    if kept.len() >= HASHES_KEPT {
        kept.clear();
    }
    kept.insert(path.to_owned(), (len, modified, hash.clone()));
    Some(hash)
}

/// The files under `design` git has as checked out, by real path, each with
/// its blob's name — what [`picture_hash`] would work out from its bytes,
/// told without reading them. Only what git tracks, unchanged since (as
/// `git diff-files` says, which reads nothing it need not), not a link, in a
/// SHA-1 repository; empty where git can't say.
fn blob_ids(design: &Path) -> HashMap<PathBuf, String> {
    use crate::worktree::{GIT_TIMEOUT, git_command, output_within};
    let Ok(root) = std::fs::canonicalize(design) else { return HashMap::new() };
    let git = |args: &[&str]| {
        let mut command = git_command(&root);
        command.args(args);
        output_within(command, GIT_TIMEOUT).ok().filter(|out| out.status.success()).map(|out| out.stdout)
    };
    // Paths from `root`, as both print them here.
    let Some(changed) = git(&["diff-files", "-z", "--name-only", "--relative", "--", "."]) else { return HashMap::new() };
    let changed: std::collections::HashSet<&[u8]> = changed.split(|b| *b == 0).filter(|p| !p.is_empty()).collect();
    let Some(listed) = git(&["ls-files", "--stage", "-z", "--", "."]) else { return HashMap::new() };
    let mut out = HashMap::new();
    // `<mode> <name> <stage>\t<path>`, each ended by a NUL.
    for entry in listed.split(|b| *b == 0) {
        let Some(tab) = entry.iter().position(|b| *b == b'\t') else { continue };
        let (head, path) = (&entry[..tab], &entry[tab + 1..]);
        let mut fields = head.split(|b| *b == b' ');
        let (Some(mode), Some(name), Some(b"0")) = (fields.next(), fields.next(), fields.next()) else { continue };
        if !mode.starts_with(b"100") || name.len() != 40 || changed.contains(path) {
            continue;
        }
        out.insert(root.join(String::from_utf8_lossy(path).as_ref()), String::from_utf8_lossy(&name[..HASH_LEN]).into_owned());
    }
    out
}

/// Each UI map picture's hash, in the systems that have a draft in review
/// and in their drafts — so a screen can tell what a draft changed from the
/// copies its worktree only kept. Nothing is read when there is no draft. A
/// picture git has as checked out is named by git, unread; one a kept read
/// already named keeps its name.
pub fn fingerprint(systems: &mut [DesignSystem]) {
    let drafted: Vec<Option<String>> = systems.iter().filter(|s| s.draft.is_some()).map(|s| s.project.clone()).collect();
    let mut wanting: Vec<usize> = Vec::new();
    for (at, system) in systems.iter_mut().enumerate() {
        let Some(map) = system.flows.as_mut() else { continue };
        if !drafted.contains(&system.project) {
            pictures(map).into_iter().for_each(|p| p.hash = None);
        } else if pictures(map).iter().any(|p| p.hash.is_none()) {
            wanting.push(at);
        }
    }
    // What git already knows, a folder each, a few at once: a board of worktrees is many folders.
    let dirs: Vec<PathBuf> = wanting.iter().map(|at| PathBuf::from(&systems[*at].dir)).collect();
    let named = super::each_at_once(&dirs, AT_ONCE, |dir| blob_ids(dir));
    for (at, ids) in wanting.into_iter().zip(named) {
        let Some(map) = systems[at].flows.as_mut() else { continue };
        for picture in pictures(map).into_iter().filter(|p| p.hash.is_none()) {
            picture.hash = ids.get(Path::new(&picture.path)).cloned().or_else(|| picture_hash(Path::new(&picture.path)));
        }
    }
}

/// How many folders are read, or asked of git, at once.
const AT_ONCE: usize = 8;

/// A UI map as what it shows: where its pictures are, when they were taken
/// and its recordings left out, so a worktree's copy reads as the same.
fn map_shown(map: Option<&FlowMap>) -> Option<FlowMap> {
    let mut map = map.cloned()?;
    map.installed = None;
    map.installed_on = None;
    for flow in &mut map.flows {
        flow.videos.clear();
        for screen in &mut flow.screens {
            screen.stale = false;
            screen.live_stale = false;
            // The person's real data is the accepted system's alone: a draft is held to the repository's.
            for state in &mut screen.states {
                state.pictures.retain(|p| !p.live);
                if state.pictures.is_empty() && !screen.missing.contains(&state.id) {
                    screen.missing.push(state.id.clone());
                }
            }
            for picture in screen.states.iter_mut().flat_map(|s| &mut s.pictures) {
                picture.path.clear();
                picture.taken = 0;
            }
        }
    }
    Some(map)
}

/// Whether two systems hold the same: a draft that changed nothing isn't one.
fn same_content(a: &DesignSystem, b: &DesignSystem) -> bool {
    let pictures = |s: &DesignSystem| s.assets.iter().map(|a| (a.name.clone(), a.size)).collect::<Vec<_>>();
    a.tokens == b.tokens && a.guidelines == b.guidelines && a.problems == b.problems && pictures(a) == pictures(b) && map_shown(a.flows.as_ref()) == map_shown(b.flows.as_ref())
}

/// `squad`'s design systems as screens show them, and where its own would be.
pub fn catalog(home: &Path, squad: &str, lang: Lang) -> (Vec<DesignSystem>, String) {
    catalog_of(&places(home, squad), lang)
}

/// The same, of places already found.
pub fn catalog_of(places: &[Place], lang: Lang) -> (Vec<DesignSystem>, String) {
    let folder = places.first().map(|p| p.dir.to_string_lossy().into_owned()).unwrap_or_default();
    // Read as kept, and without the staleness git tells (`flows::Owed`): it
    // isn't part of what makes a copy the same, and a board of worktrees
    // holding copies of a system would ask git for every screen of each.
    let places: Vec<&Place> = places.iter().filter(|p| is_design_dir(&p.dir)).collect();
    let (mut read, owed): (Vec<DesignSystem>, Vec<Option<super::flows::Owed>>) = super::each_at_once(&places, AT_ONCE, |p| read_kept(p, lang)).into_iter().unzip();
    fingerprint(&mut read);
    for system in &read {
        hashes_kept(system, lang);
    }
    // The components a ticket is making or changing, said on the accepted system.
    super::gallery::mark_work(&mut read);
    let shown: Vec<bool> = read
        .iter()
        .map(|s| match &s.draft {
            // A ticket's worktree holds a copy of the accepted folder: a draft only where it differs.
            Some(_) => !read.iter().any(|a| a.draft.is_none() && a.project == s.project && same_content(a, s)),
            None => true,
        })
        .collect();
    // Work under way beside a draft in review of the same system: the one in review is shown.
    let reviewed: Vec<Option<String>> = read.iter().zip(&shown).filter(|(s, shown)| **shown && s.draft.as_ref().is_some_and(|d| !d.working)).map(|(s, _)| s.project.clone()).collect();
    let (mut systems, owed): (Vec<DesignSystem>, Vec<Option<super::flows::Owed>>) = read
        .into_iter()
        .zip(owed)
        .zip(shown)
        .filter(|((system, _), shown)| *shown && !(system.draft.as_ref().is_some_and(|d| d.working) && reviewed.contains(&system.project)))
        .map(|(read, _)| read)
        .unzip();
    // What the systems shown owe, worked out together.
    let owing: Vec<usize> = owed.iter().enumerate().filter_map(|(at, o)| o.as_ref().map(|_| at)).collect();
    let asked: Vec<&super::flows::Owed> = owed.iter().flatten().collect();
    for (at, settled) in owing.into_iter().zip(super::flows::settle_all(&asked)) {
        settle_kept(&mut systems[at], &settled, lang);
    }
    (systems, folder)
}

/// The pictures `squad`'s design systems show, their UI maps' included, and
/// where they may be — for `read_image`.
pub fn shown(home: &Path, squad: &str) -> (Vec<String>, Vec<PathBuf>) {
    let mut paths = Vec::new();
    let mut roots = Vec::new();
    for place in places(home, squad) {
        // Decisions' pictures: the squad's own folder's too, before it holds a system.
        paths.extend(crate::taste::store::pictures(&place.dir));
        if !is_design_dir(&place.dir) {
            continue;
        }
        paths.extend(assets(&place.dir).into_iter().map(|a| a.path));
        paths.extend(super::gallery::pictures(&place.dir));
        let map = super::flows::read_with(&place.dir, None, place.live.as_deref(), Lang::En, &|_| None).unwrap_or_default();
        let states = map.flows.into_iter().flat_map(|f| f.screens).flat_map(|s| s.states);
        let pictures: Vec<_> = states.flat_map(|s| s.pictures).collect();
        // The real data's folder only while one of its pictures is shown.
        if pictures.iter().any(|p| p.live)
            && let Some(live) = place.live
        {
            roots.push(live);
        }
        paths.extend(pictures.into_iter().map(|p| p.path));
        roots.push(place.dir);
    }
    (paths, roots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("equipe-design-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn png(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        image::RgbaImage::from_pixel(4, 4, image::Rgba([20, 90, 250, 255])).save(path).unwrap();
    }

    const TOKENS_JSON: &str = r##"{ "color": { "$type": "color", "bg": { "$value": "#F6F5F1" } } }"##;

    #[test]
    fn a_folder_counts_with_tokens_or_guidelines_and_only_pictures_inside_it_show() {
        let root = dir("assets");
        let design = root.join("design");
        let outside = root.join("secret");
        std::fs::create_dir_all(&design).unwrap();
        assert!(!is_design_dir(&design), "empty");
        std::fs::write(design.join(GUIDELINES), "# Brand").unwrap();
        assert!(is_design_dir(&design));
        png(&design.join("assets/logo/mark.png"));
        png(&design.join("assets/icons/bell.png"));
        png(&design.join("components/button.png"));
        png(&outside.join("private.png"));
        std::fs::write(design.join("assets/notes.txt"), "not a picture").unwrap();
        std::fs::write(design.join("assets/fake.png"), "not a picture either").unwrap();
        png(&design.join("stray.png"));
        // Links: one out of the folder, one to a folder outside, one that stays in.
        symlink(outside.join("private.png"), design.join("assets/out.png")).unwrap();
        symlink(&outside, design.join("assets/up")).unwrap();
        symlink(design.join("assets/logo/mark.png"), design.join("assets/same.png")).unwrap();
        let found = assets(&design);
        let names: Vec<&str> = found.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["assets/logo/mark.png", "assets/fake.png", "assets/icons/bell.png", "assets/same.png", "components/button.png"], "logos first; nothing outside, nothing loose at the top");
        assert!(found.iter().all(|a| a.path.starts_with(design.to_str().unwrap())), "real paths, all inside");
        assert_eq!(found[0].kind, AssetKind::Logo);
        assert_eq!(found.iter().find(|a| a.name.ends_with("bell.png")).unwrap().kind, AssetKind::Icon);
        assert_eq!(found.last().unwrap().kind, AssetKind::Component);
        // Named a picture, it is listed; read, its bytes are refused.
        let fake = found.iter().find(|a| a.name.ends_with("fake.png")).unwrap();
        assert!(visuals::read(Path::new(&fake.path), std::slice::from_ref(&design), None).is_err());
        // A link to the folder itself isn't one.
        symlink(&design, root.join("linked")).unwrap();
        assert!(!is_design_dir(&root.join("linked")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tokens_and_guidelines_are_read_from_inside_only_and_cut_when_long() {
        let root = dir("read");
        let design = root.join("design");
        std::fs::create_dir_all(&design).unwrap();
        std::fs::write(root.join("elsewhere.json"), TOKENS_JSON).unwrap();
        symlink(root.join("elsewhere.json"), design.join(TOKENS)).unwrap();
        std::fs::write(design.join(GUIDELINES), "가".repeat(GUIDELINES_MAX)).unwrap();
        let place = Place { project: None, draft: None, dir: design.clone(), live: None, installed: None };
        let system = read(&place, Lang::En);
        assert!(system.tokens.is_empty(), "a tokens.json that is a link out of the folder isn't read");
        let text = system.guidelines.unwrap();
        assert!(text.len() < GUIDELINES_MAX + 200 && text.contains("guidelines.md"), "cut at a character, with a word");
        std::fs::remove_file(design.join(TOKENS)).unwrap();
        std::fs::write(design.join(TOKENS), "{ not json").unwrap();
        let system = read(&place, Lang::Ko);
        assert_eq!(system.problems.len(), 1);
        assert!(system.problems[0].contains("JSON") && system.problems[0].contains('1'), "{:?}", system.problems);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_stamp_moves_when_anything_in_the_folder_does() {
        let root = dir("stamp");
        let design = root.join("design");
        let place = [Place { project: None, draft: None, dir: design.clone(), live: None, installed: None }];
        let missing = stamp(&place);
        std::fs::create_dir_all(&design).unwrap();
        std::fs::write(design.join(TOKENS), TOKENS_JSON).unwrap();
        let first = stamp(&place);
        assert_ne!(missing, first);
        assert_eq!(first, stamp(&place), "steady while nothing changes");
        png(&design.join("assets/logo.png"));
        let with_logo = stamp(&place);
        assert_ne!(first, with_logo);
        // Linux stamps a file's time from a coarse clock (a few ms): a save
        // within it reads as the same time. A person's edits are further apart.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(design.join(TOKENS), r##"{ "color": { "$type": "color", "bg": { "$value": "#0A0A0C" } } }"##).unwrap();
        assert_ne!(with_logo, stamp(&place), "the same size, saved again");
        // The UI map, its pictures deep in it, the brief and design QA count too.
        let mut last = stamp(&place);
        let moved = |last: &mut u64, what: &str| {
            let now = stamp(&place);
            assert_ne!(*last, now, "{what}");
            *last = now;
        };
        std::fs::create_dir_all(design.join("flows")).unwrap();
        std::fs::write(design.join("flows/flows.json"), r#"{ "flows": [] }"#).unwrap();
        moved(&mut last, "flows.json");
        png(&design.join("flows/onboarding/login/default.light.390.png"));
        moved(&mut last, "a screen's picture");
        std::thread::sleep(std::time::Duration::from_millis(20));
        png(&design.join("flows/onboarding/login/default.light.390.png"));
        moved(&mut last, "a picture shot again");
        std::fs::write(design.join("brand.md"), "# Brief").unwrap();
        moved(&mut last, "the brief");
        std::fs::create_dir_all(design.join("qa/2026-11-04")).unwrap();
        std::fs::write(design.join("qa/2026-11-04/report.md"), "# QA").unwrap();
        moved(&mut last, "a QA report");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_persons_pictures_are_held_to_the_app_on_the_screen_they_use_not_the_one_installed_here() {
        use equipe_protocol::look::ScreenLook;
        let home = dir("person-version");
        crate::journal::Journal::for_squad(&home, "acme").unwrap();
        let folder = crate::squad_home::path(&home, "acme").join(DIR);
        std::fs::create_dir_all(folder.join("flows")).unwrap();
        std::fs::write(folder.join(TOKENS), TOKENS_JSON).unwrap();
        std::fs::write(folder.join("flows/flows.json"), r#"{ "flows": [ { "id": "app", "title": "App", "screens": [ { "id": "home", "title": "Home", "states": [ { "id": "default", "label": "Default", "kind": "default" } ] } ] } ] }"#).unwrap();
        let shot = super::super::flows::live_dir(&home, "acme", None).join("app/home/default.light.1200.png");
        png(&shot);
        std::fs::write(shot.with_extension("json"), r#"{ "app": "equipe-desktop", "version": "0.103.25", "live": true }"#).unwrap();
        let map = || catalog(&home, "acme", Lang::En).0.into_iter().find(|s| s.project.is_none()).and_then(|s| s.flows).unwrap();
        let stamp = || super::stamp(&places(&home, "acme"));
        // No screen ever said: the app installed on this machine, as before.
        assert_eq!((map().installed, map().installed_on), (super::super::flows::installed(super::super::flows::DESKTOP_APP), None));
        let before = stamp();
        // The person's own Mac says what it runs; the old app installed here is nobody's.
        let screen = |version: &str| ScreenLook { machine: "MacBook".into(), app: "equipe-desktop".into(), version: version.into(), lang: "en".into(), width: 1200, height: 760, zoom: 100, idle: Some(0), ..ScreenLook::default() };
        crate::looks::report(&home, "acme", screen("0.103.25"), 100).unwrap();
        let now = map();
        assert_eq!((now.installed.as_deref(), now.installed_on.as_deref()), (Some("0.103.25"), Some("MacBook")), "the screen's version, not this machine's");
        assert!(!now.flows[0].screens[0].live_stale, "shot with what the person runs");
        assert_ne!(stamp(), before, "the map is sent again when the person's app changes");
        // Their app updated: the pictures shot with the one before are stale.
        crate::looks::report(&home, "acme", screen("0.103.26"), 200).unwrap();
        let now = map();
        assert_eq!(now.installed.as_deref(), Some("0.103.26"));
        assert!(now.flows[0].screens[0].live_stale);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_squad_shows_its_own_its_projects_and_drafts_that_differ() {
        let home = dir("catalog");
        let journal = crate::journal::Journal::for_squad(&home, "acme").unwrap();
        let folder = crate::squad_home::path(&home, "acme").join(DIR);
        let (systems, at) = catalog(&home, "acme", Lang::En);
        assert!(systems.is_empty());
        assert_eq!(at, folder.to_string_lossy(), "where the squad's would be");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(TOKENS), TOKENS_JSON).unwrap();
        png(&folder.join("assets/logo/mark.png"));
        std::fs::create_dir_all(folder.join("flows")).unwrap();
        std::fs::write(folder.join("flows/flows.json"), r#"{ "flows": [ { "id": "app", "title": "App", "screens": [ { "id": "home", "title": "Home", "states": [ { "id": "default", "label": "Default", "kind": "default" } ] } ] } ] }"#).unwrap();
        png(&folder.join("flows/app/home/default.light.390.png"));
        png(&folder.join("flows/app/home/stray.light.390.png"));
        // A project with its own.
        let app = home.join("code/app");
        std::fs::create_dir_all(app.join(DIR)).unwrap();
        std::fs::write(app.join(DIR).join(GUIDELINES), "# App").unwrap();
        journal.add_project(&app).unwrap();
        // Two tickets in review: one changed the tokens, one only has the folder's copy.
        let worktree = |n: u32, tokens: &str| {
            let w = home.join(format!("worktrees/t{n}"));
            std::fs::create_dir_all(w.join(DIR)).unwrap();
            std::fs::write(w.join(DIR).join(TOKENS), tokens).unwrap();
            png(&w.join(DIR).join("assets/logo/mark.png"));
            // Its copy of the UI map too, as a worktree has.
            std::fs::create_dir_all(w.join(DIR).join("flows")).unwrap();
            std::fs::copy(folder.join("flows/flows.json"), w.join(DIR).join("flows/flows.json")).unwrap();
            png(&w.join(DIR).join("flows/app/home/default.light.390.png"));
            png(&w.join(DIR).join("flows/app/home/stray.light.390.png"));
            w
        };
        let changed = worktree(144, r##"{ "color": { "$type": "color", "bg": { "$value": "#0A0A0C" } } }"##);
        let copy = worktree(150, TOKENS_JSON);
        for (n, w) in [(144, changed), (150, copy)] {
            let ticket = equipe_protocol::Ticket { extra: false, summary: None,
                id: 0, title: format!("T{n}"), body: String::new(), status: TicketStatus::Review, kind: TicketKind::Task, owner: Some("designer".into()), assignee: None,
                project: None, depends_on: vec![], branch: None, worktree: None, execution: None, merged: None, off_main: None, design_qa: None, landing: false, plan: None, model: None, flow: None, created_by: "pm".into(), note: None,
                asks: vec![], label: None, remaining: vec![], images: vec![], priority: Default::default(), rank: 0, updated_at: None, started_at: None, app: None,
            };
            let id = journal.create_ticket(&ticket).unwrap();
            journal.set_ticket_work(id, &crate::journal::TicketWork { worktree: Some(w), ..Default::default() }).unwrap();
        }
        let tickets = journal.tickets().unwrap();
        let (systems, _) = catalog(&home, "acme", Lang::En);
        let keys: Vec<String> = systems.iter().map(|s| s.key()).collect();
        assert_eq!(keys, ["squad".to_owned(), "project:app".into(), format!("squad#T-{}", tickets[0].id)]);
        assert_eq!(systems[0].tokens[0].value, "#F6F5F1");
        assert_eq!(systems[2].tokens[0].value, "#0A0A0C");
        // What read_image may give: the pictures of each, in the folders only.
        let (paths, roots) = shown(&home, "acme");
        assert_eq!(roots.len(), 4, "{roots:?}");
        assert!(paths.iter().any(|p| p.ends_with("home/design/assets/logo/mark.png")));
        assert!(paths.iter().any(|p| p.ends_with("home/design/flows/app/home/default.light.390.png")), "the UI map's pictures too");
        assert!(!paths.iter().any(|p| p.ends_with("stray.light.390.png")), "not one of no state");
        assert_eq!(systems[0].flows.as_ref().unwrap().flows[0].screens[0].states[0].pictures.len(), 1);
        // The person's real data, shot into the squad's folder: the accepted
        // system shows it, its stamp moves, read_image may give it — and the
        // draft that only copied the folder is still no draft.
        let before = stamp(&places(&home, "acme"));
        let live = super::super::flows::live_dir(&home, "acme", None);
        png(&live.join("app/home/default.dark.1200.png"));
        assert_ne!(stamp(&places(&home, "acme")), before);
        let (systems, _) = catalog(&home, "acme", Lang::En);
        assert_eq!(systems.iter().map(|s| s.key()).collect::<Vec<_>>(), keys);
        let pictures = &systems[0].flows.as_ref().unwrap().flows[0].screens[0].states[0].pictures;
        assert_eq!(pictures.iter().map(|p| p.live).collect::<Vec<_>>(), [false, true]);
        assert!(systems[2].flows.as_ref().unwrap().flows[0].screens[0].states[0].pictures.iter().all(|p| !p.live), "a draft shows the repository's");
        let (paths, roots) = shown(&home, "acme");
        assert!(paths.iter().any(|p| p.ends_with("ui-map/_squad/app/home/default.dark.1200.png")) && roots.contains(&live));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn work_in_progress_is_shown_as_it_lands_and_a_draft_in_review_comes_first() {
        let home = dir("working");
        let journal = crate::journal::Journal::for_squad(&home, "acme").unwrap();
        let folder = crate::squad_home::path(&home, "acme").join(DIR);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(TOKENS), TOKENS_JSON).unwrap();
        // Each ticket's worktree starts as a copy of the squad's folder.
        let worktree = |n: u32| {
            let w = home.join(format!("worktrees/t{n}"));
            std::fs::create_dir_all(w.join(DIR)).unwrap();
            std::fs::write(w.join(DIR).join(TOKENS), TOKENS_JSON).unwrap();
            w
        };
        let ticket = |status: TicketStatus, title: &str, w: PathBuf| {
            let t = equipe_protocol::Ticket { extra: false, summary: None,
                id: 0, title: title.into(), body: String::new(), status, kind: TicketKind::Task, owner: Some("designer".into()), assignee: None,
                project: None, depends_on: vec![], branch: None, worktree: None, execution: None, merged: None, off_main: None, design_qa: None, landing: false, plan: None, model: None, flow: None, created_by: "pm".into(), note: None,
                asks: vec![], label: None, remaining: vec![], images: vec![], priority: Default::default(), rank: 0, updated_at: None, started_at: None, app: None,
            };
            let id = journal.create_ticket(&t).unwrap();
            journal.set_ticket_work(id, &crate::journal::TicketWork { worktree: Some(w.clone()), ..Default::default() }).unwrap();
            (id, w.join(DIR))
        };
        let (map_id, map) = ticket(TicketStatus::InProgress, "화면 지도", worktree(378));
        let (waits_id, _) = ticket(TicketStatus::Waiting, "로고", worktree(379));
        ticket(TicketStatus::Todo, "아직", worktree(380));
        ticket(TicketStatus::Done, "끝난 것", worktree(381));
        let found = places(&home, "acme");
        let mut drafts: Vec<(u32, bool)> = found.iter().filter_map(|p| p.draft.as_ref()).map(|d| (d.ticket, d.working)).collect();
        drafts.sort();
        assert_eq!(drafts, [(map_id, true), (waits_id, true)],"in progress and waiting: work under way; not one to do or done");
        // Nothing made yet: its worktree is the squad's folder, and nothing shows.
        let keys = |home: &Path| catalog(home, "acme", Lang::En).0.iter().map(|s| s.key()).collect::<Vec<_>>();
        assert_eq!(keys(&home), ["squad"]);
        // The map lands, a picture at a time: the folder's watch follows it, and the work shows.
        let before = stamp(&places(&home, "acme"));
        std::fs::create_dir_all(map.join("flows")).unwrap();
        std::fs::write(map.join("flows/flows.json"), r#"{ "flows": [ { "id": "app", "title": "App", "screens": [ { "id": "home", "title": "Home", "states": [ { "id": "default" } ] } ] } ] }"#).unwrap();
        let listed = stamp(&places(&home, "acme"));
        assert_ne!(before, listed, "flows.json in the worktree of a ticket in progress");
        png(&map.join("flows/app/home/default.light.390.png"));
        assert_ne!(listed, stamp(&places(&home, "acme")), "its first picture");
        let (systems, _) = catalog(&home, "acme", Lang::En);
        let work = systems.iter().find(|s| s.draft.is_some()).unwrap();
        assert_eq!(work.key(), format!("squad#T-{map_id}"));
        assert!(work.draft.as_ref().unwrap().working);
        assert_eq!(work.flows.as_ref().unwrap().flows[0].screens[0].states[0].pictures.len(), 1);
        let (paths, _) = shown(&home, "acme");
        assert!(paths.iter().any(|p| p.ends_with("t378/design/flows/app/home/default.light.390.png")), "its pictures can be read");
        // Handed in, it is in review; a ticket still at work on the same system waits behind it.
        let mut handed_in = journal.ticket(map_id).unwrap().unwrap();
        handed_in.status = TicketStatus::Review;
        journal.save_ticket(&handed_in).unwrap();
        std::fs::write(home.join("worktrees/t379/design").join(GUIDELINES), "# 로고").unwrap();
        let (systems, _) = catalog(&home, "acme", Lang::En);
        let drafts: Vec<(u32, bool)> = systems.iter().filter_map(|s| s.draft.as_ref()).map(|d| (d.ticket, d.working)).collect();
        assert_eq!(drafts, [(map_id, false)], "the one in review is shown");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_draft_that_only_shot_its_screens_again_is_one_and_its_pictures_say_what_they_hold() {
        const MAP: &str = r#"{ "flows": [ { "id": "app", "title": "App", "screens": [ { "id": "home", "title": "Home", "states": [ { "id": "default" } ] }, { "id": "pay", "title": "Pay", "states": [ { "id": "default" } ] } ] } ] }"#;
        let root = dir("draft-map");
        let folder = |name: &str, home_colour: [u8; 4]| {
            let design = root.join(name).join(DIR);
            std::fs::create_dir_all(design.join("flows")).unwrap();
            std::fs::write(design.join(TOKENS), TOKENS_JSON).unwrap();
            std::fs::write(design.join("flows/flows.json"), MAP).unwrap();
            let shot = |path: PathBuf, c: [u8; 4]| image::RgbaImage::from_pixel(4, 4, image::Rgba(c)).save(path).unwrap();
            for screen in ["home", "pay"] {
                std::fs::create_dir_all(design.join(format!("flows/app/{screen}"))).unwrap();
            }
            shot(design.join("flows/app/home/default.light.390.png"), home_colour);
            shot(design.join("flows/app/pay/default.light.390.png"), [9, 9, 9, 255]);
            design
        };
        let accepted = folder("main", [20, 90, 250, 255]);
        let reshot = folder("t170", [250, 90, 20, 255]);
        let copy = folder("t171", [20, 90, 250, 255]);
        let draft = |n: u32, dir: PathBuf| Place { project: None, draft: Some(DraftOf { ticket: n, title: format!("T{n}"), working: false }), dir, live: None, installed: None };
        let alone = [Place { project: None, draft: None, dir: accepted.clone(), live: None, installed: None }];
        let (systems, _) = catalog_of(&alone, Lang::En);
        let pictures = |s: &DesignSystem| s.flows.as_ref().unwrap().flows[0].screens.iter().map(|sc| sc.states[0].pictures[0].hash.clone()).collect::<Vec<_>>();
        assert!(pictures(&systems[0]).iter().all(Option::is_none), "no draft: nothing read for it");
        let places = [alone[0].clone(), draft(170, reshot), draft(171, copy)];
        let (systems, _) = catalog_of(&places, Lang::En);
        assert_eq!(systems.iter().map(|s| s.key()).collect::<Vec<_>>(), ["squad", "squad#T-170"], "the copy that changed nothing isn't a draft");
        let (now, after) = (pictures(&systems[0]), pictures(&systems[1]));
        assert!(now.iter().chain(&after).all(|h| h.as_ref().is_some_and(|h| h.len() == HASH_LEN)), "{now:?} {after:?}");
        assert_ne!(now[0], after[0], "home was shot again");
        assert_eq!(now[1], after[1], "pay is the same picture, in another folder");
        assert_eq!(picture_hash(&accepted.join("flows/app/home/default.light.390.png")), now[0], "kept, and the same when asked again");
        assert!(picture_hash(&accepted.join("nowhere.png")).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_folder_read_is_kept_until_its_stamp_moves_and_a_screen_check_moves_it() {
        let root = dir("kept");
        let design = root.join(DIR);
        std::fs::create_dir_all(&design).unwrap();
        std::fs::write(design.join(TOKENS), TOKENS_JSON).unwrap();
        let places = [Place { project: None, draft: None, dir: design.clone(), live: None, installed: None }];
        let (first, _) = catalog_of(&places, Lang::En);
        let (again, _) = catalog_of(&places, Lang::En);
        assert_eq!(first, again, "nothing changed: the same");
        std::fs::write(design.join(TOKENS), r##"{ "color": { "$type": "color", "bg": { "$value": "#101010" }, "fg": { "$value": "#FAFAFA" } } }"##).unwrap();
        let (changed, _) = catalog_of(&places, Lang::En);
        assert_eq!(changed[0].tokens.len(), 2, "tokens.json saved again: read again");
        let before = stamp(&places);
        std::fs::create_dir_all(design.join("checks/app")).unwrap();
        std::fs::write(design.join("checks/app/home.json"), "{}").unwrap();
        let checked = stamp(&places);
        assert_ne!(before, checked, "a screen's check");
        std::fs::create_dir_all(design.join("checks/app/home")).unwrap();
        std::fs::write(design.join("checks/app/home/sheet.png"), "drawn").unwrap();
        assert_eq!(checked, stamp(&places), "the pictures drawn beside it aren't followed");
        std::fs::remove_dir_all(root).unwrap();
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn a_picture_git_has_as_checked_out_is_named_as_git_names_it_and_the_same_bytes_read_name_the_same() {
        const MAP: &str = r#"{ "flows": [ { "id": "app", "title": "App", "screens": [ { "id": "home", "title": "Home", "states": [ { "id": "default" } ] }, { "id": "pay", "title": "Pay", "states": [ { "id": "default" } ] } ] } ] }"#;
        let root = dir("named");
        let repo = root.join("repo");
        let design = repo.join(DIR);
        std::fs::create_dir_all(design.join("flows/app/home")).unwrap();
        std::fs::create_dir_all(design.join("flows/app/pay")).unwrap();
        std::fs::write(design.join(TOKENS), TOKENS_JSON).unwrap();
        std::fs::write(design.join("flows/flows.json"), MAP).unwrap();
        let shot = |path: PathBuf, c: [u8; 4]| image::RgbaImage::from_pixel(4, 4, image::Rgba(c)).save(path).unwrap();
        shot(design.join("flows/app/home/default.light.390.png"), [20, 90, 250, 255]);
        shot(design.join("flows/app/pay/default.light.390.png"), [9, 9, 9, 255]);
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "design"]);
        // Edited since: git's name for it is no longer what it holds.
        shot(design.join("flows/app/pay/default.light.390.png"), [200, 9, 9, 255]);
        let named = blob_ids(&design);
        let home = design.join("flows/app/home/default.light.390.png");
        let pay = design.join("flows/app/pay/default.light.390.png");
        let short = |name: String| name[..HASH_LEN].to_owned();
        assert_eq!(named.get(&home).cloned(), Some(short(git(&repo, &["rev-parse", "HEAD:design/flows/app/home/default.light.390.png"]))), "as committed: git's name, unread");
        assert!(!named.contains_key(&pay), "edited: read instead");
        assert_eq!(picture_hash(&home), named.get(&home).cloned(), "the same bytes read are named the same");
        assert_eq!(picture_hash(&pay), Some(short(git(&repo, &["hash-object", "design/flows/app/pay/default.light.390.png"]))));
        // A copy of the folder outside git, beside it as a draft: the same picture reads as the same.
        let copy = root.join("t9").join(DIR);
        std::fs::create_dir_all(copy.join("flows/app/home")).unwrap();
        std::fs::create_dir_all(copy.join("flows/app/pay")).unwrap();
        for rel in [TOKENS, "flows/flows.json", "flows/app/home/default.light.390.png"] {
            std::fs::copy(design.join(rel), copy.join(rel)).unwrap();
        }
        shot(copy.join("flows/app/pay/default.light.390.png"), [9, 9, 9, 255]);
        let places = [Place { project: None, draft: None, dir: design.clone(), live: None, installed: None }, Place { project: None, draft: Some(DraftOf { ticket: 9, title: "T9".into(), working: false }), dir: copy, live: None, installed: None }];
        let (systems, _) = catalog_of(&places, Lang::En);
        let hashes = |s: &DesignSystem| s.flows.as_ref().unwrap().flows[0].screens.iter().map(|sc| sc.states[0].pictures[0].hash.clone()).collect::<Vec<_>>();
        let (now, after) = (hashes(&systems[0]), hashes(&systems[1]));
        assert_eq!(now[0], after[0], "home: git's name and the copy's bytes agree");
        assert_ne!(now[1], after[1], "pay was edited in the repository");
        // Asked again with nothing changed: the same, from what was kept.
        let (again, _) = catalog_of(&places, Lang::En);
        assert_eq!(again, systems);
        std::fs::remove_dir_all(root).unwrap();
    }
}
