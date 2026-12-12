//! Work nobody asked for waits for the person's yes (a squad on full autonomy:
//! a non-developer's team). On Golden Boot only a quarter of the AI spend went
//! to what the customer or the operator asked for; 38% went to a design setup
//! the designer opened by itself and the restyle that came of it.
//!
//! A ticket a member (or the PM) puts on the board that serves none of the
//! person's requests, comes of no work that does, and isn't cut from a plan is
//! self-started: it goes up as a proposal, and nothing starts it until it
//! serves a request of theirs — the PM links it
//! (`update_ticket` with `request`) once they said yes. A fix of something
//! broken (a `fix` at S1/S2) and a fix too small to matter go on as before;
//! so does equipe's own work (design QA, the daily review, a red main, the
//! platform's monitor), which never comes through here.
//!
//! The estimate is the team's own planning (it decides what is tiny and goes
//! on, and the PM weighs whether a proposal is worth the person's credit): the
//! person is never told it unless they ask what something costs (owner,
//! 2026-11-26: no estimated costs in chat).
//!
//! Suggest first (owner, 2026-12-08; docs/SUGGEST-FIRST.md): once the squad's
//! autonomy for its own work is set ([`Ask::initiative`], the cloud's work
//! dial), that level decides instead of `hands_off`: ask — everything the team
//! starts by itself waits as a proposal, but a broken finding or a tiny fix of
//! the person's own work (quality on what they asked); decide-and-tell — the
//! rule above; just-do — nothing waits. Unset, it is as it was.
//!
//! No runtime types here: the rules and the words.

use equipe_protocol::autonomy::Level;
use equipe_protocol::title::TicketLabel;

/// What a million tokens of a member's turns cost a customer, all in (input,
/// output, cache writes and reads at the strong tier, with the platform's
/// margin): read off Golden Boot's ledger, where the accounts ticket's 11M
/// tokens were charged $12.53. Only for the team's planning and for answering
/// "what does this cost?" — the platform's ledger has the exact amounts.
pub const USD_PER_MTOK: f64 = 1.1;

/// A self-started fix estimated under this goes on without a yes.
pub const TINY_USD: f64 = 0.20;

/// When nothing of the squad's has finished yet: what a typical ticket costs.
pub const TYPICAL_USD: f64 = 3.0;

/// Dollars for `tokens`.
pub fn usd(tokens: u64) -> f64 {
    tokens as f64 / 1_000_000.0 * USD_PER_MTOK
}

/// "$0.40", "$12": the amount in words, for the team (and the person only when they ask).
pub fn said(usd: f64) -> String {
    if usd < 10.0 { format!("${usd:.2}") } else { format!("${usd:.0}") }
}

/// What a new ticket is likely to cost: the median of what the squad's
/// finished tickets took (their tokens), else [`TYPICAL_USD`].
pub fn estimate(finished_tokens: &[u64]) -> f64 {
    let mut spent: Vec<u64> = finished_tokens.iter().copied().filter(|t| *t > 0).collect();
    if spent.is_empty() {
        return TYPICAL_USD;
    }
    spent.sort_unstable();
    usd(spent[spent.len() / 2])
}

/// What [`gated`] reads of a new ticket.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ask<'a> {
    /// The squad runs on its own for a non-developer (autonomy full).
    pub hands_off: bool,
    /// It serves one of the person's requests.
    pub serves_request: bool,
    /// It was made while working a ticket that serves one (its follow-up, a finding of it).
    pub of_requested_work: bool,
    /// It is cut from a plan the person approved.
    pub from_plan: bool,
    /// The person put it on the board themselves.
    pub by_person: bool,
    pub label: Option<TicketLabel>,
    /// `S1`…`S4`, when given.
    pub severity: Option<&'a str>,
    /// Its estimated cost.
    pub estimate: f64,
    /// The hosted squad builds directly (`crate::cost_levers::direct`): only a broken finding (S1/S2) made while
    /// working the person's request goes on by itself; any other finding or follow-up waits for their yes.
    pub direct: bool,
    /// The squad's level for its own new work ([`equipe_protocol::autonomy::Kind::Initiative`]),
    /// when it was set; `None` keeps the rule as it was. [`suggest_first_off`] turns it off everywhere.
    pub initiative: Option<Level>,
}

