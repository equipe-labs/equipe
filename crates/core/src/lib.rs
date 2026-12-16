//! equipe core: the squad's domain, shared by every front end (CLI, desktop).
//!
//! - `runtime`: the brain. Runs sessions on engines, driven by protocol
//!   `Command`s, reporting `Event`s. Screens talk to nothing else.
//! - `squads`: which projects each squad works on.
//! - `board`: equipe's rules for tickets, and the tools members use on them.
//! - `roles`: the built-in squad roles.
//! - `worktree`: isolated branches for agents that edit code.
//! - `store`: the board and agent logs, persisted in SQLite. Logs never live in
//!   UI memory. Writers append in batched transactions; a UI asks only for the
//!   rows it is about to draw, addressed by a per-agent `seq`.

pub mod accept;
pub mod autonomy;
pub mod autopilot;
pub mod awake;
pub mod bless;
pub mod blocked_on;
pub mod build_ahead;
pub mod board;
pub mod briefs;
pub mod by_words;
pub mod call;
pub mod check_copy;
pub mod checks;
pub mod clock;
pub mod launcher;
pub mod cloud_live;
pub mod command_watch;
pub mod conversation_title;
pub mod tidy;
pub mod controls;
pub mod cost_levers;
pub mod default_routines;
pub mod design_qa;
pub mod design_tier;
pub mod taste;
pub mod scratch;
pub mod screens;
pub mod browser;
pub mod design;
pub mod group;
pub mod guard;
pub mod heartbeat;
pub mod helper_agents;
pub mod helpers;
pub mod desktop;
pub mod desktop_gate;
pub mod deploys;
pub mod go_live;
pub mod release_notes;
pub mod internal_chore;
pub mod permission_chore;
pub mod disk;
pub mod leftovers;
pub mod engine_auth;
pub mod engine_bind;
pub mod engines;
pub mod eta;
pub mod gateway;
pub mod growth;
pub mod sprint;
pub mod next_wake;
pub mod i18n;
pub mod escalation;
pub mod importance;
pub mod journal;
pub mod journal_read;
pub mod keychain;
pub mod lanes;
pub mod lead_time;
pub mod migrations;
pub mod flow;
pub mod machine_load;
pub mod machine_creds;
pub mod native_sign_in;
pub mod preview_hosts;
pub mod live_preview;
pub mod pacing;
pub mod logins;
pub mod usage;
pub mod scope_gate;
pub mod loop_guard;
pub mod spend;
pub mod health;
pub mod verify;
pub mod speed;
pub mod status;
pub mod kept;
pub mod ui_result;
pub mod language;
pub mod looks;
pub mod mcp;
pub mod metrics;
pub mod permissions;
pub mod person_gate;
pub mod phone;
pub mod plan;
pub mod plan_use;
pub mod playground;
pub mod project_sessions;
pub mod prototype;
pub mod quality;
pub mod quick_edit;
pub mod references;
pub mod requests;
pub mod review_gate;
pub mod review_judge;
pub mod mock;
pub mod image_repeat;
pub mod read_repeat;
pub mod models;
pub mod model_providers;
pub mod nemotron;
pub mod origin;
pub mod pairing;
pub mod retro;
pub mod roles;
pub mod routines;
pub mod secrets;
pub mod withdraw;
pub mod cli_signin;
pub mod squad_mcp;
pub mod mcp_gateway;
pub mod mcp_oauth;
pub mod mcp_keys;
pub mod side_chat;
pub mod signal_sources;
pub mod signals;
pub mod signin;
pub mod handoff_view;
pub mod signin_store;
pub mod window_handoff;
pub mod skills;
pub mod role_instructions;
pub mod runtime;
pub mod turn_context;
pub mod squad_home;
pub mod squad_memory;
pub mod squad_secrets;
pub mod connections;
pub mod squads;
pub mod switching;
pub mod steers;
pub mod stops;
pub mod store;
pub mod subagent_watch;
pub mod team;
pub mod telemetry;
pub mod tiers;
pub mod tool_cap;
pub mod obsolete;
pub mod standing_rules;
pub mod vault;
pub mod visuals;
pub mod wake_gate;
pub mod worth_asking;
pub mod watchdog;
pub mod work_kind;
pub mod worktree;

/// A line for the daemon's log — its standard error, `~/.equipe/daemon.log`.
/// Unlike `eprintln!`, never a panic when it can't be written: a full disk is
/// exactly when it can't, and a panic there stops the daemon.
#[macro_export]
macro_rules! daemon_log {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        // Every key equipe keeps is cut out of the log, wherever it came from.
        let _ = writeln!(std::io::stderr(), "{}", $crate::squad_secrets::mask(&format!($($arg)*)));
    }};
}

pub use equipe_protocol as protocol;

pub use roles::{ROLES, Role};
pub use store::{LogKind, LogLine, Store, Ticket, TicketStatus};
