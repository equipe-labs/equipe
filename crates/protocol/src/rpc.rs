//! JSON-RPC 2.0 framing for the protocol, one message per line — the same
//! shape ACP, MCP and LSP use, so any language can attach.
//!
//! - `hello` (request): `{ version, squad }` → [`Hello`] with the squad's snapshot
//!   and the daemon's [`features`](mod@features)
//! - `command` (notification): a [`Command`](crate::Command)
//! - `event` (notification, daemon → screen): an [`Event`](crate::Event)
//! - `tool` (request): a member's board tool call, from the MCP server equipe
//!   gives its engine → [`ToolResult`]
//! - `desktop` (request): a member's desktop tool call (`equipe mcp --server
//!   desktop`) → [`ToolResult`], answered by the desktop helper
//! - `shutdown` (request): stop the daemon; sessions stay restorable
//! - `disk` (request): → [`crate::disk::DiskReport`], what uses the disk
//! - `disk_clean` (request): [`DiskClean`] → [`crate::disk::DiskCleaned`], give
//!   back items of a look at the disk — those still safe to remove
//! - `version` (request): → [`Version`], the daemon's build and wire version
//! - `squads` (request): → [`Squads`], the squads on the daemon's machine
//! - `upload` (request): [`Upload`] → [`Uploaded`], an image (with a `kind`,
//!   any file) saved on the daemon's machine for a message to point at. A big
//!   file goes over its own SSH channel instead (`equipe receive`), never as
//!   one giant line.
//! - `read_upload` (request): [`ReadUpload`] → [`UploadRead`], a file a message
//!   attached, read back from the daemon's `uploads` folder (and nowhere else)
//!   so a screen on another machine can show it; only after `hello`
//! - `read_image` (request): [`ReadImage`] → [`ImageRead`], a picture a member
//!   showed (a decision's option, a hand-in, an image its reply embeds),
//!   whole or as a thumbnail; only after `hello`, for the squad followed
//! - `list_images` (request): [`ListImages`] → [`ImageList`], the pictures in a
//!   folder a reply points at; only after `hello`, for the squad followed
//! - `design_studio` (request): [`crate::studio::StudioAsk`] →
//!   [`crate::studio::Studio`], what a ticket's worktree holds of its design
//!   work (checks, directions, critiques, references), read from inside its
//!   design folder only; only after `hello`, for the squad followed
//! - `browser_stream` (request): the connection becomes the browser panel's
//!   picture stream ([`crate::stream`])
//! - `telemetry` (request): → [`crate::telemetry::TelemetryStatus`], whether
//!   anonymous usage events are sent (docs/TELEMETRY.md)
//! - `telemetry_set` (request): [`crate::telemetry::SetTelemetry`] →
//!   [`crate::telemetry::TelemetryStatus`], the person's yes or no
//! - `metrics.sources`, `metrics.connect`, `metrics.disconnect`,
//!   `metrics.refresh`, `metrics.query`, `metrics.summary` (requests): the
//!   product's numbers, [`crate::metrics`] (docs/METRICS.md)
//! - `usage` (request): [`UsageAsk`] → the squad's token-usage report with
//!   its waste signals (`equipe usage --json`, docs/USAGE.md), read from the
//!   squad's journal; the answer's shape is core's `usage::Report`
//! - `squad_status` (request): [`crate::status::StatusAsk`] →
//!   [`crate::status::SquadStatus`], whether the squad's work is going well
//!   and what slows or stops it, computed from its journal and runtime state
//!   and kept for 15 seconds. An older daemon answers "unknown method": the
//!   screen hides its Status row.
//! - `journal_turns` (request): [`JournalTurnsAsk`] → [`JournalTurns`], the
//!   squad's turn rows with their token counts, read from its journal after a
//!   cursor, so a tool outside equipe never opens `squad.db` itself. A look,
//!   nothing changed. An older daemon answers "unknown method".
//! - `journal_audit` (request): [`JournalAuditAsk`] → [`JournalAudit`], what
//!   members did on their own that the person may want to look over: the
//!   kinds of work they stopped and the tickets they landed themselves, after
//!   a cursor. A look, nothing changed. An older daemon answers "unknown method".
//! - `screen_look` (notification, screen → daemon): [`crate::look::ScreenLook`],
//!   the look the screen shows the app in and which app it is — told after
//!   `hello` and again when it changes or the person uses the screen; kept
//!   per machine for the squad followed
//! - `person_look` (request): → [`crate::look::PersonLook`], the look of the
//!   screen the person used last, following any squad (none: no screen ever
//!   said) — the UI map's real view is shot in it
//! - `attached` (notification, `equipe attach --stdio` → screen): [`Attached`],
//!   the first line a screen reads through the bridge, before anything the
//!   daemon says

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Command, Event, Snapshot};

