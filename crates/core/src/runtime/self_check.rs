//! equipe's deterministic checks before a hand-in is taken, in the
//! builder's own turn.
//!
//! Before this, a screen-changing hand-in was taken first and checked after:
//! its design precheck ran once the turn had ended, and a new S1/S2 finding
//! refused it back to its engineer, who then started a fresh conversation to
//! fix a list it could have fixed in the one it had (2026-12-03: a paying
//! team's ticket bounced four times on the precheck, a review and design QA,
//! one at a time, each a full engineer rerun).
//!
//! Now `submit_for_review` checks first. Once the call's own checks pass
//! (pictures, screen checks, the platform's `qa_check` on deployed work —
//! all of whose problems come back in one answer), equipe runs the same
//! design precheck on the worktree as it stands, off the loop, and holds the
//! call's answer until it ends:
//!
//! - a new S1/S2 finding answers the call with every finding at once, and
//!   nothing is handed in: the engineer fixes the whole list in the same
//!   conversation and hands in again;
//! - otherwise the hand-in goes on as before, and the precheck that follows
//!   it reuses this run's report when the committed tree is the one checked
//!   (`HEAD^{tree}` against the tree `git add -A` would commit), so nothing
//!   renders twice.
//!
//! No check is dropped: the precheck after the hand-in still runs (or reuses
//! an identical run), and still refuses what it finds. A waiver
//! (`waive_findings`), work left undone (`left`), a designer's own work, an
//! approved prototype and a flow slice go the old way, as do squads without
//! the risk-based design QA or a designer. After [`IN_TURN_TRIES`] refusals in
//! a row the hand-in is taken, and the precheck after it decides, as before.

use std::process::Command;
use std::time::Duration;

use super::*;
use crate::design::precheck;
use crate::design_qa::{GateMode, Mode};

/// How many times one ticket's hand-in may be refused in its turn by its own
/// precheck before it is taken and checked after, as before.
pub(super) const IN_TURN_TRIES: u32 = 3;

/// A hand-in whose design precheck runs before it is taken.
pub(super) struct Plan {
    squad: String,
    ticket: TicketId,
    worktree: PathBuf,
    project: PathBuf,
}

/// A precheck run before a hand-in that passed, kept for the precheck after
/// it: the tree it checked and where its report is.
#[derive(Debug, Clone)]
pub(super) struct Kept {
    pub tree: String,
    pub dir: PathBuf,
}

/// Where the precheck before ticket `ticket`'s hand-in keeps its report:
/// beside the one after it, in no repository.
pub(super) fn dir(home: &Path, squad: &str, ticket: TicketId) -> PathBuf {
    super::design_qa::precheck_dir(home, squad, ticket).with_file_name(format!("T-{ticket}-before"))
}

/// The tree `git add -A` would commit in `worktree` now — what the hand-in's
/// commit will hold if nothing changes — read through a copy of its index, so
/// the worktree's own index is never touched. `None` when git can't say.
pub(super) fn tree_to_commit(worktree: &Path) -> Option<String> {
    let git = |args: &[&str], index: Option<&Path>| -> Option<String> {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(worktree).args(args);
        if let Some(index) = index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        let out = cmd.output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let index = git(&["rev-parse", "--path-format=absolute", "--git-path", "index"], None)?;
    let copy = std::env::temp_dir().join(format!("equipe-tree-{}-{}", std::process::id(), equipe_protocol::new_session_id()));
    std::fs::copy(&index, &copy).ok()?;
    let tree = git(&["add", "-A"], Some(&copy)).or_else(|| git(&["add", "-A", "--sparse"], Some(&copy))).and_then(|_| git(&["write-tree"], Some(&copy)));
    let _ = std::fs::remove_file(&copy);
    tree.filter(|t| !t.is_empty())
}

/// The tree `worktree`'s last commit holds.
pub(super) fn committed_tree(worktree: &Path) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(worktree).args(["rev-parse", "HEAD^{tree}"]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned()).filter(|t| !t.is_empty())
}

