//! The lane's checks (stage 0): what code can tell of a change without a model.
//! The project's build (types included where its build runs them), its
//! linter and its existing tests, as its `package.json` declares them; then
//! the page itself, opened in headless Chrome: errors in its console, scripts
//! that threw, pictures and styles that failed to load, its own links that
//! lead nowhere, and a picture of it for the person.
//!
//! Only failures go back to the builder. A check that failed before the change
//! too ([`Report::new_failures`] against the run at the request's start) is
//! said to be old, and doesn't hold a deploy back.

use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// One check, as it went.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub name: String,
    pub ok: bool,
    pub secs: f64,
    /// What it said, cut to its end; empty when it passed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub said: String,
}

/// Every check of one go.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub runs: Vec<Run>,
    /// What the page's console said in red, and scripts that threw.
    pub console: Vec<String>,
    /// Requests that failed: pictures, styles, scripts.
    pub failed: Vec<String>,
    /// The page's own links that answer an error.
    pub links: Vec<String>,
    /// Checks that could not run here, and why.
    pub skipped: Vec<String>,
    /// The picture of the page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<PathBuf>,
    /// The end of the preview server's output.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_log: String,
}

impl Report {
    /// Whether everything that ran passed and the page showed no problem.
    pub fn passed(&self) -> bool {
        self.runs.iter().all(|r| r.ok) && self.console.is_empty() && self.failed.is_empty() && self.links.is_empty()
    }

    /// The failures of this go that `before` (the run at the request's start)
    /// didn't have: what the change broke.
    pub fn new_failures(&self, before: Option<&Report>) -> Vec<String> {
        let old = |list: &[String], x: &String| before.is_some_and(|_| list.contains(x));
        let mut out = Vec::new();
        for r in self.runs.iter().filter(|r| !r.ok) {
            if !before.is_some_and(|b| b.runs.iter().any(|o| o.name == r.name && !o.ok)) {
                out.push(format!("{} failed", r.name));
            }
        }
        let b = before.cloned().unwrap_or_default();
        out.extend(self.console.iter().filter(|c| !old(&b.console, c)).map(|c| format!("console: {c}")));
        out.extend(self.failed.iter().filter(|c| !old(&b.failed, c)).map(|c| format!("failed to load: {c}")));
        out.extend(self.links.iter().filter(|c| !old(&b.links, c)).map(|c| format!("broken link: {c}")));
        out
    }

    /// What the builder is told: the failures only, each with what it said;
    /// those that failed before the change marked so.
    pub fn words(&self, before: Option<&Report>) -> String {
        let ran: Vec<&str> = self.runs.iter().map(|r| r.name.as_str()).collect();
        let mut out = String::new();
        let fresh = self.new_failures(before);
        if self.passed() {
            out.push_str(&format!("All checks passed ({}{}).", ran.join(", "), if self.picture.is_some() { ", page opened" } else { "" }));
        } else if fresh.is_empty() {
            out.push_str("Nothing your change broke. These failed before it too, so they are not yours:\n");
        } else {
            out.push_str("Failed:\n");
        }
        for r in self.runs.iter().filter(|r| !r.ok) {
            let was = before.is_some_and(|b| b.runs.iter().any(|o| o.name == r.name && !o.ok));
            out.push_str(&format!("\n## {}{}\n{}\n", r.name, if was { " (failed before your change too)" } else { "" }, r.said.trim()));
        }
        let b = before.cloned().unwrap_or_default();
        for (title, list, old) in [("Browser console errors", &self.console, &b.console), ("Failed to load", &self.failed, &b.failed), ("Broken links", &self.links, &b.links)] {
            if !list.is_empty() {
                out.push_str(&format!("\n## {title}\n"));
                for x in list {
                    out.push_str(&format!("- {x}{}\n", if before.is_some() && old.contains(x) { " (before your change too)" } else { "" }));
                }
            }
        }
        if !self.skipped.is_empty() {
            out.push_str(&format!("\nNot run here: {}.", self.skipped.join("; ")));
        }
        out
    }
}

/// How long each kind of check may take.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(420);
const BUILD_TIMEOUT: Duration = Duration::from_secs(300);
const TEST_TIMEOUT: Duration = Duration::from_secs(180);
const LINT_TIMEOUT: Duration = Duration::from_secs(120);
const SERVER_READY: Duration = Duration::from_secs(25);
const PAGE_TIMEOUT: Duration = Duration::from_secs(60);
/// How much of a failing check's output is kept: its end.
const SAID_CHARS: usize = 2_500;