pub const HELLO: &str = "hello";
pub const COMMAND: &str = "command";
pub const EVENT: &str = "event";
pub const SHUTDOWN: &str = "shutdown";
pub const TOOL: &str = "tool";
pub const VERSION: &str = "version";
pub const ATTACHED: &str = "attached";
pub const SQUADS: &str = "squads";
pub const UPLOAD: &str = "upload";
pub const READ_UPLOAD: &str = "read_upload";
pub const READ_IMAGE: &str = "read_image";
pub const LIST_IMAGES: &str = "list_images";
pub const PROTOTYPE_URL: &str = "prototype_url";
pub const DESIGN_STUDIO: &str = "design_studio";
pub const TELEMETRY: &str = "telemetry";
pub const TELEMETRY_SET: &str = "telemetry_set";
pub const SCREEN_LOOK: &str = "screen_look";
pub const PERSON_LOOK: &str = "person_look";
/// Sent by `equipe attach --stdio` as the first line of each connection it
/// bridges, before the screen's own: this connection comes from another
/// machine, whatever the screen says of itself (docs/REMOTE.md). No answer.
pub const BRIDGED: &str = "bridged";

/// The wire's version: bumped when a change would break a screen built
/// against the one before (a method or a field it relies on removed or
/// changed). Added methods, events and optional fields don't bump it.
pub const PROTOCOL: u32 = 1;

pub const DESKTOP: &str = "desktop";
/// A member's phone tool call (`mcp__phone__…`): a [`ToolCall`], answered with a [`ToolResult`].
pub const PHONE: &str = "phone";
/// Who is busy: members mid-turn and requests waiting for the person.
pub const BUSY: &str = "busy";
/// How the daemon runs, as it sees itself: [`Runs`].
pub const RUNS: &str = "runs";
/// What uses the disk (`equipe disk`): → [`crate::disk::DiskReport`].
pub const DISK: &str = "disk";
/// Give back items of the daemon's look at the disk: [`DiskClean`] →
/// [`crate::disk::DiskCleaned`].
pub const DISK_CLEAN: &str = "disk_clean";
/// What deleting a squad would give back: [`SquadFootprintAsk`] →
/// [`SquadFootprint`]. A look, nothing changed.
pub const SQUAD_FOOTPRINT: &str = "squad_footprint";
/// Where a squad's tokens went and what looks wasted (`equipe usage`):
/// [`UsageAsk`] → the report as JSON (core's `usage::Report`). A look, nothing changed.
pub const USAGE: &str = "usage";
/// Whether the squad's work is going well, what slows or stops it, and what
/// the person can do (the Status screen): [`crate::status::StatusAsk`] →
/// [`crate::status::SquadStatus`]. A look, nothing changed.
pub const SQUAD_STATUS: &str = "squad_status";
/// The squad's turns and what each used, after a cursor: [`JournalTurnsAsk`]
/// → [`JournalTurns`]. A look, nothing changed.
pub const JOURNAL_TURNS: &str = "journal_turns";
/// What members did on their own — work they stopped, tickets they landed
/// themselves — after a cursor: [`JournalAuditAsk`] → [`JournalAudit`]. A
/// look, nothing changed.
pub const JOURNAL_AUDIT: &str = "journal_audit";
/// A window for the person in the members' shared Chrome, at a page (`equipe
/// browser`): `true` when there is such a Chrome.
pub const BROWSER_WINDOW: &str = "browser_window";
/// `equipe browser`'s way in, shared with the app's "Sign in to a site"
/// ([`crate::Command::BrowserSignIn`]): params the site or address, answered
/// with [`BrowserSignInOpened`] — where the page opened.
pub const BROWSER_SIGN_IN: &str = "browser_sign_in";

/// Where a sign-in page opened ([`BROWSER_SIGN_IN`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserSignInOpened {
    /// `false`: no browser could be opened.
    pub opened: bool,
    /// In the separate Chrome window on the daemon's Mac, not a panel.
    pub window: bool,
}
/// An outside MCP server's proxy (`equipe mcp proxy`), on a connection of
/// its own: params [`McpProxyOpen`], answered `true` (or why not); then each
/// JSON-RPC message from the member's engine goes as a [`MCP_PROXY_SEND`]
/// notification and each from the server comes back as [`MCP_PROXY_RECV`],
/// both [`McpProxyMessage`]. The daemon adds the credential; the proxy holds none.
pub const MCP_PROXY: &str = "mcp_proxy";
pub const MCP_PROXY_SEND: &str = "mcp_proxy_send";
pub const MCP_PROXY_RECV: &str = "mcp_proxy_recv";