/// What the engineer is told when its own precheck refuses the hand-in: every
/// new S1/S2 finding at once, measured. The same words the refusal after a
/// hand-in uses.
pub(super) fn refusal(report: &precheck::Report, report_line: &str) -> String {
    let blockers = report.new_blockers();
    let listed = blockers.iter().take(12).map(|f| format!("- {} on {} [{}]: {} {}", f.rule, f.key, f.conditions.join(", "), f.selector, f.evidence)).collect::<Vec<_>>().join("\n");
    let more = blockers.len().saturating_sub(12);
    let more = if more > 0 { format!("\n…and {more} more in the report.") } else { String::new() };
    format!(
        "Not handed in yet: equipe's design precheck ran on your worktree before taking it and found {} new S1/S2 finding(s) this change \
brought — all of them below, at once:\n{listed}{more}\nEach is measured: its px and the computed styles that decide its box. Fix them all \
in one pass, build once, and measure again with `equipe design layout-check --url <your preview>` — every width and text size in one \
run — then hand in again; the precheck runs again then. If one isn't a real problem for the person (a decorative label, a deliberate \
truncation with the whole text available), hand in again with `waive_findings` saying why — a designer then judges it.\n{report_line}",
        blockers.len()
    )
}

impl Runtime {
    /// Whether `call`, a `submit_for_review`, has its design precheck run
    /// before it is taken, and on what: only once the call's own checks pass,
    /// so the precheck never runs ahead of an answer that needs no rendering.
    pub(super) fn self_check_plan(&mut self, call: &ToolCall) -> Option<Plan> {
        if call.name != board::SUBMIT_FOR_REVIEW {
            return None;
        }
        let id = self.caller_id(call)?;
        if self.self_check_through.remove(&id) {
            return None;
        }
        let squad = call.squad.clone();
        let args = &call.arguments;
        // What goes the old way: a waiver, work left, no screens said changed.
        let said = |key: &str| board::arg_str(args, key).map(str::trim).is_some_and(|w| !w.is_empty());
        if said("waive_findings") || said("left") || board::arg_bool(args, "changes_screens") != Some(true) {
            return None;
        }
        let session = self.sessions.get(&id)?;
        let role = session.member.as_ref().map(|m| m.role.clone())?;
        let work = session.work.as_ref()?;
        if work.kind != TicketKind::Code || role == super::design_qa::DESIGNER || !roles::builds(&role) {
            return None;
        }
        let worktree = work.sandbox.as_ref()?.path.clone();
        let ticket_id = work.ticket;
        self.config.equipe_binary.as_ref()?;
        if !self.has_designer(&squad) {
            return None;
        }
        let journal = self.journal(&squad)?;
        if journal.design_qa_gate() == GateMode::Off || journal.design_qa_settings().mode != Mode::RiskBatch {
            return None;
        }
        let ticket = self.find_ticket(&squad, ticket_id)?;
        let project = ticket.project.clone()?;
        // A prototype the person picked, or a flow slice: its own gate decides after the hand-in.
        if ticket.flow.as_ref().is_some_and(|f| f.slice) || self.approved_prototype(&squad, ticket_id).is_some() {
            return None;
        }
        if self.self_check_tries.get(&(squad.clone(), ticket_id)).copied().unwrap_or(0) >= IN_TURN_TRIES {
            return None;
        }
        if !worktree.exists() || !project.exists() {
            return None;
        }
        // The call's own checks first: what they refuse is answered at once, all of it.
        if self.hand_in_refusals(&squad, id, args).is_some() {
            return None;
        }
        Some(Plan { squad, ticket: ticket_id, worktree, project })
    }

