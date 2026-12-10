//! The lane's tools, run on a checkout of the project made for the request
//! (a worktree on a branch of its own, cut from main): reading, searching,
//! editing by search and replace, writing, a shell, the checks, the page's
//! console, deploying, and the two ways a turn ends early (a question, a
//! hand-off).
//!
//! Deploying is where code holds the line: it runs the checks again, refuses a
//! change that broke one, and refuses one that reaches further than a quick
//! edit should ([`reach`]) whatever the builder thinks of it. Then the change is
//! committed and landed on main; going live is equipe's usual deploy of main.

use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use super::check::{self, Report};

/// What a tool call came to.
#[derive(Debug, Clone, PartialEq)]
pub enum Done {
    /// An answer for the builder (`error`: the call failed).
    Answer { text: String, error: bool },
    /// The change is on main. The builder still says it to the person.
    Deployed { summary: String, commit: String, files: Vec<String> },
    /// A question for the person: the turn ends.
    Asked { question: String, options: Vec<String> },
    /// The request goes the fuller way: the turn ends.
    HandedOff { note: String, reason: String },
}

/// How the change lands once it may.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Land {
    /// Merged into the project's main branch (and pushed where it has an origin).
    Main,
    /// Committed on the request's branch only (a try that must not touch main).
    Branch,
}

/// The checkout a request works in.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// The worktree.
    pub dir: PathBuf,
    /// The project's repository (its main checkout).
    pub repo: PathBuf,
    pub branch: String,
    /// The commit the branch was cut from.
    pub base: String,
    /// Where Playwright is (equipe's design kit), for the page check.
    pub kit: Option<PathBuf>,
    /// Where the page's picture goes.
    pub picture: PathBuf,
    pub land: Land,
}

impl Workspace {
    /// A checkout of `repo`'s current commit on a branch of its own
    /// (`equipe/quick-<id>`), under `home`'s worktrees, with the project's
    /// dependencies seeded from its other checkouts. Off the loop: it runs git.
    pub fn cut(repo: &Path, home: &Path, id: &str, land: Land) -> Result<Workspace, String> {
        let sandbox = crate::worktree::create(repo, home, id, "quick")?;
        crate::worktree::seed_dependencies(&sandbox.path);
        let shots = home.join("worktrees").join("quick-edit-shots");
        let _ = std::fs::create_dir_all(&shots);
        let kit = Some(home.join("design-kit")).filter(|k| k.join("node_modules/playwright").is_dir());
        Ok(Workspace { dir: sandbox.path, repo: repo.to_owned(), branch: sandbox.branch, base: sandbox.base, kit, picture: shots.join(format!("{id}.png")), land })
    }

    /// The checkout and its branch gone (what landed is on main already).
    pub fn remove(&self) {
        let _ = crate::worktree::remove_at(&self.dir);
        let _ = Command::new("git").arg("-C").arg(&self.repo).args(["branch", "-q", "-D", &self.branch]).output();
    }
}

/// One check run, as the request's record keeps it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Checked {
    pub runs: Vec<check::Run>,
    pub passed: bool,
    /// What the change broke, by the run at the request's start.
    pub new_failures: Vec<String>,
    pub skipped: Vec<String>,
}

/// The tools of one request.
pub struct Tools {
    pub ws: Workspace,
    /// The checks as they stood before any change, run at the start (off the
    /// builder's way): what failed already isn't the builder's.
    pub before: Arc<Mutex<Option<Report>>>,
    pub last: Option<Report>,
    pub checks: Vec<Checked>,
    /// Asked right before the change is saved and put on main: whether it may
    /// land now (the runtime's answer: the project not paused, nobody building
    /// on it). `None`: no one to ask (a test, the quality gate).
    pub gate: Option<Gate>,
}

/// The hand-off reason of a change code refused for touching security-sensitive files ([`reach`]).
pub const SECURITY: &str = "security";
/// Hand-off reasons only code gives: one the builder names is read as `other`.
const CODE_REASONS: [&str; 3] = [SECURITY, "reach", "held"];