/// Which squad's server a proxy is for, and for which member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpProxyOpen {
    pub squad: crate::SquadName,
    pub server: String,
    pub member: String,
}

/// One JSON-RPC message through a proxy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpProxyMessage {
    pub message: Value,
}

/// The live browser panel's own connection (params
/// [`crate::stream::StreamHello`]), answered `true`; after the answer the
/// connection carries [`crate::stream`]'s binary messages, both ways.
pub const BROWSER_STREAM: &str = "browser_stream";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    /// More about it, when the error says what to do next (an upload's `received`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// The items of a look at the disk to give back, by id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskClean {
    pub ids: Vec<String>,
}

/// Which squad's token usage to report, and from when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageAsk {
    pub squad: crate::SquadName,
    /// From when, in unix seconds; to now. Omitted: the last 7 days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<u64>,
}

/// Which squad's turns to read ([`JOURNAL_TURNS`]), and from where.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalTurnsAsk {
    pub squad: crate::SquadName,
    /// Only turns kept after this row ([`JournalTurn::rowid`]); 0: from the first.
    #[serde(default)]
    pub after_rowid: i64,
    /// At most this many rows, taken into [`JournalTurnsAsk::LIMITS`].
    #[serde(default = "JournalTurnsAsk::default_limit")]
    pub limit: u32,
    /// A cursor lookup instead of rows: the answer's
    /// [`JournalTurns::max_rowid_before`] is the last row of a turn that ended
    /// before this time (unix seconds), and `rows` is empty. A client starts
    /// reading from a point in time by taking it as its `after_rowid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_before: Option<u64>,
}

impl JournalTurnsAsk {
    /// How many rows one answer may carry.
    pub const LIMITS: std::ops::RangeInclusive<u32> = 1..=1000;

    fn default_limit() -> u32 {
        500
    }

    /// The limit as the daemon takes it: inside [`Self::LIMITS`].
    pub fn limit(&self) -> u32 {
        self.limit.clamp(*Self::LIMITS.start(), *Self::LIMITS.end())
    }
}

/// The squad's turns after the cursor asked for, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalTurns {
    /// The last row the journal holds now (0: none): reading is caught up
    /// when the last row read is this one.
    pub max_rowid: i64,
    #[serde(default)]
    pub rows: Vec<JournalTurn>,
    /// Asked with `ended_before`: the last row of a turn that ended before
    /// it (0: none did).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rowid_before: Option<i64>,
}

/// One member's turn, as the journal keeps it. Counts a turn from before
/// they were kept doesn't have are 0, and its engine and model empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalTurn {
    /// Where it is in the journal: the cursor to read on from.
    pub rowid: i64,
    pub engine: String,
    pub model: String,
    /// The ticket it worked; none at a member's desk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<crate::TicketId>,
    /// When it began and ended, in unix seconds.
    pub began: u64,
    pub ended: u64,
    /// Tokens, by kind.
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    /// Written to the long-lived cache.
    pub cache_write_long: u64,
    pub cache_read: u64,
}

/// Which squad's member activity to read ([`JOURNAL_AUDIT`]), and from where.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalAuditAsk {
    pub squad: crate::SquadName,
    /// Only stops after this one ([`JournalStopAudit::id`]); 0: from the first.
    #[serde(default)]
    pub after_stop_id: i64,
    /// Only tickets landed after this time ([`JournalLandedAudit::at`], unix
    /// seconds); 0: from the first. A landing's time is the second the daemon
    /// kept it in, so one kept later in the second an answer was read in is
    /// not after its last time: a client that must see every landing reads on
    /// from a second that has passed.
    #[serde(default)]
    pub after_event_at: u64,
    /// Only stops in force since this time or later (unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_min_at: Option<u64>,
    /// At most this many of each, taken into [`JournalAuditAsk::LIMITS`].
    /// Tickets already landed in the same second are never split across
    /// answers, so `landed` may hold a few more.
    #[serde(default = "JournalAuditAsk::default_limit")]
    pub limit: u32,
}

impl JournalAuditAsk {
    /// How many of each one answer may carry.
    pub const LIMITS: std::ops::RangeInclusive<u32> = 1..=500;

    fn default_limit() -> u32 {
        200
    }

    /// The limit as the daemon takes it: inside [`Self::LIMITS`].
    pub fn limit(&self) -> u32 {
        self.limit.clamp(*Self::LIMITS.start(), *Self::LIMITS.end())
    }
}

