//! The quick-edit lane: a small visible change the person asks for (a line of
//! copy, a colour, an image, some spacing, a small section) made by one builder
//! on a loop of equipe's own, with no PM turn, no ticket and no reviewer, then
//! checked by code and deployed at once.
//!
//! Why it exists: on hosted teams a copy or colour change cost about $0.53 of
//! model time through the PM, a ticket and a Claude Code lane (2026-12-03
//! reports), against Lovable's $0.13-0.27 for the same edit. Most of that was
//! structure: the PM's turn, a lane's 30k+ token first call, cache writes. This
//! lane talks to the model directly through the same gateway hosted Claude Code
//! uses (so every call is billed per request and kept in the ledger as before),
//! with a prompt built for the cache:
//!
//! 1. a fixed prefix, identical for every team (tool definitions in a fixed
//!    order, instructions, the stack's conventions): no time, path, name or
//!    anything of one customer in it, so it is one shared cache read
//!    ([`prompt`]);
//! 2. a project layer picked by code: the project's memo, a file map, its
//!    design tokens, then the files this request is about ([`project`]);
//! 3. the conversation, append-only.
//!
//! One model for the whole request ([`MODEL`]), never switched mid-way.
//!
//! The lane is behind a switch ([`Switch`]): on for every hosted team since
//! 2026-12-06 unless its machine says off ([`HOSTED_DEFAULT`]), and it can take
//! a random share of the eligible requests so the two paths can be compared
//! ([`Switch::pick`]). Which requests are eligible is decided in two
//! stages ([`route`]): code turns away what is plainly no edit, then a small
//! model reads the rest, and anything but its clear yes (an error, a late
//! answer, a project it wasn't offered) keeps the fuller path; a project the
//! person paused, or one an engineer is building on, is never the lane's. The builder may hand a request to the
//! fuller path at any point, and code refuses to deploy a change that reaches
//! further than a quick edit should ([`tools::reach`]): the model may raise the
//! risk, never lower it.
//!
//! What each request cost and how it went is kept as one line ([`record`]).

pub mod agent;
pub mod check;
pub mod project;
pub mod prompt;
pub mod record;
pub mod route;
pub mod scenarios;
pub mod tools;

use std::path::Path;

/// The model of the lane: one for the whole request.
pub const MODEL: &str = "claude-sonnet-5-5";

/// The environment variable that turns the lane on for this machine's team
/// (`on`, `off`, or a share of eligible requests: `30%`). Wins over [`SWITCH_FILE`].
pub const SWITCH_ENV: &str = "EQUIPE_QUICK_EDIT";
/// The same switch kept in the team machine's home folder, so it can be turned
/// on for one team without restarting anything: read at each request.
pub const SWITCH_FILE: &str = ".equipe-quick-edit";
/// Effort for the lane's calls (`low`, `medium`, `high`); the default is [`DEFAULT_EFFORT`].
pub const EFFORT_ENV: &str = "EQUIPE_QUICK_EDIT_EFFORT";
pub const DEFAULT_EFFORT: &str = "medium";

/// The lane on a hosted team whose machine says nothing ([`SWITCH_ENV`], [`SWITCH_FILE`]): on for every eligible
/// request (2026-12-06, the owner's "apply every improvement now"; the quality gate's 25 tasks with the four edit
/// scenarios, `scripts/quick-edit-eval.sh`). A team is kept off with `off` in its switch file.
pub const HOSTED_DEFAULT: Switch = Switch::On;

/// Whether, and for how many of the eligible requests, the lane is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    Off,
    /// Every eligible request.
    On,
    /// This percentage of eligible requests, picked at random; the rest go the
    /// fuller path and are recorded as its comparison group.
    Share(u8),
}

impl Switch {
    /// The switch as written: `on`/`1`/`true`, `off`/`0`/`false`, `30%` or `share:30`.
    /// Anything else is off.
    pub fn parse(value: &str) -> Switch {
        let v = value.trim().to_ascii_lowercase();
        match v.as_str() {
            "on" | "1" | "true" | "yes" | "100%" => return Switch::On,
            "" | "off" | "0" | "false" | "no" | "0%" => return Switch::Off,
            _ => {}
        }
        let n = v.strip_prefix("share:").unwrap_or(&v).trim_end_matches('%').trim();
        match n.parse::<u8>() {
            Ok(0) => Switch::Off,
            Ok(n) if n >= 100 => Switch::On,
            Ok(n) => Switch::Share(n),
            Err(_) => Switch::Off,
        }
    }

    /// The switch for this machine: the environment, else the file in `home_dir`
    /// (the user's home), else `default` ([`HOSTED_DEFAULT`] on a hosted team).
    pub fn read(home_dir: Option<&Path>, default: Switch) -> Switch {
        if let Ok(v) = std::env::var(SWITCH_ENV) {
            return Switch::parse(&v);
        }
        home_dir.and_then(|h| std::fs::read_to_string(h.join(SWITCH_FILE)).ok()).map_or(default, |v| Switch::parse(&v))
    }

    /// For one eligible request: `Some(true)` to the lane, `Some(false)` kept
    /// on the fuller path as the comparison group, `None` with the lane off.
    /// `roll` is a number from 0 to 99, drawn per request.
    pub fn pick(self, roll: u8) -> Option<bool> {
        match self {
            Switch::Off => None,
            Switch::On => Some(true),
            Switch::Share(n) => Some(roll < n),
        }
    }
}

