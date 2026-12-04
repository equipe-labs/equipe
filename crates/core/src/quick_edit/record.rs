//! One line per request the lane saw, in `<equipe home>/quick-edit/records.jsonl`:
//! which way it went (the lane, or the fuller path as the comparison group),
//! its calls and tokens by kind, what it cost, how long it took, the checks and
//! how they went, and — filled in later, within a day — whether the person
//! asked for the same thing again or the change was taken back.
//!
//! What the comparison group's requests cost is in the platform's ledger (by
//! ticket); here they are only counted, with when they came, so the two can be
//! put side by side.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::Tokens;
use super::agent::{CallStat, Ending, Outcome, Sizes};
use super::tools::Checked;

/// How long after a change a request like it, or its undoing, counts against it.
pub const FOLLOW_UP_SECS: u64 = 24 * 60 * 60;
/// How alike two requests' words must be to count as asking again.
pub const SAME_ASK: f64 = 0.5;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub at: u64,
    pub squad: String,
    pub project: String,
    /// `quick`: the lane did it. `control`: eligible, kept on the fuller path at random.
    pub lane: String,
    /// The person's words, for telling a repeat ask (kept on the team's own machine only).
    pub ask: String,
    /// How it ended: `deployed`, `replied`, `asked`, `handed_off`, `failed` (`control`: none).
    pub ending: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub calls: usize,
    pub tokens: Tokens,
    pub per_call: Vec<CallStat>,
    pub cost_usd: f64,
    pub charge_usd: f64,
    pub wall_secs: f64,
    pub checks: Vec<Checked>,
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub sizes: Sizes,
    pub model: String,
    pub effort: String,
    pub tools: Vec<String>,
    pub guarded: Vec<String>,
    /// The person asked for the same thing again within a day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasked: Option<bool>,
    /// The change was undone within a day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverted: Option<bool>,
}

impl Record {
    /// The record of a lane run.
    #[allow(clippy::too_many_arguments)]
    pub fn of(id: &str, at: u64, squad: &str, project: &str, ask: &str, out: &Outcome, model: &str, effort: &str) -> Record {
        let (ending, reason, files, commit) = match &out.ending {
            Ending::Deployed { files, commit, .. } => ("deployed", None, files.clone(), Some(commit.clone())),
            Ending::Replied { .. } => ("replied", None, Vec::new(), None),
            Ending::Asked { .. } => ("asked", None, Vec::new(), None),
            Ending::HandedOff { reason, .. } => ("handed_off", Some(reason.clone()), Vec::new(), None),
            Ending::Failed { why } => ("failed", Some(why.chars().take(200).collect()), Vec::new(), None),
        };
        Record {
            id: id.into(),
            at,
            squad: squad.into(),
            project: project.into(),
            lane: "quick".into(),
            ask: ask.chars().take(400).collect(),
            ending: ending.into(),
            reason,
            calls: out.calls.len(),
            tokens: out.tokens,
            per_call: out.calls.clone(),
            cost_usd: out.cost,
            charge_usd: super::charge(out.cost),
            wall_secs: out.wall_secs,
            checks: out.checks.clone(),
            files,
            commit,
            sizes: out.sizes,
            model: model.into(),
            effort: effort.into(),
            tools: out.tools.clone(),
            guarded: out.guarded.clone(),
            reasked: None,
            reverted: None,
        }
    }

    /// The record of an eligible request kept on the fuller path.
    pub fn control(id: &str, at: u64, squad: &str, project: &str, ask: &str) -> Record {
        Record { id: id.into(), at, squad: squad.into(), project: project.into(), lane: "control".into(), ask: ask.chars().take(400).collect(), ending: "control".into(), ..Default::default() }
    }
}

pub fn path(home: &Path) -> PathBuf {
    home.join("quick-edit").join("records.jsonl")
}

/// Keep `r`, one line at the end.
pub fn append(home: &Path, r: &Record) -> std::io::Result<()> {
    use std::io::Write;
    let p = path(home);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p)?;
    writeln!(f, "{}", serde_json::to_string(r).map_err(std::io::Error::other)?)
}