/// What members did on their own after the cursors asked for, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalAudit {
    #[serde(default)]
    pub stops: Vec<JournalStopAudit>,
    #[serde(default)]
    pub landed: Vec<JournalLandedAudit>,
}

/// A kind of work a member stopped ([`crate::requests::Stop`]), lifted or not.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalStopAudit {
    pub id: i64,
    /// The member that stopped it.
    pub by: String,
    /// Since when, in unix seconds.
    pub since: u64,
    /// What it is, in the person's words as the member gave them.
    pub words: String,
    /// The person's request it stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<crate::requests::RequestId>,
    /// The open tickets it cancelled. Written once their cancelling is done,
    /// so a stop read while it is still cancelling may have none yet: a client
    /// that keeps them reads recent stops again (`since_min_at`).
    #[serde(default)]
    pub cancelled: Vec<crate::TicketId>,
    /// Their titles' first lines, one for each of `cancelled`, in its order;
    /// empty for a ticket no longer on the board.
    #[serde(default)]
    pub titles: Vec<String>,
    /// The person's newest message in the 15 minutes up to the stop: what it
    /// likely answered. Their own words only: what the engine's harness said
    /// in their place (a finished background task, a reminder) is passed over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_message: Option<String>,
}

/// A ticket its member landed itself, its gates passed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalLandedAudit {
    pub ticket: crate::TicketId,
    /// When, in unix seconds: the cursor to read on from.
    pub at: u64,
    /// The member that landed it.
    pub by: String,
    /// The ticket's title, its first line; empty when it is no longer on the board.
    pub title: String,
}

/// Which squad's footprint to look at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SquadFootprintAsk {
    pub squad: crate::SquadName,
}

/// What deleting a squad gives back, in bytes on the disk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SquadFootprint {
    /// Given back at once: what can be made again (worktrees, build caches,
    /// build output in its folder).
    pub freed: u64,
    /// Kept for a week to restore from — given back at once too when deleted
    /// for good.
    pub kept: u64,
    /// Every folder was measured; `false`: the look ran out of time, and the
    /// sizes are at least these.
    #[serde(default)]
    pub complete: bool,
}

/// What a screen says when it attaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloParams {
    pub version: String,
    /// The squad to follow: only its members and board are snapshotted and streamed.
    pub squad: crate::SquadName,
    /// The language the screen speaks (`ko`, `zh-Hant`): what equipe says to
    /// the person from now on — notices, errors — is in it. An older daemon
    /// ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    /// The screen shows members' browsers in a panel of its own (the desktop
    /// app, on this Mac or another): a member handing the person its browser
    /// opens there, rather than as a window on the daemon's Mac, which nobody
    /// may be looking at. An older screen, or one without a panel: `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub browser_panel: bool,
    /// The screen is a phone (the equipe app, through the relay): the person
    /// reads members' answers to what they send from it on a small screen,
    /// and members are told so ([`crate::Command::OnPhone`]). Others: `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub phone: bool,
    /// The screen can open a sign-in view in its browser panel (a plain web
    /// view, not driven): a member's sign-in hand-off goes there, wherever the
    /// daemon's Mac is, and its cookies come back to the member's browser.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub web_view: bool,
    /// The screen lists a member's ticket runs under it ([`crate::RunOf`]).
    /// A screen without it gets the squad as it knew it
    /// ([`crate::runs::Legacy`]): a member with several runs shows that the
    /// screen must be updated to follow them, never one of them as its work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub runs: bool,
    /// The screen is on another machine than the daemon (the app following
    /// a Mac over SSH, a terminal over SSH): nothing of the daemon's machine —
    /// its files, its `localhost`, its screen — is the person's to open, and
    /// what equipe shows them goes through the daemon (docs/REMOTE.md). A
    /// connection `equipe attach --stdio` bridges counts as remote anyway.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote: bool,
}

/// A member calling one of its board tools.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub squad: crate::SquadName,
    /// The member's name, as equipe started its MCP server.
    pub member: String,
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
    /// The ticket run the call comes from, as equipe started its MCP server
    /// for that run (`--run`); `None` from the member's own conversation.
    /// A call that changes a ticket, asks the person or hands work in is
    /// taken only from the run that holds the ticket's current generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunKey>,
}

/// Which run of which ticket a tool call comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunKey {
    /// The run's session.
    pub session: crate::SessionId,
    pub ticket: crate::TicketId,
    pub generation: u64,
}