/// Whether a change may land now, or why not.
pub type Gate = Box<dyn Fn() -> Result<(), String> + Send>;

/// Lines a read answers at most.
const READ_LINES: usize = 400;
const SHELL_TIMEOUT: Duration = Duration::from_secs(120);
const SHELL_CHARS: usize = 4_000;
const SEARCH_LINES: usize = 60;
/// Files a quick edit may change; message catalogs of one key in several languages count as one.
pub const MAX_FILES: usize = 4;

impl Tools {
    pub fn new(ws: Workspace) -> Tools {
        Tools { ws, before: Arc::new(Mutex::new(None)), last: None, checks: Vec::new(), gate: None }
    }

    /// Run the call `name` with `input`.
    pub fn call(&mut self, name: &str, input: &Value) -> Done {
        let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
        match name {
            "read_file" => self.read(&s("path"), input.get("offset").and_then(Value::as_u64), input.get("limit").and_then(Value::as_u64)),
            "search" => self.search(&s("pattern"), input.get("regex").and_then(Value::as_bool).unwrap_or(false), &s("glob")),
            "edit_file" => self.edit(&s("path"), &s("old"), &s("new"), input.get("all").and_then(Value::as_bool).unwrap_or(false)),
            "write_file" => self.write(&s("path"), &s("content")),
            "shell" => self.shell(&s("command")),
            "check" => {
                let text = self.check();
                Done::Answer { text, error: false }
            }
            "preview" => self.preview(),
            "deploy" => self.deploy(&s("summary")),
            "ask" => Done::Asked {
                question: s("question"),
                options: input.get("options").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default(),
            },
            "hand_off" => {
                let reason = s("reason");
                Done::HandedOff { note: s("note"), reason: if CODE_REASONS.contains(&reason.as_str()) { "other".into() } else { reason } }
            }
            other => err(format!("There is no tool {other}.")),
        }
    }