/// Run every check on the checkout at `dir`; the page's picture goes to
/// `picture` when the page can be opened. `kit`: the folder where Playwright
/// is installed (equipe's design kit), when there is one.
pub fn run(dir: &Path, picture: &Path, kit: Option<&Path>) -> Report {
    let mut report = Report::default();
    let pkg: Option<serde_json::Value> = std::fs::read_to_string(dir.join("package.json")).ok().and_then(|t| serde_json::from_str(&t).ok());
    let scripts = |name: &str| pkg.as_ref().and_then(|p| p.get("scripts")).and_then(|s| s.get(name)).and_then(|v| v.as_str()).map(str::to_owned);
    if let Some(p) = &pkg {
        let has_deps = ["dependencies", "devDependencies"].iter().any(|k| p.get(*k).and_then(|d| d.as_object()).is_some_and(|o| !o.is_empty()));
        if has_deps && !dir.join("node_modules").exists() {
            let ci = dir.join("package-lock.json").exists();
            let r = run_cmd(dir, "npm", &[if ci { "ci" } else { "install" }, "--no-audit", "--no-fund", "--loglevel=error"], INSTALL_TIMEOUT);
            if !r.ok {
                report.runs.push(Run { name: "install".into(), ..r });
                return report;
            }
        }
        let build = scripts("build");
        if build.is_some() {
            report.runs.push(Run { name: "build".into(), ..run_cmd(dir, "npm", &["run", "build", "--silent"], BUILD_TIMEOUT) });
        }
        // Types, where the build doesn't check them itself.
        let types_in_build = build.as_deref().is_some_and(|b| b.contains("tsc"));
        if !types_in_build && dir.join("tsconfig.json").exists() {
            if dir.join("node_modules/.bin/tsc").exists() {
                report.runs.push(Run { name: "types".into(), ..run_cmd(dir, "node_modules/.bin/tsc", &["--noEmit", "-p", "."], BUILD_TIMEOUT) });
            } else {
                report.skipped.push("types (no TypeScript installed)".into());
            }
        }
        if scripts("lint").is_some() {
            report.runs.push(Run { name: "lint".into(), ..run_cmd(dir, "npm", &["run", "lint", "--silent"], LINT_TIMEOUT) });
        }
        if scripts("test").is_some_and(|t| !t.contains("no test specified")) {
            report.runs.push(Run { name: "tests".into(), ..run_cmd(dir, "npm", &["test", "--silent"], TEST_TIMEOUT) });
        }
    }
    // The page.
    let Some(kit) = kit.filter(|k| k.join("node_modules/playwright").is_dir()) else {
        report.skipped.push("the page (no browser tools on this machine)".into());
        return report;
    };
    let built = dir.join("dist/index.html").is_file();
    let mut server: Option<Served> = None;
    let url = if built {
        server = serve_static(&dir.join("dist")).ok();
        server.as_ref().map(|s| s.url.clone())
    } else if scripts("start").is_some() {
        server = start_script(dir).ok();
        server.as_ref().map(|s| s.url.clone())
    } else {
        let root = [dir.join("public"), dir.to_path_buf()].into_iter().find(|d| d.join("index.html").is_file());
        if let Some(root) = root {
            server = serve_static(&root).ok();
        }
        server.as_ref().map(|s| s.url.clone())
    };
    let Some(url) = url else {
        report.skipped.push("the page (no page to open)".into());
        return report;
    };
    let script = kit.join("quick-page.mjs");
    let _ = std::fs::write(&script, include_str!("page.mjs"));
    let started = Instant::now();
    let shot = run_cmd_said(kit, "node", &[&script.to_string_lossy(), &url, "--out", &picture.to_string_lossy()], PAGE_TIMEOUT);
    if let Some(line) = shot.said.lines().rev().find_map(|l| l.strip_prefix("equipe-quick-page: ")).or_else(|| last_line_of(&shot.said))
        && let Ok(seen) = serde_json::from_str::<Seen>(line)
    {
        report.console = seen.console;
        report.failed = seen.failed;
        report.links = seen.links;
        if let Some(err) = seen.error {
            report.runs.push(Run { name: "page".into(), ok: false, secs: started.elapsed().as_secs_f64(), said: format!("the page didn't open: {err}") });
        }
    } else {
        report.skipped.push("the page (the browser didn't answer)".into());
    }
    if picture.is_file() {
        report.picture = Some(picture.to_path_buf());
    }
    if let Some(s) = server {
        report.server_log = s.stop();
    }
    report
}

fn last_line_of(said: &str) -> Option<&str> {
    said.lines().rev().find(|l| l.contains("equipe-quick-page: ")).and_then(|l| l.split_once("equipe-quick-page: ").map(|(_, j)| j))
}