    /// The design precheck before `call`'s hand-in, off the loop; its answer
    /// waits for it ([`Internal::SelfChecked`]).
    pub(super) fn start_self_check(&mut self, call: ToolCall, reply: oneshot::Sender<ToolResult>, plan: Plan) {
        let Some(bin) = self.config.equipe_binary.clone() else {
            let _ = reply.send(ToolResult::error("equipe couldn't run its precheck; hand in again."));
            return;
        };
        let Plan { squad, ticket, worktree, project } = plan;
        let dir = dir(&self.config.home, &squad, ticket);
        let (internal, busy) = (self.internal.clone(), self.machine.busy.clone());
        crate::daemon_log!("equipe: {squad}: T-{ticket}: prechecking its screens before taking the hand-in");
        if let Some(journal) = self.journal(&squad) {
            let _ = journal.ticket_event(ticket, "equipe", "checking", "equipe prechecks the changed screens before taking the hand-in");
        }
        tokio::spawn(async move {
            super::machine::wait_for_calm(&busy, Duration::from_secs(5 * 60)).await;
            let started = std::time::Instant::now();
            let at = worktree.clone();
            let tree = tokio::task::spawn_blocking(move || tree_to_commit(&at)).await.ok().flatten();
            let result = super::design_qa::run_precheck(&bin, &worktree, &project, &dir, ticket).await;
            let _ = internal.send(Internal::SelfChecked(Box::new(SelfChecked { squad, ticket, call, reply, tree, result, secs: started.elapsed().as_secs() })));
        });
    }

    /// The precheck before a hand-in ended: refused with every finding at
    /// once, or the hand-in taken as it was asked.
    pub(super) async fn on_self_checked(&mut self, done: SelfChecked) {
        let SelfChecked { squad, ticket, call, reply, tree, result, secs } = done;
        let dir = dir(&self.config.home, &squad, ticket);
        let report = result.as_ref().ok().and_then(|()| precheck::read(&dir));
        let refused = report.as_ref().filter(|r| !r.new_blockers().is_empty());
        let still_on_it = self.caller_id(&call).and_then(|id| self.sessions.get(&id)).and_then(|s| s.work.as_ref()).is_some_and(|w| w.ticket == ticket);
        if let (Some(r), true) = (refused, still_on_it) {
            let key = (squad.clone(), ticket);
            *self.self_check_tries.entry(key).or_insert(0) += 1;
            let report_line = format!("Report: {}", dir.join(precheck::REPORT_MD).display());
            let text = refusal(r, &report_line);
            let _ = precheck::write(&dir, r, &r.summary("Refused before the hand-in by equipe's self-check."));
            crate::daemon_log!("equipe: {squad}: T-{ticket}: its precheck before the hand-in found {} new S1/S2 finding(s) ({secs}s): answered in its turn", r.new_blockers().len());
            self.self_check_failed(&squad, ticket);
            let _ = reply.send(ToolResult::error(text));
            return;
        }
        match (&report, &result) {
            (Some(_), _) => crate::daemon_log!("equipe: {squad}: T-{ticket}: its precheck before the hand-in found nothing new ({secs}s): taken"),
            (None, Err(why)) => crate::daemon_log!("equipe: {squad}: T-{ticket}: its precheck before the hand-in couldn't run ({why}): taken, checked after as before"),
            (None, Ok(())) => crate::daemon_log!("equipe: {squad}: T-{ticket}: its precheck before the hand-in wrote no report: taken, checked after as before"),
        }
        self.self_check_tries.remove(&(squad.clone(), ticket));
        // A whole report of the tree it checked is reused by the precheck after the hand-in.
        if let (Some(_), Some(tree)) = (&report, tree) {
            self.self_checked.insert((squad.clone(), ticket), Kept { tree, dir });
        }
        if let Some(id) = self.caller_id(&call) {
            self.self_check_through.insert(id);
        }
        Box::pin(self.tool(call, reply)).await;
    }