    fn path(&self, rel: &str) -> Result<PathBuf, String> {
        let rel = rel.trim();
        let p = Path::new(rel);
        if rel.is_empty() || p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(format!("{rel}: give a path from the project's top folder, inside it."));
        }
        if p.components().next().is_some_and(|c| c.as_os_str() == ".git") {
            return Err(format!("{rel}: not a project file."));
        }
        Ok(self.ws.dir.join(p))
    }

    fn read(&self, rel: &str, offset: Option<u64>, limit: Option<u64>) -> Done {
        let path = match self.path(rel) {
            Ok(p) => p,
            Err(e) => return err(e),
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => return err(format!("{rel}: {e}")),
        };
        let lines: Vec<&str> = text.lines().collect();
        let from = offset.unwrap_or(1).max(1) as usize - 1;
        let n = limit.map_or(READ_LINES, |l| (l as usize).min(READ_LINES));
        let to = (from + n).min(lines.len());
        if from >= lines.len() && !lines.is_empty() {
            return err(format!("{rel} has {} lines.", lines.len()));
        }
        let body = lines[from..to].join("\n");
        let more = if to < lines.len() { format!("\n[lines {}-{} of {}; ask for more with offset]", from + 1, to, lines.len()) } else { String::new() };
        ok(format!("{body}{more}"))
    }

    fn search(&self, pattern: &str, regex: bool, glob: &str) -> Done {
        if pattern.is_empty() {
            return err("Give a pattern.".into());
        }
        let mut args = vec!["grep", "-n", "-I", "--untracked", if regex { "-E" } else { "-F" }, "-e", pattern, "--"];
        if !glob.trim().is_empty() {
            args.push(glob.trim());
        }
        let out = git_in(&self.ws.dir, &args);
        let lines: Vec<String> = out.lines().filter(|l| !l.contains("node_modules/")).map(|l| clip_line(l, 220)).collect();
        if lines.is_empty() {
            return ok("No match.".into());
        }
        let more = if lines.len() > SEARCH_LINES { format!("\n[{} more matches]", lines.len() - SEARCH_LINES) } else { String::new() };
        ok(format!("{}{more}", lines.into_iter().take(SEARCH_LINES).collect::<Vec<_>>().join("\n")))
    }

    fn edit(&self, rel: &str, old: &str, new: &str, all: bool) -> Done {
        let path = match self.path(rel) {
            Ok(p) => p,
            Err(e) => return err(e),
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => return err(format!("{rel}: {e}")),
        };
        if old.is_empty() {
            return err("old is empty: give the exact text to replace.".into());
        }
        let count = text.matches(old).count();
        let changed = match count {
            0 => return err(format!("{rel}: the text to replace isn't there exactly as given.{}", nearest(&text, old))),
            1 => text.replacen(old, new, 1),
            _ if all => text.replace(old, new),
            n => return err(format!("{rel}: the text to replace is there {n} times; give more of what surrounds it, or set all.")),
        };
        match std::fs::write(&path, changed) {
            Ok(()) => ok(format!("{rel}: replaced{}.", if count > 1 { format!(" {count} times") } else { String::new() })),
            Err(e) => err(format!("{rel}: {e}")),
        }
    }

    fn write(&self, rel: &str, content: &str) -> Done {
        let path = match self.path(rel) {
            Ok(p) => p,
            Err(e) => return err(e),
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let existed = path.exists();
        match std::fs::write(&path, content) {
            Ok(()) => ok(format!("{rel}: {}.", if existed { "replaced" } else { "created" })),
            Err(e) => err(format!("{rel}: {e}")),
        }
    }

    fn shell(&self, command: &str) -> Done {
        if command.trim().is_empty() {
            return err("Give a command.".into());
        }
        let r = check::run_cmd_said(&self.ws.dir, "sh", &["-c", command], SHELL_TIMEOUT);
        let code = if r.ok { "exit 0" } else { "failed" };
        Done::Answer { text: format!("{code}\n{}", check::tail(&r.said, SHELL_CHARS)), error: !r.ok }
    }

    /// Run every check now; what the builder is told.
    pub fn check(&mut self) -> String {
        let report = check::run(&self.ws.dir, &self.ws.picture, self.ws.kit.as_deref());
        // Something failed: was it so before the change? Asked once, on the commit the request started from.
        if !report.passed() && self.before.lock().is_ok_and(|b| b.is_none()) {
            let b = baseline(&self.ws);
            if let Ok(mut slot) = self.before.lock() {
                *slot = b;
            }
        }
        let before = self.before.lock().ok().and_then(|b| b.clone());
        let words = report.words(before.as_ref());
        self.checks.push(Checked { runs: report.runs.clone(), passed: report.passed(), new_failures: report.new_failures(before.as_ref()), skipped: report.skipped.clone() });
        self.last = Some(report);
        words
    }

    fn preview(&self) -> Done {
        match &self.last {
            None => ok("Nothing yet: run check first.".into()),
            Some(r) => {
                let console = if r.console.is_empty() { "No console errors.".to_owned() } else { r.console.join("\n") };
                ok(format!("Console:\n{console}\n\nServer output (end):\n{}", if r.server_log.is_empty() { "(none)" } else { &r.server_log }))
            }
        }
    }

    fn deploy(&mut self, summary: &str) -> Done {
        let files = changed_files(&self.ws.dir, &self.ws.base);
        if files.is_empty() {
            return err("Nothing has changed yet: make the change first.".into());
        }
        // Too far for a quick edit: to the fuller path, the files and why in the note, whatever the builder would say.
        if let Some(why) = reach(&files) {
            return Done::HandedOff {
                note: format!("Not deployed: {why}. Changed: {}. This needs the full path, with its review.", files.join(", ")),
                reason: if why.contains("(security") || why.contains("(server or data") { SECURITY.into() } else { "reach".into() },
            };
        }
        let words = self.check();
        let before = self.before.lock().ok().and_then(|b| b.clone());
        let fresh = self.last.as_ref().map(|r| r.new_failures(before.as_ref())).unwrap_or_default();
        if !fresh.is_empty() {
            return err(format!("Not deployed: the checks found what your change broke.\n{words}"));
        }
        let summary = if summary.trim().is_empty() { "Quick edit".to_owned() } else { summary.trim().to_owned() };
        let commit = match commit(&self.ws.dir, &summary, &files) {
            Ok(c) => c,
            Err(e) => return err(format!("Couldn't save the change: {e}")),
        };
        // Saved on the request's own branch, not on main yet. The last word before it lands: paused
        // meanwhile (while it was checked or saved too), or an engineer started on the project, it doesn't.
        if let Some(gate) = &self.gate
            && let Err(why) = gate()
        {
            return Done::HandedOff { note: format!("Not deployed: {why}. Changed: {}.", files.join(", ")), reason: "held".into() };
        }
        if self.ws.land == Land::Main {
            let landed = crate::worktree::merge_into_main(&self.ws.repo, &self.ws.branch, &format!("equipe: {summary}"));
            if let Err(e) = landed {
                return err(format!("Couldn't put the change on main: {e}. Call hand_off with a short note."));
            }
            if crate::worktree::has_origin(&self.ws.repo) {
                let _ = crate::worktree::push_main(&self.ws.repo);
            }
        }
        Done::Deployed { summary, commit, files }
    }
}