impl RunKey {
    /// As `equipe mcp --run` takes it: `session:ticket:generation`.
    pub fn arg(&self) -> String {
        format!("{}:{}:{}", self.session, self.ticket, self.generation)
    }

    /// Read back from [`Self::arg`].
    pub fn parse(arg: &str) -> Option<Self> {
        let mut parts = arg.split(':');
        let key = RunKey { session: parts.next()?.parse().ok()?, ticket: parts.next()?.parse().ok()?, generation: parts.next()?.parse().ok()? };
        parts.next().is_none().then_some(key)
    }
}

/// What a tool call returns: text for the model, whether it failed, and — for
/// a desktop screenshot — an image, which is never written anywhere.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub text: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<Image>,
}

impl ToolResult {
    pub fn ok(text: impl Into<String>) -> Self {
        Self { text: text.into(), is_error: false, image: None }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self { text: text.into(), is_error: true, image: None }
    }
}

/// An image in a tool result: its MIME type and its bytes in base64.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub mime: String,
    pub data: String,
}

/// The daemon's answer to `hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: String,
    pub snapshot: Snapshot,
    /// What this daemon can do, by name ([`features`](mod@features)), so a
    /// screen checks for a capability rather than reading it off `version`.
    /// An older daemon sends none; a screen ignores a name it doesn't know.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
}

/// Capability names a daemon lists in [`Hello::features`]. A name, once
/// shipped, keeps its meaning; a capability that changes shape gets a new one.
pub mod features {
    /// The [`JOURNAL_TURNS`](super::JOURNAL_TURNS) and
    /// [`JOURNAL_AUDIT`](super::JOURNAL_AUDIT) requests answer.
    pub const JOURNAL_RPC: &str = "journal_rpc";
    /// Each role's `members/<role>/instructions/` folder is given to its
    /// members' engines to read (`--add-dir`), read-only.
    pub const ROLE_INSTRUCTIONS: &str = "role_instructions";
    /// The QA evidence a deploy tool returns for a live version counts as that
    /// version's QA checklist at the review gate.
    pub const DEPLOY_QA_EVIDENCE: &str = "deploy_qa_evidence";

    /// A person's message to a member whose turn waits on a request of its
    /// own put to them is read at once: the request is let go for that step
    /// (an `ask_person` card stays up), never taken as a yes.
    pub const READ_WHILE_ASKED: &str = "read_while_asked";

    /// [`Command::SetAside`](crate::Command::SetAside) is taken: projects the
    /// person archived or deleted are left out of every member's context, and
    /// a message about one project (`about`) carries only that project's
    /// waiting items and requests.
    pub const SET_ASIDE: &str = "set_aside";

    /// Every capability this build's daemon has, for its `hello`.
    pub const ALL: &[&str] = &[JOURNAL_RPC, ROLE_INSTRUCTIONS, DEPLOY_QA_EVIDENCE, READ_WHILE_ASKED, SET_ASIDE];

    /// [`ALL`], as [`Hello::features`](super::Hello::features) carries it.
    pub fn all() -> Vec<String> {
        ALL.iter().map(|name| (*name).to_owned()).collect()
    }
}

/// The daemon's answer to `version`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    /// Its build, as `hello` reports it (`0.4.1+1760400000`).
    pub version: String,
    pub protocol: u32,
}

/// The squads on the daemon's machine, for a screen that can't read its disk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Squads {
    pub squads: Vec<SquadEntry>,
    /// The one the person opened last, when it still exists; else the first.
    pub last: Option<crate::SquadName>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SquadEntry {
    pub name: crate::SquadName,
    /// Its projects' folders, on the daemon's machine.
    pub projects: Vec<std::path::PathBuf>,
    /// Its home folder (`/home`), on the daemon's machine.
    pub home: std::path::PathBuf,
}

/// A file to keep on the daemon's machine: an image unless `kind` says otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upload {
    /// The file's name where it came from; its extension and a tidied stem
    /// are kept, never its folder.
    pub name: String,
    /// The bytes, base64 (standard alphabet, padded).
    pub data: String,
    /// What it is. Absent (screens from before attachments): an image, and
    /// only image extensions are taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<UploadKind>,
}

/// What an [`Upload`] carries, which decides the extensions it may have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadKind {
    /// png, jpg, gif, webp — a member looks at it with Read.
    Image,
    /// A video, kept as it came; its frames travel as images.
    Video,
    Pdf,
    /// Anything else: text, code, documents, audio.
    File,
}

/// Where an [`Upload`] was saved: a message attaches it as `[image: <path>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Uploaded {
    pub path: std::path::PathBuf,
}

