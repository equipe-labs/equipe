//! The design precheck's results kept by what decides them, so a precheck of
//! a tree already checked is copied rather than rendered again: the daemon
//! prechecks every hand-in, and a hand-in, a retry and a design QA session's
//! pictures are often the very same commit.
//!
//! An entry (`~/.equipe/cache/precheck/<key>/`) is named by [`key`]: the
//! committed trees of the head and the base, the build's fingerprint of what
//! renders and judges (`PRECHECK_BUILD_HASH`, from `build.rs`: the probe
//! `precheck.mjs` and the Rust that plans, captures and judges), equipe's
//! version, the report's schema and the states asked for. It holds the report with its paths made relative to
//! the run's folder (`report.json`), every picture the report names
//! (`files/<path>`), and the design captures the run read from outside git
//! with their hashes (`deps.json`), checked again before an entry is used.
//! Whether a run may use or fill the cache at all — a clean worktree, no
//! outside server — is decided by `design_qa`; what is kept is only a run
//! that rendered all it set out to, without an error.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use equipe_core::design::precheck::{self, Report};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

/// The cache's own format: raised when what an entry holds changes.
const FORMAT: u32 = 1;
/// How many entries are kept, the most recently used.
pub(crate) const KEEP: usize = 32;
/// The SHA-256 of the sources that render and judge, from `build.rs`: any
/// change to them — a dev build's rule, a new probe — is a new cache.
const BUILD: &str = env!("PRECHECK_BUILD_HASH");
const DEPS: &str = "deps.json";
const FILES: &str = "files";
/// Touched each time an entry is written or used: what pruning sorts by.
const USED: &str = "used";

/// Where the cache is: under equipe's home (`EQUIPE_HOME`, else `~/.equipe`).
pub(crate) fn home() -> PathBuf {
    equipe_providers::credentials::equipe_home().join("cache").join("precheck")
}

/// What decides a precheck's result, besides the build that judges it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Inputs {
    /// `git rev-parse HEAD^{tree}`.
    pub head_tree: String,
    /// The base commit's tree, if there is a base.
    pub base_tree: Option<String>,
    /// The states asked for (`--states`), any order.
    pub states: Vec<String>,
}