fn ok(text: String) -> Done {
    Done::Answer { text, error: false }
}

fn err(text: String) -> Done {
    Done::Answer { text, error: true }
}

fn clip_line(l: &str, max: usize) -> String {
    if l.chars().count() <= max { l.to_owned() } else { format!("{}…", l.chars().take(max).collect::<String>()) }
}

/// A hint when an edit's text isn't found: the line of the file most like its first line.
fn nearest(text: &str, old: &str) -> String {
    let first = old.lines().find(|l| !l.trim().is_empty()).unwrap_or(old).trim();
    if first.len() < 4 {
        return String::new();
    }
    let words: Vec<&str> = first.split_whitespace().collect();
    let best = text
        .lines()
        .enumerate()
        .map(|(i, l)| (words.iter().filter(|w| l.contains(**w)).count(), i, l))
        .filter(|(n, _, _)| *n > 0)
        .max_by_key(|(n, i, _)| (*n, std::cmp::Reverse(*i)));
    match best {
        Some((_, i, l)) => format!(" The closest line is {}: {}", i + 1, clip_line(l.trim(), 200)),
        None => String::new(),
    }
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    Command::new("git").arg("-C").arg(dir).args(args).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

/// The files changed in `dir` since `base`, new ones included.
pub fn changed_files(dir: &Path, base: &str) -> Vec<String> {
    let mut files: Vec<String> = git_in(dir, &["diff", "--name-only", base]).lines().map(str::to_owned).collect();
    files.extend(git_in(dir, &["ls-files", "--others", "--exclude-standard"]).lines().map(str::to_owned));
    files.retain(|f| !f.is_empty() && !generated(f));
    files.sort();
    files.dedup();
    files
}

/// What the build writes from the change (not changed by hand): never counted.
fn generated(f: &str) -> bool {
    f.starts_with("dist/") || f == "src/theme.css" || f == "src/fonts.css" || f.starts_with("node_modules/") || f.ends_with(".tsbuildinfo")
}

/// Why a change reaches further than a quick edit may, or `None`. Read from
/// the files it changes, never from what the builder says of it.
pub fn reach(files: &[String]) -> Option<String> {
    let mut units: Vec<String> = Vec::new();
    for f in files {
        // A message catalog per language: one change.
        let unit = if f.replace('\\', "/").contains("i18n/messages/") { "i18n/messages".to_owned() } else { f.clone() };
        if !units.contains(&unit) {
            units.push(unit);
        }
    }
    if units.len() > MAX_FILES {
        return Some(format!("it changes {} files", units.len()));
    }
    for f in files {
        // A path as git or a Windows checkout writes it: one form for every check below.
        let f = &f.replace('\\', "/");
        let lower = f.to_ascii_lowercase();
        let risky = [
            ("server code", &["server/", "api/", "functions/", "worker/", "workers/", "backend/", "server.js", "server.ts", "worker.js", "worker.ts", "src/worker"][..]),
            ("data", &["migrations/", "prisma/", "supabase/", "schema.", ".sql", "db/", "database"][..]),
            ("sign-in or accounts", &["auth", "login", "signin", "sign-in", "session", "account"][..]),
            ("payments", &["payment", "stripe", "checkout", "billing", "equipe-pay"][..]),
            ("settings or secrets", &[".env", "wrangler.", ".github/", "vite.config", "next.config", "tsconfig", "package.json", ".equipe/"][..]),
        ];
        for (what, words) in risky {
            if words.iter().any(|w| lower.contains(w)) {
                return Some(format!("it changes {f} ({what})"));
            }
        }
        // The floor every review holds to: server or data code is never a quick edit.
        if crate::review_gate::server_or_data_file(f) {
            return Some(format!("it changes {f} (server or data code)"));
        }
        if let Some(word) = security_word(f) {
            return Some(format!("it changes {f} (security: {word})"));
        }
    }
    None
}

/// Words of a path that name who may do what, or what keeps a site safe. Whole
/// words of the path only ([`path_words`]): `design/tokens.json` is the
/// design's tokens, `Pricing.tsx` a page of prices, neither a secret.
const SECURITY_WORDS: [&str; 20] = [
    "admin", "admins", "secret", "secrets", "token", "permission", "permissions", "rbac", "acl", "acls", "cookie", "cookies", "cors", "csrf", "csp", "jwt", "oauth",
    "webhook", "webhooks", "superuser",
];

/// Security names that mean the same inside a longer name (`myadmin.ts`,
/// `JWTVerifier.ts`, `OAuthClient.ts`): no page an owner asks to change has them in it.
const SECURITY_PARTS: [&str; 9] = ["admin", "oauth", "csrf", "xsrf", "jwt", "webhook", "rbac", "secret", "superuser"];

/// Longer everyday words with one of [`SECURITY_PARTS`] in them.
const NOT_SECURITY: [&str; 1] = ["badminton"];

/// The security name `path` has: one of [`SECURITY_WORDS`] as a word of its
/// own, or one of [`SECURITY_PARTS`] inside one of its names.
fn security_word(path: &str) -> Option<&'static str> {
    let path = path.replace('\\', "/");
    let words = path_words(&path);
    if let Some(w) = SECURITY_WORDS.into_iter().find(|w| words.iter().any(|x| x == w)) {
        return Some(w);
    }
    let lower = path.to_ascii_lowercase();
    let names: Vec<String> = lower.split(|c: char| !c.is_ascii_alphanumeric()).filter(|n| !n.is_empty()).map(|n| NOT_SECURITY.iter().fold(n.to_owned(), |n, ok| n.replace(ok, " "))).collect();
    SECURITY_PARTS.into_iter().find(|part| names.iter().any(|n| n.contains(part)))
}