/// Ask for a file an attachment tag points at, back from the daemon's
/// machine: only one in its `uploads` folder is given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadUpload {
    pub path: std::path::PathBuf,
    /// Only how big it is, not its bytes (a PDF's or a document's chip).
    #[serde(default, skip_serializing_if = "is_false")]
    pub size_only: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A file read back: its size, and its bytes (base64) unless only the size was asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadRead {
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

/// Ask for a picture a member showed — an option of its decision, its
/// hand-in — back from the daemon's machine. Given only when the squad shows
/// that path now, and the file is an image in the member's worktree or the
/// squad's folder (`equipe_core::visuals`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadImage {
    /// The squad that shows it: the one the screen follows.
    pub squad: crate::SquadName,
    /// The path, as the decision or the ticket names it.
    pub path: String,
    /// At most this many pixels on its longer side: a thumbnail. Absent: the
    /// picture whole, unless it is too big to send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
}

/// Ask where an HTML prototype a waiting decision's option gives (`try`, a
/// path) is served on the daemon's machine: a loopback address the screen
/// shows in its live preview — forwarded over its own SSH link when the
/// daemon is on another Mac. Given only for a path a waiting decision of
/// that squad names as `try`, or a design session's page a member showed
/// (`equipe design session show page.html`), which the daemon serves as it
/// reads the command's output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrototypeUrl {
    pub squad: crate::SquadName,
    pub path: String,
}

/// Where a prototype is served: `http://127.0.0.1:<port>/…` on the daemon's machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrototypeServed {
    pub url: String,
}

/// A picture read back: its type, its size on disk, its pixels across and
/// down (unknown for an SVG), and its bytes (base64) — scaled down when it
/// was asked for smaller, or too big to send whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRead {
    /// `image/png`, `image/jpeg`, `image/webp`, `image/gif`, `image/svg+xml`;
    /// `text/html` for an HTML card's kept page (docs/VISUALS.md).
    pub mime: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    pub data: String,
    /// The bytes are a smaller copy (PNG or JPEG), not the file.
    #[serde(default, skip_serializing_if = "is_false")]
    pub scaled: bool,
}

/// Ask for the pictures in a folder a conversation points at ("the drafts are
/// in …/images/"): given only when a line the daemon recorded for the squad
/// names that folder, and the folder is inside the squad's folder or a
/// member's worktree (`equipe_core::visuals`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListImages {
    pub squad: crate::SquadName,
    /// The folder, as the conversation names it (absolute).
    pub folder: String,
    /// At most this many back; absent: the daemon's own cap (12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
}

/// The pictures in a folder, by name: each path one `read_image` takes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageList {
    pub folder: String,
    pub images: Vec<String>,
    /// How many pictures the folder has in all (`images` may be fewer).
    pub total: u32,
}

/// Why `read_image` gave no picture, read from its error's words: a screen
/// says it in the person's language. The daemon's words for each are these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageWhy {
    /// No such file — on disk, or on the ticket's branch.
    Missing,
    TooBig,
    /// Saved somewhere screens aren't given pictures from.
    Outside,
    /// Anything else: not a picture, not one the squad shows, no answer.
    Unreadable,
}

/// The daemon's words for a picture that isn't there.
pub const IMAGE_MISSING: &str = "no such file";
/// …that was a ticket's, whose branch doesn't have it.
pub const IMAGE_NOT_ON_BRANCH: &str = "no such file on its branch";
/// …that is too big ("bigger than 30 MB").
pub const IMAGE_TOO_BIG: &str = "bigger than";
/// …that is saved outside every folder screens are given pictures from.
pub const IMAGE_OUTSIDE: &str = "outside your worktree";

impl ImageWhy {
    pub fn of(message: &str) -> Self {
        if message.contains(IMAGE_MISSING) {
            Self::Missing
        } else if message.contains(IMAGE_TOO_BIG) {
            Self::TooBig
        } else if message.contains(IMAGE_OUTSIDE) {
            Self::Outside
        } else {
            Self::Unreadable
        }
    }
}

/// What `equipe attach --stdio` says first: which equipe answered on the
/// other end, and which daemon it reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attached {
    /// The build of the `equipe` that runs the bridge.
    pub bridge: String,
    /// The daemon's build; `None` when it predates `version`.
    pub daemon: Option<String>,
    /// The daemon's wire version, else the bridge's own when the daemon
    /// predates `version`.
    pub protocol: u32,
    /// Whether the bridge had to start the daemon.
    pub started: bool,
}