#[derive(Deserialize)]
struct Seen {
    #[serde(default)]
    console: Vec<String>,
    #[serde(default)]
    failed: Vec<String>,
    #[serde(default)]
    links: Vec<String>,
    #[serde(default)]
    error: Option<String>,
}

/// A command run in `dir` within `timeout`: whether it exited 0, the end of what it said, how long.
pub fn run_cmd(dir: &Path, program: &str, args: &[&str], timeout: Duration) -> Run {
    run_cmd_with(dir, program, args, timeout, false)
}

/// [`run_cmd`], keeping what it said when it passed too.
pub fn run_cmd_said(dir: &Path, program: &str, args: &[&str], timeout: Duration) -> Run {
    run_cmd_with(dir, program, args, timeout, true)
}

fn run_cmd_with(dir: &Path, program: &str, args: &[&str], timeout: Duration, keep: bool) -> Run {
    let started = Instant::now();
    let child = Command::new(program).args(args).current_dir(dir).env("CI", "1").env("FORCE_COLOR", "0").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return Run { name: program.into(), ok: false, secs: 0.0, said: format!("{program} couldn't start: {e}") },
    };
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => break None,
        }
    };
    let said = format!("{}{}", out.join().unwrap_or_default(), err.join().unwrap_or_default());
    let ok = status.is_some_and(|s| s.success());
    let said = match status {
        None => format!("stopped after {}s without finishing\n{}", timeout.as_secs(), tail(&said, SAID_CHARS)),
        Some(_) if ok && !keep => String::new(),
        Some(_) => tail(&said, SAID_CHARS),
    };
    Run { name: program.into(), ok, secs: started.elapsed().as_secs_f64(), said }
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut p) = pipe {
            let mut buf = Vec::new();
            let _ = p.read_to_end(&mut buf);
            s = String::from_utf8_lossy(&buf).into_owned();
        }
        s
    })
}

/// The end of `s`, at most `max` bytes, on a character boundary.
pub fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("[…]{}", &s[start..])
}

/// A page served for the check, stopped when dropped or asked.
struct Served {
    url: String,
    stop: Arc<AtomicBool>,
    child: Option<std::process::Child>,
    log: Option<PathBuf>,
}

impl Served {
    fn stop(mut self) -> String {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.log.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).map(|s| tail(&s, 2_000)).unwrap_or_default()
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// The project's own server (`npm start`) on a free port, once it answers.
fn start_script(dir: &Path) -> Result<Served, String> {
    let port = free_port()?;
    let log = std::env::temp_dir().join(format!("equipe-quick-server-{port}.log"));
    let file = std::fs::File::create(&log).map_err(|e| e.to_string())?;
    let err = file.try_clone().map_err(|e| e.to_string())?;
    let child = Command::new("npm").args(["start", "--silent"]).current_dir(dir).env("PORT", port.to_string()).stdin(Stdio::null()).stdout(file).stderr(err).spawn().map_err(|e| e.to_string())?;
    let served = Served { url: format!("http://127.0.0.1:{port}/"), stop: Arc::new(AtomicBool::new(false)), child: Some(child), log: Some(log) };
    let started = Instant::now();
    while started.elapsed() < SERVER_READY {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok(served);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err("the project's server didn't start".into())
}

fn free_port() -> Result<u16, String> {
    TcpListener::bind(("127.0.0.1", 0)).and_then(|l| l.local_addr()).map(|a| a.port()).map_err(|e| e.to_string())
}

/// `root`'s files over HTTP on a free port: a built site, or a plain one.
/// An address with no file extension that isn't there is the app's own route: its `index.html`.
fn serve_static(root: &Path) -> Result<Served, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let stop = Arc::new(AtomicBool::new(false));
    let (root, flag) = (root.to_path_buf(), stop.clone());
    std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let root = root.clone();
                    std::thread::spawn(move || answer(stream, &root));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    });
    Ok(Served { url: format!("http://127.0.0.1:{port}/"), stop, child: None, log: None })
}

