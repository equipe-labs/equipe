//! Read-only helpers: the checks a change gets before it lands, run in its builder's own lanes instead of by
//! separate QA and security members (one writing agent, [`crate::cost_levers::Lever::OneWriter`], off by default).
//!
//! What stays exactly as it is with the members' reviews ([`crate::review_gate`], `runtime::review_gate`):
//!
//! - **Who decides that a review is needed**: equipe's code, never the builder — the review rules, the platform's
//!   review judgment and the cheap builder's floor ([`crate::review_gate::lean`], [`crate::review_gate::cheap_floor`]).
//! - **A fresh context**: each check is a run of its own on a review ticket of its own, in a new conversation that
//!   never saw the change being built; a second round is a new ticket and a new conversation again.
//! - **The evidence rule**: the helper finishes with the same `review_verdict`, read by the same
//!   [`crate::review_gate::read`]; landing waits until every check of the change's round is on record.
//! - **The rounds**: at most [`crate::review_gate::ROUNDS`].
//!
//! What is different: no member is needed or used for it (a squad with no QA or security member gets its checks
//! too), the run carries a short charter made from those roles' review duties ([`charter`]) rather than a
//! member's whole charter with its name and teammates, and Claude Code's writing tools are left out of it
//! ([`NO_WRITE_TOOLS`]): it reads, runs the project's checks and the app in its own copy, and answers.
//!
//! A helper is a run of its own rather than a subagent inside the builder's conversation (Claude Code's `--agents`)
//! on purpose. Its restrictions are the launch's own flags (`--disallowedTools`, the MCP servers it is given),
//! applied again on every launch, resumed or not; whether a custom agent's definition given with `--agents` still
//! holds in a resumed conversation is not something Claude Code's documentation says, and the builder's lanes are
//! resumed all the time. And the verdict comes from the helper's own tool call, never through the builder's words.

use equipe_protocol::Ticket;
use equipe_protocol::title::TicketLabel;

use crate::review_gate::Reviewer;

/// Claude Code's tools that change files: never in a helper's run.
pub const NO_WRITE_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// The label a helper's review ticket carries: a check. A member's review ticket carries none.
pub const LABEL: TicketLabel = TicketLabel::Check;

/// Whether a change's reviews start as helpers now: the switch is on for this team (read when the reviews start,
/// so a review asked while it is off goes to the members, and a helper's review already made finishes as one).
pub fn wanted() -> bool {
    crate::cost_levers::Lever::OneWriter.on()
}

/// Whether review ticket `ticket`, an independent review by `reviewer`, is a helper's: labelled a check and held by
/// a member by name, not owned by the reviewing role as a member's review is.
pub fn is_helper_review(ticket: &Ticket, reviewer: Reviewer) -> bool {
    helper_held(ticket.label, ticket.owner.as_deref(), reviewer)
}

/// [`is_helper_review`] from the ticket's label and owner.
pub fn helper_held(label: Option<TicketLabel>, owner: Option<&str>, reviewer: Reviewer) -> bool {
    label == Some(LABEL) && owner.is_some_and(|o| o != reviewer.role())
}

/// The ledger's code for a helper ([`crate::cost_levers::helper_header`]).
pub fn code(reviewer: Reviewer) -> &'static str {
    reviewer.code()
}

/// What a helper checks, in the words of its role's review duties (`roles.rs`), without the team around it: no
/// name, no teammates, no PM.
fn duties(reviewer: Reviewer) -> &'static str {
    match reviewer {
        Reviewer::Security => SECURITY,
        Reviewer::Qa => QA,
    }
}

const SECURITY: &str = "You check a change's server and data code before it lands, from scratch: you read its diff and the \
code around it, not the builder's account of it, and check what a non-developer's product most often gets wrong — every \
write validated on the server (lengths, formats, ranges, dates that may not be in the past), writes rate-limited, sign-in \
and ownership checked on each request that needs them, no data one visitor can read or change of another's, secrets only in \
the server's environment, errors that leak nothing. Run the static checks the project has (its linters and type check) and a \
security scan where one is installed (`semgrep --config auto`, `npm audit --omit=dev`), and read their findings rather than \
paste them. When you have a `security-review` skill, follow it. Never show, copy or keep a secret's value anywhere: name \
where it is and its first four characters at most, and say it must be rotated. You check only what this product owns: never \
scan, probe or attack another host or service, and never use a hole beyond showing it is there, locally, on your copy.";