/// What the daemon is in the middle of, across every squad.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Busy {
    /// Members mid-turn, as `squad/member`.
    pub working: Vec<String>,
    /// Requests for permission waiting for the person.
    pub approvals: usize,
    /// Who has the Mac's screen and who waits for it.
    #[serde(default)]
    pub desktop: crate::DesktopState,
    /// The daemon didn't answer in time: what it has been on, and since
    /// when. The rest is then unknown, and empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalled: Option<Stall>,
}

/// How the daemon runs, as it sees itself — what `equipe daemon status`
/// and a restart tell: a daemon started from an SSH connection runs in that
/// connection's session, which the Mac's login Keychain is closed to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Runs {
    pub pid: u32,
    /// Its own environment carries an SSH connection's (`SSH_CONNECTION`,
    /// `SSH_TTY`): it was started from one, not by its login service.
    pub ssh: bool,
    /// Started by its login service (launchd's job, systemd's unit).
    #[serde(default)]
    pub service: bool,
    /// Inside the Mac's login session; `None`: not a Mac, or it couldn't tell.
    #[serde(default)]
    pub login_session: Option<bool>,
    /// The login Keychain open to it; `None`: not a Mac, or it couldn't tell.
    #[serde(default)]
    pub keychain: Option<bool>,
}

/// A step of the daemon's core that hasn't ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stall {
    /// What it is: `command merge`, `minute tick: settle merged`.
    pub doing: String,
    /// When it began, in unix seconds.
    pub since: u64,
    /// How long it has gone on, in seconds.
    pub secs: u64,
}

impl Busy {
    pub fn idle(&self) -> bool {
        self.working.is_empty() && self.approvals == 0
    }
}

impl Message {
    fn base() -> Self {
        Self { jsonrpc: "2.0".into(), id: None, method: None, params: None, result: None, error: None }
    }

    pub fn request(id: u64, method: &str, params: impl Serialize) -> Self {
        Self { id: Some(id), method: Some(method.into()), params: Some(to_value(params)), ..Self::base() }
    }

    pub fn notification(method: &str, params: impl Serialize) -> Self {
        Self { method: Some(method.into()), params: Some(to_value(params)), ..Self::base() }
    }

    pub fn response(id: u64, result: impl Serialize) -> Self {
        Self { id: Some(id), result: Some(to_value(result)), ..Self::base() }
    }

    pub fn failure(id: u64, code: i64, message: impl Into<String>) -> Self {
        Self { id: Some(id), error: Some(RpcError { code, message: message.into(), data: None }), ..Self::base() }
    }

    /// A failure that says more in `data`.
    pub fn failure_with(id: u64, code: i64, message: impl Into<String>, data: impl Serialize) -> Self {
        Self { id: Some(id), error: Some(RpcError { code, message: message.into(), data: Some(to_value(data)) }), ..Self::base() }
    }

    pub fn command(command: &Command) -> Self {
        Self::notification(COMMAND, command)
    }

    pub fn event(event: &Event) -> Self {
        Self::notification(EVENT, event)
    }

    /// One line of the wire: JSON without embedded newlines, then `\n`.
    pub fn to_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("messages serialize");
        line.push('\n');
        line
    }

    pub fn from_line(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line.trim_end())
    }

    /// The params decoded as `T`.
    pub fn params_as<T: for<'de> Deserialize<'de>>(&self) -> Option<T> {
        self.params.clone().and_then(|p| serde_json::from_value(p).ok())
    }

    /// The result decoded as `T`.
    pub fn result_as<T: for<'de> Deserialize<'de>>(&self) -> Option<T> {
        self.result.clone().and_then(|r| serde_json::from_value(r).ok())
    }
}