/// The kill switch: `EQUIPE_SUGGEST_FIRST=off` (or `0`, `false`, `no`) reads every squad's
/// level for its own work as unset, so the gate is as it was before suggest first.
pub const SUGGEST_FIRST_ENV: &str = "EQUIPE_SUGGEST_FIRST";

pub fn suggest_first_off(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no"))
}

/// Whether a new ticket waits for the person's yes.
pub fn gated(a: &Ask<'_>) -> bool {
    if a.serves_request || a.from_plan || a.by_person {
        return false;
    }
    match a.initiative {
        Some(Level::JustDo) => return false,
        Some(Level::Ask) => {
            // Only what keeps the person's own work sound goes on: a broken finding on it, or a fix of it too small to matter.
            let broken = matches!(a.severity.map(str::trim), Some("S1" | "S2"));
            let fix = a.label == Some(TicketLabel::Fix) || a.severity.is_some();
            return !(a.of_requested_work && (broken || (fix && a.estimate < TINY_USD)));
        }
        // Decide and tell: the rule below, whoever the squad is for.
        Some(Level::Tell) => {}
        None if !a.hands_off => return false,
        None => {}
    }
    // Made while working the person's request: its follow-ups and findings go on, but not a new feature of
    // its own (gogaegi, 2026-11-28: one line asked for a Korean booking page; its engineer opened "the page
    // in English too" from it and spent $7.17 of a first-version credit on it, never live).
    let broken = matches!(a.severity.map(str::trim), Some("S1" | "S2"));
    if a.direct {
        return !broken;
    }
    if a.of_requested_work && a.label != Some(TicketLabel::Feature) {
        return false;
    }
    let fix = a.label == Some(TicketLabel::Fix) || a.severity.is_some();
    !(fix && (broken || a.estimate < TINY_USD))
}

/// What the PM is told when it sets a proposal nobody asked for to todo and no
/// request of the person's is there for it to serve: it stays a proposal.
pub fn still_proposed(id: u32) -> String {
    format!(
        "T-{id} stays a proposal, not started: it serves none of the person's requests, so as todo nothing would ever start it. \
If the person asked for it, set it to todo again with `request` (their R-number) and it starts at once; if not, put it to them in \
one plain line. Never tell them it has started before it has."
    )
}

/// What its member is told.
pub fn reply(id: u32, usd: f64) -> String {
    format!(
        "Proposed T-{id}, not started: nobody asked for it, so it waits for the person's yes (about {} by similar work, for the \
team's planning only). The PM puts it to them in one plain line — what it would change for them, never a price — and it starts \
once it serves their request. Go on with what was asked meanwhile.",
        said(usd)
    )
}

/// What the PM is told.
pub fn pm_line(member: &str, id: u32, title: &str, usd: f64) -> String {
    format!(
        "{member} proposed T-{id} “{title}”, which nobody asked for: it doesn't start until the person says yes. Similar work \
cost about {} — that is for you to weigh whether it is worth their credit, never a line for them. If it is worth it, suggest it in \
one plain line by what it would change for them (\"The team suggests …\"), with no cost, price or credits — not even when they ask; \
when they say yes, `update_ticket` it with their `request` and it starts. Otherwise cancel it. Never start it, or another ticket \
doing the same, without their yes.",
        said(usd)
    )
}