/// A roll from 0 to 99 for [`Switch::pick`]: the clock's nanoseconds mixed with
/// the request's words, so two requests in the same tick still differ.
pub fn roll(text: &str) -> u8 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()).hash(&mut h);
    (h.finish() % 100) as u8
}

/// Model list prices of [`MODEL`], USD per million tokens (the platform's
/// pricing table, `web/src/pricing.js`): what the gateway bills at cost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prices {
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_write_long: f64,
    pub cache_read: f64,
}

pub const SONNET_5_5: Prices = Prices { input: 2.0, output: 10.0, cache_write: 2.5, cache_write_long: 4.0, cache_read: 0.1 };

/// The platform's margin: a customer pays cost / (1 - margin).
pub const MARGIN: f64 = 0.30;

/// Tokens of one request (or many), by kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Tokens {
    /// Input after the last cache breakpoint: neither written to nor read from the cache.
    pub input: u64,
    /// Written to the cache for 5 minutes.
    pub cache_write: u64,
    /// Written to the cache for an hour.
    pub cache_write_long: u64,
    pub cache_read: u64,
    pub output: u64,
}

impl Tokens {
    pub fn add(&mut self, other: Tokens) {
        self.input += other.input;
        self.cache_write += other.cache_write;
        self.cache_write_long += other.cache_write_long;
        self.cache_read += other.cache_read;
        self.output += other.output;
    }

    /// Everything the calls sent: the prompt's size, summed over calls.
    pub fn prompt(&self) -> u64 {
        self.input + self.cache_write + self.cache_write_long + self.cache_read
    }

    /// The share of the prompt read from the cache.
    pub fn read_share(&self) -> f64 {
        match self.prompt() {
            0 => 0.0,
            p => self.cache_read as f64 / p as f64,
        }
    }

    /// What these tokens cost at `p`, in USD.
    pub fn cost(&self, p: Prices) -> f64 {
        (self.input as f64 * p.input
            + self.output as f64 * p.output
            + self.cache_write as f64 * p.cache_write
            + self.cache_write_long as f64 * p.cache_write_long
            + self.cache_read as f64 * p.cache_read)
            / 1_000_000.0
    }

    /// Read from a Messages API answer's `usage`: `input_tokens` excludes the
    /// cache; `cache_creation` splits writes by lifetime.
    pub fn of_usage(u: &serde_json::Value) -> Tokens {
        let n = |v: Option<&serde_json::Value>| v.and_then(serde_json::Value::as_u64).unwrap_or(0);
        let write = n(u.get("cache_creation_input_tokens"));
        let long = n(u.get("cache_creation").and_then(|c| c.get("ephemeral_1h_input_tokens"))).min(write);
        Tokens { input: n(u.get("input_tokens")), cache_write: write - long, cache_write_long: long, cache_read: n(u.get("cache_read_input_tokens")), output: n(u.get("output_tokens")) }
    }
}

/// What a customer is charged for `cost` of model time.
pub fn charge(cost: f64) -> f64 {
    cost / (1.0 - MARGIN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_off_unless_said_on_and_a_share_picks_by_the_roll() {
        assert_eq!(Switch::parse(""), Switch::Off);
        assert_eq!(Switch::parse("nonsense"), Switch::Off);
        assert_eq!(Switch::parse(" ON "), Switch::On);
        assert_eq!(Switch::parse("30%"), Switch::Share(30));
        assert_eq!(Switch::parse("share:50"), Switch::Share(50));
        assert_eq!(Switch::parse("100"), Switch::On);
        assert_eq!(Switch::Off.pick(0), None);
        assert_eq!(Switch::On.pick(99), Some(true));
        assert_eq!(Switch::Share(30).pick(29), Some(true));
        assert_eq!(Switch::Share(30).pick(30), Some(false));
    }

    #[test]
    fn the_switch_file_is_read_when_the_environment_says_nothing() {
        if std::env::var(SWITCH_ENV).is_ok() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("qe-switch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(Switch::read(Some(&dir), Switch::Off), Switch::Off);
        assert_eq!(Switch::read(Some(&dir), HOSTED_DEFAULT), Switch::On, "a hosted team whose machine says nothing: on");
        std::fs::write(dir.join(SWITCH_FILE), "25%\n").unwrap();
        assert_eq!(Switch::read(Some(&dir), HOSTED_DEFAULT), Switch::Share(25));
        std::fs::write(dir.join(SWITCH_FILE), "off\n").unwrap();
        assert_eq!(Switch::read(Some(&dir), HOSTED_DEFAULT), Switch::Off, "one team kept off");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tokens_are_read_by_kind_and_priced_at_sonnet_list_prices() {
        let u = serde_json::json!({"input_tokens": 100, "cache_creation_input_tokens": 9000, "cache_creation": {"ephemeral_1h_input_tokens": 6000, "ephemeral_5m_input_tokens": 3000}, "cache_read_input_tokens": 20000, "output_tokens": 500});
        let t = Tokens::of_usage(&u);
        assert_eq!(t, Tokens { input: 100, cache_write: 3000, cache_write_long: 6000, cache_read: 20000, output: 500 });
        let cost = t.cost(SONNET_5_5);
        assert!((cost - (0.0002 + 0.005 + 0.0075 + 0.024 + 0.002)).abs() < 1e-9, "{cost}");
        assert!((charge(0.12) - 0.1714).abs() < 0.001);
        assert!((t.read_share() - 20000.0 / 29100.0).abs() < 1e-9);
    }
}