    /// Everything `submit_for_review`'s own checks would refuse in `args`,
    /// said at once; `None` when they all pass. Changes nothing.
    pub(super) fn hand_in_refusals(&mut self, squad: &str, id: SessionId, args: &Value) -> Option<String> {
        let mut problems = Vec::new();
        let (cwd, roots) = self.picture_places(squad, id);
        let shown = match crate::visuals::resolve_all(&board::arg_strs(args, "images"), &cwd, &roots, crate::visuals::HAND_IN) {
            Ok(shown) => shown.len(),
            Err(e) => {
                problems.push(super::design_qa::pictures_refused(board::SUBMIT_FOR_REVIEW, args, &cwd, &roots, &e));
                0
            }
        };
        let builder = self.sessions.get(&id).and_then(|s| s.member.as_ref()).is_some_and(|m| roles::builds(&m.role));
        if builder
            && self.on_platform(squad)
            && let Some(work) = self.sessions.get(&id).and_then(|s| s.work.as_ref())
            && work.kind == TicketKind::Code
            && let Some(why) = crate::review_gate::hand_in_refused(work.deployed, work.qa.as_ref())
        {
            problems.push(why);
        }
        // A count it claims ("five drafts") against what it shows: pictures named or changed on its branch.
        if let Some(summary) = board::arg_str(args, "summary")
            && let Some((claimed, noun)) = crate::visuals::claimed_count(summary)
            && let Some(ticket) = self.sessions.get(&id).and_then(|s| s.work.as_ref()).map(|w| w.ticket)
            && !self.count_checked.contains(&(squad.to_owned(), ticket))
        {
            let changed: Vec<String> = self
                .sessions
                .get(&id)
                .and_then(|s| s.work.as_ref())
                .and_then(|w| w.sandbox.as_ref())
                .map(|sb| sb.changed_files().unwrap_or_default().into_iter().filter(|f| crate::visuals::is_image_name(f)).collect())
                .unwrap_or_default();
            let named = board::arg_strs(args, "images");
            let pictures: Vec<String> = named.iter().cloned().chain(changed).collect();
            let seen = crate::visuals::shown_count(&pictures, summary);
            if seen < claimed {
                problems.push(format!("your summary says {claimed} {noun}, but the hand-in shows {seen}: make the rest, or say how many there really are."));
            }
        }
        if let Err(why) = self.screens_handed_in(squad, id, args, shown) {
            problems.push(why);
        }
        match problems.len() {
            0 => None,
            1 => problems.pop(),
            n => Some(format!("Not handed in: {n} things to fix first, all of them here:\n{}", problems.iter().enumerate().map(|(i, p)| format!("{}. {p}", i + 1)).collect::<Vec<_>>().join("\n"))),
        }
    }
}

/// The precheck before a hand-in, `kept`, moved to `to` as the precheck
/// after it when the commit in `worktree` holds the very tree it checked.
/// `true` when it was; else the precheck after the hand-in renders again.
pub(super) fn reuse(kept: &Kept, worktree: &Path, to: &Path) -> bool {
    if committed_tree(worktree).as_deref() != Some(kept.tree.as_str()) {
        return false;
    }
    super::design_qa::move_precheck(&kept.dir, to);
    precheck::read(to).is_some()
}

/// A precheck before a hand-in, ended: what [`Runtime::on_self_checked`] needs.
pub(super) struct SelfChecked {
    pub squad: String,
    pub ticket: TicketId,
    pub call: ToolCall,
    pub reply: oneshot::Sender<ToolResult>,
    pub tree: Option<String>,
    pub result: Result<(), String>,
    pub secs: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn the_tree_checked_before_a_hand_in_is_the_tree_its_commit_holds() {
        let dir = std::env::temp_dir().join(format!("equipe-selfcheck-{}", equipe_protocol::new_session_id()));
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "one").unwrap();
        std::fs::write(dir.join(".gitignore"), "node_modules/\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "one"]);
        // Changed, a file added, an ignored one: what `git add -A` would commit.
        std::fs::write(dir.join("a.txt"), "two").unwrap();
        std::fs::write(dir.join("b.txt"), "new").unwrap();
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(dir.join("node_modules/x.js"), "ignored").unwrap();
        let before = tree_to_commit(&dir).unwrap();
        assert_eq!(git(&dir, &["status", "--porcelain"]).lines().count(), 2, "its own index untouched: {}", git(&dir, &["status", "--porcelain"]));
        assert_ne!(Some(before.clone()), committed_tree(&dir), "not committed yet");
        git(&dir, &["add", "-A"]);
        git(&dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "two"]);
        assert_eq!(committed_tree(&dir), Some(before.clone()), "the commit holds the tree that was checked");
        // A change after the check is a different tree: checked again.
        std::fs::write(dir.join("a.txt"), "three").unwrap();
        assert_ne!(tree_to_commit(&dir), Some(before));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