/// The entry's name for `inputs` judged by the build fingerprinted `build`:
/// SHA-256 over each part, length first.
pub(crate) fn key(inputs: &Inputs, build: &str) -> String {
    let mut states = inputs.states.clone();
    states.sort();
    states.dedup();
    let mut hasher = sha2::Sha256::new();
    let parts = [FORMAT.to_string(), env!("CARGO_PKG_VERSION").to_owned(), build.to_owned(), inputs.head_tree.clone(), inputs.base_tree.clone().unwrap_or_else(|| "none".into()), precheck::SCHEMA.to_string(), states.len().to_string()];
    for part in parts.iter().chain(&states) {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hex(&hasher.finalize())
}

/// [`key`] for this build.
pub(crate) fn key_now(inputs: &Inputs) -> String {
    key(inputs, BUILD)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex(&sha2::Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A design capture a run read from outside git (docs/DESIGN-CAPTURES.md):
/// its path, and the SHA-256 of the bytes read as the base's picture and as
/// the branch's — `None` where there was none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Dep {
    pub rel: String,
    pub base: Option<String>,
    pub lent: Option<String>,
}

/// Why a run isn't kept, if it isn't: anything short of every picture it
/// set out to take, taken and compared.
pub(crate) fn unkept(report: &Report, whole: bool, in_budget: bool) -> Option<&'static str> {
    if !report.errors.is_empty() {
        Some("it had errors")
    } else if report.left_out > 0 {
        Some("states were left out")
    } else if report.failed() > 0 {
        Some("pictures failed")
    } else if report.axe.skipped.is_some() {
        Some("axe-core didn't run")
    } else if !whole {
        Some("its base wasn't compared")
    } else if !in_budget {
        Some("it ran past its time budget")
    } else {
        None
    }
}

/// Every path a report names: its pictures, the base's, and the crops.
fn paths_mut(report: &mut Report) -> Vec<&mut String> {
    let mut out: Vec<&mut String> = Vec::new();
    for s in &mut report.shots {
        out.extend(s.picture.as_mut());
        out.extend(s.baseline.as_mut());
        out.extend(s.diff.as_mut().and_then(|d| d.crop.as_mut()));
    }
    for f in &mut report.findings {
        out.extend(f.crop.as_mut());
    }
    out
}

/// A path from inside an entry or a run's folder: relative, and never out of it.
fn inside(rel: &str) -> bool {
    let p = Path::new(rel);
    !rel.is_empty() && p.components().all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// `report` with each path made relative to `out`; `None` when one is
/// outside it (it couldn't be copied back where it belongs).
fn relative(mut report: Report, out: &Path) -> Option<Report> {
    for p in paths_mut(&mut report) {
        let rel = Path::new(p.as_str()).strip_prefix(out).ok()?.to_str()?.replace('\\', "/");
        if !inside(&rel) {
            return None;
        }
        *p = rel;
    }
    Some(report)
}

/// Keep `report` of a run in `out` as `key` in `cache`, with its pictures and
/// `deps`: written whole under a temporary name, then renamed — another
/// writer of the same key, or a reader, never sees half of it. Then the
/// cache is pruned to [`KEEP`] entries. What went wrong, if it wasn't kept.
pub(crate) fn store(cache: &Path, key: &str, report: &Report, out: &Path, deps: &[Dep]) -> Result<(), String> {
    let kept = relative(report.clone(), out).ok_or("a picture is outside its folder")?;
    std::fs::create_dir_all(cache).map_err(|e| format!("{}: {e}", cache.display()))?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let tmp = cache.join(format!(".tmp-{}-{nanos}", std::process::id()));
    let written = (|| -> std::io::Result<()> {
        let mut kept = kept;
        for p in paths_mut(&mut kept) {
            let to = tmp.join(FILES).join(p.as_str());
            if !to.exists() {
                std::fs::create_dir_all(to.parent().unwrap_or(&tmp))?;
                std::fs::copy(out.join(p.as_str()), &to)?;
            }
        }
        std::fs::write(tmp.join(precheck::REPORT_JSON), serde_json::to_string_pretty(&kept).unwrap_or_default())?;
        std::fs::write(tmp.join(DEPS), serde_json::to_string_pretty(deps).unwrap_or_default())?;
        std::fs::write(tmp.join(USED), b"")?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e.to_string());
    }
    let entry = cache.join(key);
    // One that is there wasn't used (it was stale, or is half removed): replaced.
    let _ = std::fs::remove_dir_all(&entry);
    let settled = settle(&tmp, &entry);
    prune(cache, KEEP);
    settled
}

/// The written `tmp` renamed to `entry`. When the rename fails because
/// `entry` is there — another run kept the same key between the removal and
/// the rename, the same result — `tmp` goes and it is kept all the same.
fn settle(tmp: &Path, entry: &Path) -> Result<(), String> {
    match std::fs::rename(tmp, entry) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_dir_all(tmp);
            if entry.exists() { Ok(()) } else { Err(format!("{}: {e}", entry.display())) }
        }
    }
}

/// An entry read back for a run into `out`: its report with paths in `out`,
/// and the captures to check. `None` unless it is whole — its report reads
/// and every picture it names is there.
pub(crate) struct Entry {
    dir: PathBuf,
    report: Report,
    pub deps: Vec<Dep>,
}

pub(crate) fn open(cache: &Path, key: &str) -> Option<Entry> {
    let dir = cache.join(key);
    let report: Report = serde_json::from_str(&std::fs::read_to_string(dir.join(precheck::REPORT_JSON)).ok()?).ok()?;
    let deps: Vec<Dep> = serde_json::from_str(&std::fs::read_to_string(dir.join(DEPS)).ok()?).ok()?;
    if report.schema != precheck::SCHEMA {
        return None;
    }
    let mut report = report;
    for p in paths_mut(&mut report) {
        if !inside(p) || !dir.join(FILES).join(p.as_str()).is_file() {
            return None;
        }
    }
    Some(Entry { dir, report, deps })
}

impl Entry {
    /// Its pictures copied into `out` where the report names them, and the
    /// report with those paths; `None` (and nothing left behind) when a copy fails.
    pub(crate) fn restore(self, out: &Path) -> Option<Report> {
        let mut report = self.report;
        let mut copied: Vec<PathBuf> = Vec::new();
        let mut ok = true;
        for p in paths_mut(&mut report) {
            let to = out.join(p.as_str());
            if !copied.contains(&to) {
                let done = std::fs::create_dir_all(to.parent().unwrap_or(out)).and_then(|()| std::fs::copy(self.dir.join(FILES).join(p.as_str()), &to));
                if done.is_err() {
                    ok = false;
                    break;
                }
                copied.push(to.clone());
            }
            *p = to.to_string_lossy().into_owned();
        }
        if !ok {
            for c in copied {
                let _ = std::fs::remove_file(c);
            }
            return None;
        }
        let _ = std::fs::write(self.dir.join(USED), b"");
        Some(report)
    }
}