const QA: &str = "You test a change before it lands, skeptically. You start from what the work must do — its acceptance \
criteria and test-plan cases, agreed before it was built — and drive the real app the way a person would: in a browser on \
its preview or a build run from your copy, clicking through each flow, submitting the forms with good, empty, too long and \
wrong input (a date in the past where it must be future, a number out of range), at phone and desktop width. Each criterion \
is pass or fail with what you saw, and a picture of it; one you couldn't run is said so, never passed. A page showing a \
person, quote or review nobody gave fails. A screen that renders but whose button does nothing fails, and a claim in the \
hand-in you didn't see yourself counts for nothing. Where you have the platform's `qa_check`, run it and carry its result: a \
failed check is a failure; where you have `qa_flow`, run each flow as one scripted run with it rather than a browser call per \
click. Accessibility checks use the browser's accessibility tree or axe, never this machine's own accessibility settings.";

/// The charter of a helper's run: the same text for every team and every run of the kind (no name, no path, no
/// time), so it is read from the cache. `language`: the person's, for the one plain line a person may read.
pub fn charter(reviewer: Reviewer, language: Option<&str>) -> String {
    let language = language.map(|l| format!(" Anything meant for the person is in {l}.")).unwrap_or_default();
    format!(
        "You are a read-only check that equipe runs on a change before it lands, in a fresh context: you never saw it being \
built, and you never change it.{language}\n\n{}\n\nYou have no tools that edit files, and you change nothing in the product's \
own folder: build, test and run it only in the copy your ticket names, and keep your notes and pictures in your own folder. \
Never publish, deploy, push, commit or touch the product's secrets, and never message anyone.\n\nFinish with `review_verdict`, \
short: `pass` with what you ran, or `changes` with only real defects against what the work must do — at most 15 lines, the \
worst first, each with the file and line or the screen, why it matters and the fix in one sentence; no style preferences, \
nothing you did not see yourself. The builder fixes what you send back.",
        duties(reviewer)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_helpers_review_is_told_from_a_members_by_its_label_and_owner() {
        assert!(helper_held(Some(LABEL), Some("engineer"), Reviewer::Security));
        assert!(helper_held(Some(LABEL), Some("engineer-2"), Reviewer::Qa));
        assert!(!helper_held(None, Some("security"), Reviewer::Security), "a member's review, as it always was");
        assert!(!helper_held(Some(LABEL), Some("qa"), Reviewer::Qa), "owned by the reviewing role: a member's");
        assert!(!helper_held(None, Some("engineer"), Reviewer::Qa), "no label: never a helper's");
        assert!(!helper_held(Some(LABEL), None, Reviewer::Qa), "no owner: never a helper's");
    }

    #[test]
    fn a_helpers_charter_names_nobody_and_keeps_the_verdict_and_its_evidence() {
        for reviewer in Reviewer::ALL {
            let text = charter(reviewer, Some("German"));
            assert!(text.contains("review_verdict") && text.contains("at most 15 lines"), "{text}");
            assert!(text.contains("in German"));
            assert!(!text.contains("PM") && !text.contains("teammate") && !text.contains("{"), "{text}");
            assert_eq!(text, charter(reviewer, Some("German")), "the same every time: read from the cache");
        }
        assert!(charter(Reviewer::Security, None).contains("semgrep"));
        assert!(charter(Reviewer::Qa, None).contains("qa_check"));
    }

    #[test]
    fn a_helper_never_has_a_tool_that_edits() {
        for tool in ["Edit", "Write", "MultiEdit", "NotebookEdit"] {
            assert!(NO_WRITE_TOOLS.contains(&tool));
        }
    }
}