/// Every record kept (a line that can't be read is skipped).
pub fn read(home: &Path) -> Vec<Record> {
    std::fs::read_to_string(path(home)).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn write_all(home: &Path, records: &[Record]) -> std::io::Result<()> {
    let p = path(home);
    let tmp = p.with_extension("jsonl.tmp");
    let body: String = records.iter().filter_map(|r| serde_json::to_string(r).ok()).map(|l| l + "\n").collect();
    std::fs::write(&tmp, body)?;
    std::fs::rename(tmp, p)
}

/// How alike two requests' words are: the share of their words in common (0 to 1).
pub fn alike(a: &str, b: &str) -> f64 {
    let words = |s: &str| -> std::collections::BTreeSet<String> { super::project::ask_words(s).into_iter().collect() };
    let (a, b) = (words(a), words(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.intersection(&b).count() as f64 / a.union(&b).count() as f64
}

/// The person wrote `text` about `project` at `now`: each of the lane's
/// changes to it in the day before is marked asked again (if alike) or not,
/// and undone or not (`undone` says so for a commit). Returns how many changed.
pub fn follow_up(home: &Path, squad: &str, project: &str, text: &str, now: u64, undone: impl Fn(&str) -> bool) -> usize {
    let mut records = read(home);
    let mut changed = 0;
    for r in records.iter_mut().filter(|r| r.squad == squad && r.project == project && r.lane == "quick" && r.ending == "deployed" && now.saturating_sub(r.at) <= FOLLOW_UP_SECS && r.at < now) {
        let again = alike(&r.ask, text) >= SAME_ASK;
        if again && r.reasked != Some(true) {
            r.reasked = Some(true);
            changed += 1;
        } else if r.reasked.is_none() {
            r.reasked = Some(false);
            changed += 1;
        }
        if let Some(c) = &r.commit
            && r.reverted != Some(true)
        {
            let gone = undone(c);
            if r.reverted != Some(gone) {
                r.reverted = Some(gone);
                changed += 1;
            }
        }
    }
    if changed > 0 {
        let _ = write_all(home, &records);
    }
    changed
}

/// Whether the change of `commit` is no longer on `repo`'s main: its lines
/// can't be taken back out of the checkout as it stands (reverted, or written over).
pub fn undone(repo: &Path, commit: &str) -> bool {
    use std::process::{Command, Stdio};
    let Ok(diff) = Command::new("git").arg("-C").arg(repo).args(["diff", &format!("{commit}^"), commit]).output() else { return false };
    if !diff.status.success() || diff.stdout.is_empty() {
        return false;
    }
    let Ok(mut child) = Command::new("git").arg("-C").arg(repo).args(["apply", "-R", "--check", "-"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return false };
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(&diff.stdout);
    }
    child.wait().map(|s| !s.success()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_like_request_within_a_day_marks_the_change_asked_again() {
        let home = std::env::temp_dir().join(format!("qe-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let mut r = Record { id: "a".into(), at: 1000, squad: "s".into(), project: "web".into(), lane: "quick".into(), ask: "Make the Book button orange".into(), ending: "deployed".into(), commit: Some("c1".into()), ..Default::default() };
        append(&home, &r).unwrap();
        r.id = "b".into();
        r.ending = "handed_off".into();
        append(&home, &r).unwrap();
        assert_eq!(follow_up(&home, "s", "web", "The Book button still isn't orange", 2000, |_| false), 2);
        let kept = read(&home);
        assert_eq!(kept[0].reasked, Some(true));
        assert_eq!(kept[0].reverted, Some(false));
        assert_eq!(kept[1].reasked, None, "only deployed changes are followed");
        // A day later nothing counts any more.
        assert_eq!(follow_up(&home, "s", "web", "Make the Book button orange", 1000 + FOLLOW_UP_SECS + 1, |_| true), 0);
        assert!(alike("change the heading text", "what time is it") < SAME_ASK);
        let _ = std::fs::remove_dir_all(&home);
    }
}