/// A path's words, lower case: split at anything not a letter or digit, where
/// lower case turns upper (`AdminPanel.tsx`: admin, panel, tsx), and where an
/// upper-case run ends before a word (`JWTVerifier`: jwt, verifier), with
/// trailing digits dropped (`oauth2`: oauth).
fn path_words(path: &str) -> Vec<String> {
    let chars: Vec<char> = path.chars().collect();
    let mut words = Vec::new();
    let mut word = String::new();
    for (i, &c) in chars.iter().enumerate() {
        let prev = i.checked_sub(1).map(|j| chars[j]);
        let next = chars.get(i + 1).copied();
        let camel = c.is_ascii_uppercase() && prev.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit());
        let acronym_end = c.is_ascii_uppercase() && prev.is_some_and(|p| p.is_ascii_uppercase()) && next.is_some_and(|n| n.is_ascii_lowercase());
        if (!c.is_ascii_alphanumeric() || camel || acronym_end) && !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        if c.is_ascii_alphanumeric() {
            word.push(c.to_ascii_lowercase());
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words.into_iter().map(|w| w.trim_end_matches(|c: char| c.is_ascii_digit()).to_owned()).filter(|w| !w.is_empty()).collect()
}

/// The checks on the commit the request started from, in a checkout of their
/// own (the request's checkout has the change in it): what failed already.
fn baseline(ws: &Workspace) -> Option<Report> {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let path = std::env::temp_dir().join(format!("equipe-quick-before-{stamp}"));
    crate::worktree::add_detached(&ws.repo, &path, &ws.base).ok()?;
    crate::worktree::seed_dependencies(&path);
    let report = check::run(&path, &path.join("before.png"), ws.kit.as_deref());
    let _ = crate::worktree::remove_at(&path);
    Some(report)
}

/// Commit the change's own files in `dir` (never what the build wrote): the commit's id.
fn commit(dir: &Path, summary: &str, files: &[String]) -> Result<String, String> {
    let named = !git_in(dir, &["config", "user.email"]).trim().is_empty();
    let mut add = Command::new("git");
    add.arg("-C").arg(dir).args(["add", "-A", "--"]).args(files);
    let out = add.output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let mut c = Command::new("git");
    c.arg("-C").arg(dir);
    if !named {
        c.args(["-c", "user.name=equipe", "-c", "user.email=builder@equipe.app"]);
    }
    let out = c.args(["commit", "-q", "-m", summary]).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(git_in(dir, &["rev-parse", "HEAD"]).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws() -> Workspace {
        let dir = std::env::temp_dir().join(format!("qe-tools-{}-{}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(dir.join("public")).unwrap();
        std::fs::write(dir.join("public/index.html"), "<h1>Willow</h1>\n<p>Hello</p>\n<p>Hello</p>\n").unwrap();
        let g = |args: &[&str]| assert!(Command::new("git").arg("-C").arg(&dir).args(args).status().unwrap().success());
        g(&["init", "-q", "-b", "main"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "base"]);
        let base = git_in(&dir, &["rev-parse", "HEAD"]).trim().to_owned();
        Workspace { picture: dir.join("shot.png"), repo: dir.clone(), dir, branch: "main".into(), base, kit: None, land: Land::Branch }
    }

    /// Apart for every call, even two in the same tick on parallel tests.
    fn rand_suffix() -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("{}-{n}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos())
    }

    #[test]
    fn edits_replace_exact_text_once_and_say_why_not_otherwise() {
        let mut t = Tools::new(ws());
        let r = t.call("edit_file", &serde_json::json!({"path": "public/index.html", "old": "<h1>Willow</h1>", "new": "<h1>Find your class</h1>"}));
        assert_eq!(r, Done::Answer { text: "public/index.html: replaced.".into(), error: false });
        let Done::Answer { text, error: true } = t.call("edit_file", &serde_json::json!({"path": "public/index.html", "old": "<p>Hello</p>", "new": "x"})) else { panic!() };
        assert!(text.contains("2 times"), "{text}");
        let Done::Answer { text, error: true } = t.call("edit_file", &serde_json::json!({"path": "public/index.html", "old": "<p>Hello there</p>", "new": "x"})) else { panic!() };
        assert!(text.contains("closest line is 2"), "{text}");
        let Done::Answer { error: true, .. } = t.call("read_file", &serde_json::json!({"path": "../etc/passwd"})) else { panic!() };
        let Done::Answer { text, .. } = t.call("search", &serde_json::json!({"pattern": "Find your"})) else { panic!() };
        assert!(text.starts_with("public/index.html:1:"), "{text}");
        let _ = std::fs::remove_dir_all(&t.ws.dir);
    }

    #[test]
    fn deploy_commits_a_small_change_and_refuses_one_that_reaches_too_far() {
        let mut t = Tools::new(ws());
        let Done::Answer { error: true, .. } = t.call("deploy", &serde_json::json!({"summary": "x"})) else { panic!("nothing changed") };
        t.call("edit_file", &serde_json::json!({"path": "public/index.html", "old": "<h1>Willow</h1>", "new": "<h1>Find your class</h1>"}));
        let Done::Deployed { files, commit, .. } = t.call("deploy", &serde_json::json!({"summary": "New heading"})) else { panic!() };
        assert_eq!(files, vec!["public/index.html".to_owned()]);
        assert_eq!(commit.len(), 40);
        assert_eq!(reach(&["server.js".to_owned()]).as_deref(), Some("it changes server.js (server code)"));
        assert_eq!(reach(&["src/pages/login.tsx".to_owned()]).as_deref(), Some("it changes src/pages/login.tsx (sign-in or accounts)"));
        assert!(reach(&["a".into(), "b".into(), "c".into(), "d".into(), "e".into()]).is_some());
        assert_eq!(reach(&["src/i18n/messages/en.json".into(), "src/i18n/messages/de.json".into(), "src/i18n/messages/ko.json".into(), "src/App.tsx".into(), "design/tokens.json".into()]), None);
        let _ = std::fs::remove_dir_all(&t.ws.dir);
    }

    #[test]
    fn a_change_that_reaches_too_far_or_isnt_let_land_is_handed_over_with_its_files_and_why() {
        let mut t = Tools::new(ws());
        std::fs::create_dir_all(t.ws.dir.join("src")).unwrap();
        std::fs::write(t.ws.dir.join("src/useradmin.ts"), "export const x = 1;\n").unwrap();
        let Done::HandedOff { note, reason } = t.call("deploy", &serde_json::json!({"summary": "x"})) else { panic!("refused") };
        assert_eq!(reason, "security");
        assert!(note.contains("src/useradmin.ts") && note.contains("security: admin"), "{note}");
        // The builder can't claim code's reasons: its words would pass as code's.
        let Done::HandedOff { reason, .. } = t.call("hand_off", &serde_json::json!({"note": "x", "reason": "security"})) else { panic!() };
        assert_eq!(reason, "other");
        let Done::HandedOff { reason, .. } = t.call("hand_off", &serde_json::json!({"note": "x", "reason": "server"})) else { panic!() };
        assert_eq!(reason, "server");
        let _ = std::fs::remove_dir_all(&t.ws.dir);
    }

    #[test]
    fn the_last_word_before_main_comes_after_the_change_is_saved_on_its_own_branch() {
        // The studio site, and a request's own checkout of it, to land on main.
        let repo = std::env::temp_dir().join(format!("qe-tools-gate-{}-{}", std::process::id(), rand_suffix()));
        crate::quick_edit::scenarios::setup(&repo).unwrap();
        let home = repo.with_extension("home");
        let ws = Workspace { kit: None, ..Workspace::cut(&repo, &home, "g1", Land::Main).unwrap() };
        let main_before = git_in(&repo, &["rev-parse", "main"]);
        let (dir, base) = (ws.dir.clone(), ws.base.clone());
        let mut t = Tools::new(ws);
        // Paused while the change was saved: the gate is asked once it is, on its branch only, and says no.
        let asked_after_commit = Arc::new(Mutex::new(None));
        let seen = asked_after_commit.clone();
        t.gate = Some(Box::new(move || {
            *seen.lock().unwrap() = Some(git_in(&dir, &["rev-parse", "HEAD"]).trim() != base);
            Err("the person paused this project's work".into())
        }));
        t.call("edit_file", &serde_json::json!({"path": "public/index.html", "old": "<h1>Willow Yoga Studio</h1>", "new": "<h1>Find your class</h1>"}));
        let Done::HandedOff { note, reason } = t.call("deploy", &serde_json::json!({"summary": "New heading"})) else { panic!("held") };
        assert_eq!(reason, "held");
        assert!(note.contains("paused") && note.contains("public/index.html"), "{note}");
        assert_eq!(*asked_after_commit.lock().unwrap(), Some(true), "asked after the commit on the request's branch");
        assert_eq!(git_in(&repo, &["rev-parse", "main"]), main_before, "main unchanged");
        let shown = std::process::Command::new("git").arg("-C").arg(&repo).args(["show", "main:public/index.html"]).output().unwrap();
        assert!(!String::from_utf8_lossy(&shown.stdout).contains("Find your class"));
        t.ws.remove();
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn server_data_and_security_files_are_never_a_quick_edit_and_visible_pages_are() {
        let one = |f: &str| reach(&[f.to_owned()]);
        // Every kind of file the review floor (`review_gate::server_or_data_file`) holds back.
        for f in [
            "middleware.ts",
            "src/middleware/locale.ts",
            "src/routes/api/foo/+server.ts",
            "src/routes/contact/+page.server.ts",
            "src/hooks.server.ts",
            "app/orders/route.ts",
            "app/orders/route.js",
            "src/actions.ts",
            "firestore.rules",
            "storage.rules",
            "edge/geo.ts",
            "lambda/notify.js",
            "netlify/functions/hello.js",
            "src/lib/server/mail.ts",
            "pages/api/hello.ts",
            "schema/site.graphql",
            "wrangler.jsonc",
        ] {
            let why = one(f).unwrap_or_else(|| panic!("{f} went through"));
            assert!(why.contains("server") || why.contains("data") || why.contains("settings"), "{f}: {why}");
        }
        for (f, word) in [
            ("src/pages/admin/users.tsx", "admin"),
            ("src/components/AdminPanel.tsx", "admin"),
            ("src/webhook.ts", "webhook"),
            ("src/config/secrets.ts", "secrets"),
            ("src/lib/refreshToken.ts", "token"),
            ("src/lib/cookies.ts", "cookies"),
            ("src/cors.ts", "cors"),
            ("src/lib/csrf.ts", "csrf"),
            ("src/lib/jwt.ts", "jwt"),
            ("src/lib/permissions.ts", "permissions"),
            ("src/lib/rbac.ts", "rbac"),
            ("src/lib/JWTVerifier.ts", "jwt"),
            ("src/lib/CSRFCheck.ts", "csrf"),
            ("src/pages/myadmin.ts", "admin"),
            ("src/pages/useradmin.ts", "admin"),
            ("src\\pages\\admin\\Users.tsx", "admin"),
        ] {
            assert_eq!(one(f), Some(format!("it changes {} (security: {word})", f.replace('\\', "/"))), "{f}");
        }
        // What an owner asks to change: prices, hours, a menu, a booking button, the design's tokens.
        for f in [
            "src/pages/Pricing.tsx",
            "src/pages/Hours.tsx",
            "src/components/MenuCard.tsx",
            "src/components/BookButton.tsx",
            "src/components/Hero.tsx",
            "src/components/HeroRole.tsx",
            "src/components/Carousel.tsx",
            "public/prices.html",
            "public/robots.txt",
            "design/tokens.json",
            "src/routes/+page.svelte",
            "src/app/page.tsx",
            "src/components/hero-role.tsx",
            "src/pages/Badminton.tsx",
            "src\\pages\\Pricing.tsx",
        ] {
            assert_eq!(one(f), None, "{f}");
        }
        // A Windows path is read as any other: the review floor's folders too.
        assert_eq!(one("src\\middleware\\locale.ts").as_deref(), Some("it changes src/middleware/locale.ts (server or data code)"));
        assert!(one("app\\orders\\route.ts").is_some());
        assert_eq!(security_word("src/lib/OAuthClient.ts"), Some("oauth"));
        // Caught as sign-in already; the word is known on its own too.
        assert!(one("src/lib/oauth2.ts").is_some());
        assert_eq!(security_word("src/lib/oauth2.ts"), Some("oauth"));
        assert_eq!(path_words("src/components/AdminPanel2.tsx"), ["src", "components", "admin", "panel", "tsx"]);
    }
}