fn answer(mut stream: TcpStream, root: &Path) {
    use std::io::Write;
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = [0u8; 8192];
    let n = stream.read(&mut buf).unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]);
    let path = head.split_whitespace().nth(1).unwrap_or("/").split(['?', '#']).next().unwrap_or("/").to_owned();
    let path = percent_decode(&path);
    let rel = path.trim_start_matches('/');
    let safe = !rel.split('/').any(|p| p == "..");
    let mut file = root.join(if rel.is_empty() { "index.html" } else { rel });
    if safe && file.is_dir() {
        file = file.join("index.html");
    }
    if safe && !file.is_file() && !rel.rsplit('/').next().unwrap_or("").contains('.') {
        let html = root.join(format!("{rel}.html"));
        file = if html.is_file() { html } else { root.join("index.html") };
    }
    let (status, body) = match (safe, std::fs::read(&file)) {
        (true, Ok(b)) => ("200 OK", b),
        _ => ("404 Not Found", b"not found".to_vec()),
    };
    let kind = match file.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" | "webmanifest" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        _ => "application/octet-stream",
    };
    let _ = write!(stream, "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
    let _ = stream.write_all(&body);
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_failures_go_back_and_old_ones_are_said_to_be_old() {
        let before = Report { runs: vec![Run { name: "lint".into(), ok: false, secs: 1.0, said: "old lint".into() }], console: vec!["old error".into()], ..Default::default() };
        let now = Report {
            runs: vec![Run { name: "build".into(), ok: true, secs: 1.0, said: String::new() }, Run { name: "lint".into(), ok: false, secs: 1.0, said: "old lint".into() }],
            console: vec!["old error".into()],
            ..Default::default()
        };
        assert!(now.new_failures(Some(&before)).is_empty());
        let w = now.words(Some(&before));
        assert!(w.starts_with("Nothing your change broke") && w.contains("(failed before your change too)") && !w.contains("## build"), "{w}");
        let worse = Report { console: vec!["old error".into(), "Uncaught x is not defined".into()], ..now.clone() };
        assert_eq!(worse.new_failures(Some(&before)), vec!["console: Uncaught x is not defined".to_owned()]);
        let fine = Report { runs: vec![Run { name: "tests".into(), ok: true, secs: 1.0, said: String::new() }], ..Default::default() };
        assert_eq!(fine.words(None), "All checks passed (tests).");
    }

    #[test]
    fn a_plain_site_is_served_and_a_route_falls_back_to_its_page() {
        let dir = std::env::temp_dir().join(format!("qe-serve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), "<h1>hi</h1>").unwrap();
        std::fs::write(dir.join("a b.css"), "h1{}").unwrap();
        let s = serve_static(&dir).unwrap();
        let get = |path: &str| {
            use std::io::Write;
            let port: u16 = s.url.trim_end_matches('/').rsplit(':').next().unwrap().parse().unwrap();
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(c, "GET {path} HTTP/1.1\r\nhost: x\r\n\r\n").unwrap();
            let mut out = String::new();
            let _ = c.read_to_string(&mut out);
            out
        };
        assert!(get("/").contains("<h1>hi</h1>"));
        assert!(get("/pricing").contains("<h1>hi</h1>"));
        assert!(get("/a%20b.css").contains("h1{}"));
        assert!(get("/missing.png").starts_with("HTTP/1.1 404"));
        assert!(get("/../etc/passwd").starts_with("HTTP/1.1 404"));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole check on the studio site, with equipe's design kit (`~/.equipe/design-kit`): run by hand.
    #[test]
    #[ignore]
    fn the_studio_site_is_checked_and_its_page_photographed() {
        let kit = equipe_providers::credentials::equipe_home().join("design-kit");
        let dir = std::env::temp_dir().join(format!("qe-check-{}", std::process::id()));
        crate::quick_edit::scenarios::setup(&dir).unwrap();
        let shot = dir.join("shot.png");
        let r = run(&dir, &shot, Some(&kit));
        eprintln!("{r:#?}");
        assert!(r.runs.iter().any(|x| x.name == "tests" && x.ok), "{r:?}");
        assert!(r.picture.is_some() && r.skipped.is_empty(), "{r:?}");
        assert!(r.passed(), "the site as it starts has nothing wrong: {r:?}");
        // A broken picture and a script error are found.
        let html = std::fs::read_to_string(dir.join("public/index.html")).unwrap().replace("</main>", "</main><img src=\"/img/nope.png\" alt=\"x\"><script>missingFn()</script>");
        std::fs::write(dir.join("public/index.html"), html).unwrap();
        let r = run(&dir, &shot, Some(&kit));
        assert!(r.failed.iter().any(|f| f.contains("nope.png")) && r.console.iter().any(|c| c.contains("missingFn")), "{r:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_command_that_runs_too_long_is_stopped_and_said_so() {
        let r = run_cmd(Path::new("."), "sleep", &["5"], Duration::from_millis(300));
        assert!(!r.ok && r.said.starts_with("stopped after"), "{r:?}");
        let r = run_cmd(Path::new("."), "sh", &["-c", "echo boom; exit 3"], Duration::from_secs(5));
        assert!(!r.ok && r.said.contains("boom"));
    }
}