/// When an entry was last written or used.
fn used_at(entry: &Path) -> SystemTime {
    std::fs::metadata(entry.join(USED)).or_else(|_| std::fs::metadata(entry)).and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH)
}

/// The cache down to its `keep` most recently used entries, and temporary
/// folders a run left over an hour ago gone.
pub(crate) fn prune(cache: &Path, keep: usize) {
    let Ok(read) = std::fs::read_dir(cache) else { return };
    let mut entries: Vec<(SystemTime, PathBuf)> = Vec::new();
    for e in read.flatten() {
        let path = e.path();
        if !path.is_dir() {
            continue;
        }
        if e.file_name().to_string_lossy().starts_with('.') {
            let old = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(3600));
            if old {
                let _ = std::fs::remove_dir_all(&path);
            }
            continue;
        }
        entries.push((used_at(&path), path));
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.0));
    for (_, path) in entries.into_iter().skip(keep) {
        let _ = std::fs::remove_dir_all(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use equipe_core::design::precheck::{Diff, Shot};

    pub(crate) fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("equipe-precheck-cache-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn inputs() -> Inputs {
        Inputs { head_tree: "aaa".into(), base_tree: Some("bbb".into()), states: vec!["f/s/b".into(), "f/s/a".into()] }
    }

    #[test]
    fn the_key_changes_with_each_thing_that_decides_the_result() {
        assert_eq!(BUILD.len(), 64, "build.rs sets the fingerprint");
        assert_eq!(key_now(&inputs()), key(&inputs(), BUILD));
        let k = key(&inputs(), "probe");
        assert_eq!(k.len(), 64);
        assert_eq!(k, key(&Inputs { states: vec!["f/s/a".into(), "f/s/b".into(), "f/s/a".into()], ..inputs() }, "probe"), "the states in any order, each once");
        let others = [
            key(&Inputs { head_tree: "aab".into(), ..inputs() }, "probe"),
            key(&Inputs { base_tree: Some("bbc".into()), ..inputs() }, "probe"),
            key(&Inputs { base_tree: None, ..inputs() }, "probe"),
            key(&Inputs { states: vec!["f/s/a".into()], ..inputs() }, "probe"),
            key(&Inputs { states: Vec::new(), ..inputs() }, "probe"),
            key(&inputs(), "probe 2"),
            key(&inputs(), BUILD),
        ];
        for (n, other) in others.iter().enumerate() {
            assert_ne!(&k, other, "change {n}");
        }
        // Length-prefixed: parts that run together differently are different.
        assert_ne!(key(&Inputs { head_tree: "ab".into(), base_tree: Some("c".into()), states: vec![] }, "p"), key(&Inputs { head_tree: "a".into(), base_tree: Some("bc".into()), states: vec![] }, "p"));
    }

    /// A finished run's folder: two pictures, a base, a crop; and its report.
    fn finished(out: &Path) -> Report {
        for f in ["shots/f/s/a.light.390.normal.png", "base/f/s/a.light.390.png", "crops/change-0.png"] {
            std::fs::create_dir_all(out.join(f).parent().unwrap()).unwrap();
            std::fs::write(out.join(f), f).unwrap();
        }
        let at = |f: &str| Some(out.join(f).to_string_lossy().into_owned());
        Report {
            schema: precheck::SCHEMA,
            ticket: Some(1),
            head: Some("h1".into()),
            shots: vec![Shot {
                key: "f/s/a".into(),
                condition: "390.light.normal".into(),
                picture: at("shots/f/s/a.light.390.normal.png"),
                baseline: at("base/f/s/a.light.390.png"),
                diff: Some(Diff { share: 0.2, changed: true, crop: at("crops/change-0.png"), ..Diff::default() }),
                ..Shot::default()
            }],
            secs: 40,
            ..Report::default()
        }
    }

    #[test]
    fn an_entry_comes_back_into_another_folder_with_its_pictures_there() {
        let dir = temp("restore");
        let (cache, out) = (dir.join("cache"), dir.join("run1"));
        let report = finished(&out);
        let deps = vec![Dep { rel: "design/flows/f/s/a.light.390.png".into(), base: Some("x".into()), lent: None }];
        store(&cache, "k1", &report, &out, &deps).unwrap();
        let kept = std::fs::read_to_string(cache.join("k1").join(precheck::REPORT_JSON)).unwrap();
        assert!(!kept.contains(&*out.to_string_lossy()), "kept relative: {kept}");
        let again = dir.join("run2");
        let entry = open(&cache, "k1").unwrap();
        assert_eq!(entry.deps, deps);
        let back = entry.restore(&again).unwrap();
        let picture = back.shots[0].picture.clone().unwrap();
        assert_eq!(picture, again.join("shots/f/s/a.light.390.normal.png").to_string_lossy());
        assert_eq!(std::fs::read_to_string(&picture).unwrap(), "shots/f/s/a.light.390.normal.png");
        assert!(Path::new(back.shots[0].baseline.as_deref().unwrap()).is_file() && Path::new(back.shots[0].diff.as_ref().unwrap().crop.as_deref().unwrap()).is_file());
        // A picture gone from the entry: it isn't used.
        std::fs::remove_file(cache.join("k1").join(FILES).join("base/f/s/a.light.390.png")).unwrap();
        assert!(open(&cache, "k1").is_none());
        assert!(open(&cache, "k2").is_none(), "no entry");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_picture_outside_its_folder_isnt_kept() {
        let dir = temp("outside");
        let out = dir.join("run");
        let mut report = finished(&out);
        report.shots[0].baseline = Some(dir.join("elsewhere.png").to_string_lossy().into_owned());
        assert!(store(&dir.join("cache"), "k", &report, &out, &[]).is_err());
        assert!(!dir.join("cache").join("k").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_key_already_there_is_kept_whether_replaced_or_won_by_another_run() {
        let dir = temp("present");
        let (cache, out) = (dir.join("cache"), dir.join("run"));
        let report = finished(&out);
        // An entry already under the key: replaced by this run.
        std::fs::create_dir_all(cache.join("k").join("stale")).unwrap();
        store(&cache, "k", &report, &out, &[]).unwrap();
        assert!(open(&cache, "k").is_some() && !cache.join("k").join("stale").exists());
        // Another writer renamed the same key into place first: Ok, and the temporary folder gone.
        let tmp = cache.join(".tmp-race");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join(USED), b"").unwrap();
        assert_eq!(settle(&tmp, &cache.join("k")), Ok(()));
        assert!(!tmp.exists() && open(&cache, "k").is_some(), "the winner's entry stays");
        // A rename that fails with nothing there is still an error.
        let lone = dir.join(".tmp-lone");
        assert!(settle(&lone, &dir.join("missing").join("k")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_a_whole_run_is_kept() {
        let whole = Report { schema: precheck::SCHEMA, ..Report::default() };
        assert_eq!(unkept(&whole, true, true), None);
        assert!(unkept(&Report { errors: vec!["the preview didn't start".into()], ..whole.clone() }, true, true).is_some());
        assert!(unkept(&Report { left_out: 1, ..whole.clone() }, true, true).is_some());
        assert!(unkept(&Report { shots: vec![Shot { error: Some("timed out".into()), ..Shot::default() }], ..whole.clone() }, true, true).is_some());
        assert!(unkept(&Report { axe: precheck::AxeRun { ran: 0, skipped: Some("offline".into()) }, ..whole.clone() }, true, true).is_some());
        assert!(unkept(&whole, false, true).is_some());
        assert!(unkept(&whole, true, false).is_some());
    }

    #[test]
    fn pruning_keeps_the_most_recently_used() {
        let dir = temp("prune");
        for n in 0..5u64 {
            let entry = dir.join(format!("k{n}"));
            std::fs::create_dir_all(&entry).unwrap();
            let file = std::fs::File::create(entry.join(USED)).unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000 + n * 1000)).unwrap();
        }
        std::fs::create_dir_all(dir.join(".tmp-1-2")).unwrap();
        prune(&dir, 3);
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, [".tmp-1-2", "k2", "k3", "k4"], "a fresh temporary folder may be another run's, mid-write");
        let _ = std::fs::remove_dir_all(dir);
    }
}
