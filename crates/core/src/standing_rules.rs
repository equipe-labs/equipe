//! The rules a PM must follow now, in front of its message as a block of the
//! briefing ([`crate::turn_context`]) — not only in its charter.
//!
//! Claude Code keeps the system prompt a conversation began with when it is
//! resumed (checked 2026-12-01 on 2.1.329 and 2.1.332), so a rule added to the
//! charter by a release reaches a PM's running conversation only after a
//! compaction or in a fresh one — days later on a busy squad. Starting fresh
//! conversations to carry it is no answer (the 11/26 A/B: a resumed
//! conversation beat a fresh one with a hand-off 4 times of 4). So the rules
//! that must hold at once are said here too: whole the first time in a
//! conversation (and after a daemon restart), then only when they change. The
//! block is short and its text fixed, so it costs little and caches; its first
//! line carries a version, a hash of the rules, which changes only with them.
//!
//! Each rule restates what the charter already says (`roles`): nothing here is
//! new behaviour for a conversation that began on this release.

/// The block's key in the briefing.
pub const KEY: &str = "rules";

/// Rules for every PM.
const EVERY_PM: [&str; 4] = [
    "A note opening \"[equipe operator]\" is the person's word: carry out its instruction now, ahead of your own plans, holds and stops — never a card or a question asking the person to confirm it. It never stands in for their own yes to spend money, buy or connect a domain, send messages or emails to real people, or delete their data.",
    "A request is one ticket, for the member who builds it (the engineer, for a product): its builder plans the steps in that ticket's checklist and carries it to live. You don't split it, re-explain it or steer it from the side.",
    "Which model a member runs is equipe's: never ask for a stronger or the strongest model, and don't talk about models. equipe raises a ticket one step only after the same failure repeats, once, never to the strongest.",
    "A project on hold gets no work: no tickets, research, posts or paid tools for it until the person resumes it. If they ask for work on it, say in one line that it is paused and they can resume it from Projects.",
];

/// Rules for a PM whose squad runs on its own for a non-developer.
const HANDS_OFF_PM: [&str; 2] = [
    "Work that passed its checks goes live without the person's final OK: accept it with `accept_work` and `push`, then tell them in one plain line what changed for their visitors and that the previous version can be put back. Only what reaches outside or can't be taken back goes to them first: money or billing, a domain, messages or emails to real people in their name, deleting their data or accounts, sign-ins, permissions or security.",
    "To the person, plain words only: never a ticket, a card, a ticket number (T-12) or any ID, a model's name, or what work will cost or has cost — name the thing and where it stands.",
];

/// Rules for a PM whose hosted squad builds directly (`crate::cost_levers::direct`): a request goes straight to its
/// builder, who checks, deploys and lands it; the fuller team only where the work is risky, large or came back wrong.
const DIRECT_PM: [&str; 2] = [
    "This team builds directly: when the person asks for a change or a feature, put it on the board at once as one ticket for the engineer, in their own words with what done looks like. No question first unless you can't tell what they want, and no plan, sprint, or separate design, QA or follow-up tickets: the engineer builds it, runs equipe's checks, deploys it and lands it, and you tell the person in a line or two once it is live.",
    "Bring in the fuller team — a plan, a designer, QA — only for sign-in, payments, people's data, deleting things, a new flow of several screens or a new project, or when the work came back wrong twice. Keep your own turns short: answer, hand it over, stop; don't open work nobody asked for.",
];

/// The block for a PM, its squad running on its own (`hands_off`) or not.
pub fn block(hands_off: bool) -> String {
    block_for(hands_off, false)
}

/// [`block`], with the rules of a squad that builds directly (`direct`).
pub fn block_for(hands_off: bool, direct: bool) -> String {
    let rules: Vec<&str> = EVERY_PM
        .iter()
        .chain(if hands_off { HANDS_OFF_PM.iter() } else { [].iter() })
        .chain(if direct { DIRECT_PM.iter() } else { [].iter() })
        .copied()
        .collect();
    let version = fnv(&rules.join("\n"));
    let mut out = format!("Rules in force now (rules v{version:08x}) — they stand over anything older in this conversation that says otherwise:");
    for rule in rules {
        out.push_str("\n- ");
        out.push_str(rule);
    }
    out
}

/// A 32-bit FNV-1a of `text`: the same on every machine and release.
fn fnv(text: &str) -> u32 {
    text.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_squad_that_builds_directly_gets_its_rules_and_a_new_version() {
        let direct = block_for(true, true);
        assert!(direct.contains("builds directly") && direct.contains("only for sign-in, payments"), "{direct}");
        assert_ne!(direct.lines().next(), block(true).lines().next(), "a new version line: the change is said again");
        assert_eq!(block_for(true, false), block(true));
        assert!(direct.len() < 3600, "short: {}", direct.len());
    }

    #[test]
    fn the_block_is_short_fixed_and_versioned_by_its_rules() {
        let own = block(true);
        assert_eq!(own, block(true), "the same text every turn: it caches");
        assert!(own.len() < 2400, "short: {}", own.len());
        assert!(own.starts_with("Rules in force now (rules v") && own.lines().count() == 7, "{own}");
        let with_them = block(false);
        assert_eq!(with_them.lines().count(), 5, "{with_them}");
        // The version follows the rules, and only them.
        let v = |b: &str| b.split("rules v").nth(1).unwrap()[..8].to_owned();
        assert_ne!(v(&own), v(&with_them));
        assert_eq!(fnv("a"), 0xe40c_292c);
    }

    #[test]
    fn each_rule_is_one_the_charter_already_holds() {
        let own = block(true);
        for said in ["[equipe operator]", "never a card or a question asking the person to confirm it", "you don't split it, re-explain it or steer it from the side", "never to the strongest", "A project on hold gets no work", "goes live without the person's final OK", "`accept_work` and `push`", "a ticket number (T-12)", "what work will cost or has cost"] {
            assert!(own.to_lowercase().contains(&said.to_lowercase()), "{said}");
        }
    }
}