/// The sentences of `text` that tell the PM or a member to put a cost in front
/// of the person ("say what it would cost", "with its expected cost", "about
/// $X"), with nothing in the sentence saying not to. Briefs, skills and notes
/// must have none: estimates are the team's planning (tests across the crate).
#[cfg(test)]
pub(crate) fn cost_talk(text: &str) -> Vec<String> {
    const SAY: [&str; 12] = ["tell", "say ", "says", "state", "quote", "mention", "suggest", "propose", "offer", "put it to", "puts it to", "ask them"];
    const COST: [&str; 12] = [
        "expected cost",
        "estimated cost",
        "its cost",
        "with the cost",
        "what it would cost",
        "would cost about",
        "what it costs",
        "what a round costs",
        "will cost",
        "about $",
        "cost about",
        "\"about $x\"",
    ];
    // What says not to, about the cost itself (a bare "never" elsewhere in the sentence doesn't count).
    const NOT: [&str; 14] = [
        "never a price",
        "never with a price",
        "no cost",
        "no price",
        "no \"about $x\"",
        "never quote",
        "never tell",
        "never a line for them",
        "unless they ask",
        "only when they ask",
        "planning only",
        "for the team; never",
        "without a price",
        "card",
    ];
    // Wrapped lines are one sentence: join them, then cut at the sentence's end.
    text.replace('\n', " ")
        .replace("! ", ". ")
        .replace("? ", ". ")
        .split(". ")
        .map(str::trim)
        .filter(|s| {
            let l = s.to_lowercase();
            SAY.iter().any(|w| l.contains(w)) && COST.iter().any(|w| l.contains(w)) && !NOT.iter().any(|w| l.contains(w))
        })
        .map(|s| s.chars().take(160).collect())
        .collect::<Vec<String>>()
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_squad_that_builds_directly_starts_only_broken_findings_by_itself() {
        let ask = |severity, label| Ask { hands_off: true, of_requested_work: true, label, severity, estimate: 0.1, direct: true, ..Ask::default() };
        assert!(!gated(&ask(Some("S1"), Some(TicketLabel::Fix))), "a broken finding goes on");
        assert!(!gated(&ask(Some("S2"), None)));
        assert!(gated(&ask(Some("S3"), Some(TicketLabel::Fix))), "polish waits for a yes");
        assert!(gated(&ask(None, Some(TicketLabel::Fix))), "a follow-up with no severity waits");
        assert!(gated(&ask(None, Some(TicketLabel::Feature))));
        assert!(!gated(&Ask { serves_request: true, ..ask(None, Some(TicketLabel::Feature)) }), "what serves the request goes on");
        assert!(!gated(&Ask { direct: false, ..ask(None, Some(TicketLabel::Fix)) }), "as before off direct building");
    }
    use super::*;

    #[test]
    fn work_nobody_asked_for_waits_unless_it_fixes_something_broken_or_tiny() {
        let base = Ask { hands_off: true, estimate: 3.0, ..Ask::default() };
        // Golden Boot, 11-23 to 11-24: the designer's own design setup and the restyle.
        assert!(gated(&Ask { label: Some(TicketLabel::Design), ..base }), "design setup nobody asked for");
        assert!(gated(&base), "an \"improvement\"");
        // What was asked, or comes of it, or is cut from an approved plan, or the person filed, goes on.
        for ok in [Ask { serves_request: true, ..base }, Ask { of_requested_work: true, ..base }, Ask { from_plan: true, ..base }, Ask { by_person: true, ..base }] {
            assert!(!gated(&ok), "{ok:?}");
        }
        // Something broken, or a fix too small to matter, goes on.
        assert!(!gated(&Ask { label: Some(TicketLabel::Fix), severity: Some("S2"), ..base }));
        assert!(!gated(&Ask { label: Some(TicketLabel::Fix), estimate: 0.12, ..base }));
        assert!(gated(&Ask { label: Some(TicketLabel::Fix), severity: Some("S3"), ..base }), "polish nobody asked for, at full price");
        // A developer's own squad runs as before.
        assert!(!gated(&Ask { hands_off: false, ..base }));
    }

    #[test]
    fn a_new_feature_made_while_working_a_request_still_waits_for_a_yes() {
        let english = Ask { hands_off: true, of_requested_work: true, label: Some(TicketLabel::Feature), estimate: 3.0, ..Ask::default() };
        assert!(gated(&english), "the page in English too, nobody asked for it");
        // Its follow-ups and fixes go on as before.
        assert!(!gated(&Ask { label: Some(TicketLabel::Fix), ..english }));
        assert!(!gated(&Ask { label: None, ..english }));
        // The person asked for it: it goes on.
        assert!(!gated(&Ask { serves_request: true, ..english }));
    }

    #[test]
    fn suggest_first_the_squads_level_for_its_own_work_decides_once_set() {
        let own = Ask { estimate: 3.0, ..Ask::default() };
        let at = |level| Ask { initiative: Some(level), ..own };
        // Ask ("Suggest only"): everything the team thinks of waits, on any squad, tiny fixes included.
        assert!(gated(&at(Level::Ask)));
        assert!(gated(&Ask { label: Some(TicketLabel::Fix), estimate: 0.05, ..at(Level::Ask) }), "a tiny fix nobody asked for waits too");
        assert!(gated(&Ask { label: Some(TicketLabel::Fix), severity: Some("S1"), ..at(Level::Ask) }), "broken, but not the person's work: a suggestion");
        assert!(gated(&Ask { of_requested_work: true, label: Some(TicketLabel::Feature), ..at(Level::Ask) }), "a new feature off their request waits");
        assert!(gated(&Ask { of_requested_work: true, severity: Some("S3"), ..at(Level::Ask) }), "polish of their work waits");
        // Quality of what they asked for goes on: a broken finding on it, or a tiny fix of it.
        assert!(!gated(&Ask { of_requested_work: true, severity: Some("S2"), ..at(Level::Ask) }));
        assert!(!gated(&Ask { of_requested_work: true, label: Some(TicketLabel::Fix), estimate: 0.1, ..at(Level::Ask) }));
        // What they asked, planned or filed goes on at every level.
        for ok in [Ask { serves_request: true, ..at(Level::Ask) }, Ask { from_plan: true, ..at(Level::Ask) }, Ask { by_person: true, ..at(Level::Ask) }] {
            assert!(!gated(&ok), "{ok:?}");
        }
        // Decide and tell: the hosted rule, even on a squad that isn't hands-off.
        assert!(gated(&at(Level::Tell)));
        assert!(!gated(&Ask { label: Some(TicketLabel::Fix), estimate: 0.1, ..at(Level::Tell) }), "a tiny fix goes on");
        assert!(!gated(&Ask { of_requested_work: true, ..at(Level::Tell) }));
        // Just do ("Run on its own"): nothing waits.
        assert!(!gated(&Ask { hands_off: true, ..at(Level::JustDo) }));
        // Unset: exactly as before.
        assert!(!gated(&own));
        assert!(gated(&Ask { hands_off: true, ..own }));
    }

    #[test]
    fn the_kill_switch_reads_off_in_its_usual_words() {
        for v in ["off", "OFF", "0", "false", " no "] {
            assert!(suggest_first_off(Some(v)), "{v}");
        }
        for v in [None, Some(""), Some("on"), Some("1")] {
            assert!(!suggest_first_off(v), "{v:?}");
        }
    }

    #[test]
    fn the_estimate_is_the_median_of_finished_work_in_plain_dollars() {
        assert_eq!(estimate(&[]), TYPICAL_USD);
        assert!((estimate(&[1_000_000, 3_000_000, 0, 11_000_000]) - 3.3).abs() < 1e-9);
        assert_eq!(said(0.4), "$0.40");
        assert_eq!(said(12.53), "$13");
        assert!(reply(28, 18.6).contains("about $19") && pm_line("designer", 28, "Restyle", 18.6).contains("Never start it"));
    }

    #[test]
    fn the_estimate_is_the_teams_and_never_a_line_for_the_person() {
        // Owner, 2026-11-26, after a PM reply ended "예상 비용은 약 $1.50~$3.50예요": "예상 비용 보여주지 말자".
        let (member, pm) = (reply(28, 1.5), pm_line("designer", 28, "Logo refresh", 1.5));
        assert!(member.contains("for the team's planning only") && member.contains("never a price"), "{member}");
        assert!(pm.contains("never a line for them") && pm.contains("no cost, price or credits — not even when they ask"), "{pm}");
        assert_eq!(cost_talk(&member), Vec::<String>::new());
        assert_eq!(cost_talk(&pm), Vec::<String>::new());
        // The words this module gave before tell the PM to say the cost: the check catches them.
        assert!(!cost_talk("The PM puts it to them in one plain line — what it would change for them and what it would cost — and it starts.").is_empty());
        assert!(!cost_talk("If it is worth it, ask them in one plain line what it would change and that it would cost about $1.50; when they say yes, go.").is_empty());
    }
}
