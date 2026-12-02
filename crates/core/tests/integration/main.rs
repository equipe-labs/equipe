//! equipe-core's integration tests that leave the process as they found it,
//! in one test binary: each test binary links the whole crate again, and some
//! fifty of them took most of an incremental `cargo test`.
//!
//! A test file belongs here only if nothing in it changes what the whole
//! process shares: no `std::env::set_var`, no set-once hook such as
//! `worktree::use_git`, `helpers::set_limits` or `journal::no_room_for_tests`.
//! Those files stay a binary of their own beside this one (`tests/*.rs`), as
//! do the ones named in CI or the docs (`--test accept`, `--test runtime`,
//! `--test nebius`) and the live tests run by hand (`*_live.rs`).
//!
//! Run one file's tests with its module's path:
//! `cargo test -p equipe-core --test integration -- tiers::`.

mod big_squad;
mod board_retry;
mod codex;
mod decide;
mod deploy_qa;
mod design_session;
mod growth;
mod heartbeat;
mod image_loading;
mod kept;
mod lanes;
mod launcher;
mod member_note;
mod members_without_phone;
mod next_wake;
mod pm_wake_replay;
mod providers;
mod recovery;
mod references;
mod review_dropped;
mod review_flow;
mod routines;
mod signal_sources;
mod signals;
mod spend_guard;
mod sprint;
mod sprint_platform;
mod start_turn;
mod switching;
mod team;
mod tiers;
mod turn_endings;
mod withdraw_cards;
mod words;
mod words_live_in_locales;