fn to_value(v: impl Serialize) -> Value {
    serde_json::to_value(v).expect("protocol values serialize")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Command;

    #[test]
    fn a_command_travels_as_a_one_line_notification() {
        let cmd = Command::Submit { session: 3, text: "two\nlines".into(), about: None };
        let line = Message::command(&cmd).to_line();
        assert_eq!(line.matches('\n').count(), 1, "exactly the trailing newline: {line:?}");
        let back = Message::from_line(&line).unwrap();
        assert_eq!(back.method.as_deref(), Some(COMMAND));
        assert_eq!(back.id, None);
        assert_eq!(back.params_as::<Command>(), Some(cmd));
    }

    #[test]
    fn requests_and_responses_pair_by_id() {
        let req = Message::request(7, HELLO, HelloParams { version: "1".into(), squad: "acme".into(), lang: None, browser_panel: false, phone: false, web_view: false, runs: false, remote: false });
        let res = Message::response(7, Hello { version: "1".into(), snapshot: Default::default(), features: Vec::new() });
        assert_eq!(req.id, res.id);
        assert!(res.result_as::<Hello>().is_some());
        assert!(Message::from_line(&req.to_line()).unwrap().params_as::<HelloParams>().is_some());
    }

    #[test]
    fn an_upload_without_a_kind_is_an_image_and_reads_as_before() {
        let up: Upload = serde_json::from_str(r#"{"name":"a.png","data":"AA=="}"#).unwrap();
        assert_eq!(up.kind, None);
        let line = serde_json::to_string(&up).unwrap();
        assert!(!line.contains("kind"), "an older daemon reads the same line: {line}");
        let pdf = Upload { name: "spec.pdf".into(), data: "AA==".into(), kind: Some(UploadKind::Pdf) };
        assert!(serde_json::to_string(&pdf).unwrap().contains(r#""kind":"pdf""#));
    }

    #[test]
    fn reading_an_upload_back_is_a_request_of_its_own() {
        let ask = Message::request(9, READ_UPLOAD, ReadUpload { path: "/h/uploads/1-a.png".into(), size_only: false });
        let line = ask.to_line();
        assert!(line.contains(r#""method":"read_upload""#) && !line.contains("size_only"), "{line}");
        assert_eq!(Message::from_line(&line).unwrap().params_as::<ReadUpload>().unwrap().path, std::path::PathBuf::from("/h/uploads/1-a.png"));
        let answer = Message::response(9, UploadRead { size: 3, data: None });
        assert_eq!(answer.result_as::<UploadRead>(), Some(UploadRead { size: 3, data: None }));
    }

    #[test]
    fn a_members_picture_is_asked_for_by_squad_and_path_and_comes_back_scaled_when_asked() {
        let ask = ReadImage { squad: "acme".into(), path: "/h/squads/acme/home/brand/a.png".into(), max: None };
        let line = Message::request(4, READ_IMAGE, &ask).to_line();
        assert!(line.contains(r#""method":"read_image""#) && !line.contains("max"), "{line}");
        assert_eq!(Message::from_line(&line).unwrap().params_as::<ReadImage>(), Some(ask));
        let thumb = ReadImage { max: Some(640), ..ReadImage { squad: "acme".into(), path: "/p.png".into(), max: None } };
        assert!(serde_json::to_string(&thumb).unwrap().contains(r#""max":640"#));
        let read = ImageRead { mime: "image/png".into(), size: 2048, width: Some(1200), height: Some(800), data: "AA==".into(), scaled: true };
        let wire = serde_json::to_value(&read).unwrap();
        assert_eq!((wire["width"].as_u64(), wire["scaled"].as_bool()), (Some(1200), Some(true)));
        assert_eq!(Message::response(4, &read).result_as::<ImageRead>(), Some(read));
        // An SVG as it is: no size known, not scaled — and left out.
        let svg = ImageRead { mime: "image/svg+xml".into(), size: 300, width: None, height: None, data: "PHN2Zz4=".into(), scaled: false };
        let wire = serde_json::to_string(&svg).unwrap();
        assert!(!wire.contains("width") && !wire.contains("scaled"), "{wire}");
    }

    #[test]
    fn a_folders_pictures_are_listed_by_squad_and_folder() {
        let ask = ListImages { squad: "acme".into(), folder: "/h/worktrees/site/t2/outputs/T-2 갤러리 디자인/images".into(), max: None };
        let line = Message::request(5, LIST_IMAGES, &ask).to_line();
        assert!(line.contains(r#""method":"list_images""#) && !line.contains("max"), "{line}");
        assert_eq!(Message::from_line(&line).unwrap().params_as::<ListImages>(), Some(ask));
        let list = ImageList { folder: "/f".into(), images: vec!["/f/a.png".into()], total: 14 };
        assert_eq!(Message::response(5, &list).result_as::<ImageList>(), Some(list));
        assert_eq!(serde_json::from_str::<ImageList>(r#"{"folder":"/f","images":[],"total":0}"#).unwrap(), ImageList { folder: "/f".into(), ..ImageList::default() });
    }

    #[test]
    fn why_a_picture_failed_is_read_from_the_daemons_words() {
        assert_eq!(ImageWhy::of("/w/a.png: no such file"), ImageWhy::Missing);
        assert_eq!(ImageWhy::of("/w/a.png: no such file on its branch"), ImageWhy::Missing);
        assert_eq!(ImageWhy::of("/w/a.png: bigger than 30 MB"), ImageWhy::TooBig);
        assert_eq!(ImageWhy::of("/w/a.png: not a picture inside"), ImageWhy::Unreadable);
    }
}
