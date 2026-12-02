//! The daemon's door: the runtime served over a Unix socket.
//!
//! One daemon per user, at `~/.equipe/equipe.sock`. The socket is a file only
//! its owner can open, so no network port is involved and nothing else on the
//! machine can drive the squad. Messages are the protocol's Commands and Events
//! in JSON-RPC 2.0, one per line (see `equipe_protocol::rpc`).
//!
//! Screens come and go; the runtime — and the agents it runs, which are the
//! daemon's children, not any terminal's — keeps going.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use equipe_protocol::rpc::{self, Hello, HelloParams, Message, ToolCall, ToolResult};
use equipe_protocol::{Command, Event};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::unix::OwnedWriteHalf;
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
#[cfg(windows)]
use tokio::net::tcp::OwnedWriteHalf;
#[cfg(windows)]
use tokio::net::{TcpListener as UnixListener, TcpStream as UnixStream};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

use crate::runtime::{self, Handle};

/// Where the daemon listens.
pub fn socket_path(home: &Path) -> PathBuf {
    home.join("equipe.sock")
}

/// Serve the runtime on `socket` until a client asks it to shut down.
/// Fails with `AddrInUse` when a daemon is already answering there.
pub async fn serve(config: runtime::Config, socket: &Path, version: &str) -> io::Result<()> {
    let metrics = std::sync::Arc::new(crate::metrics::Metrics::open(&config.home));
    serve_with(config, socket, version, metrics).await
}

/// [`serve`], with the product's numbers kept by `metrics` (its keys in
/// memory, for tests).
pub async fn serve_with(config: runtime::Config, socket: &Path, version: &str, metrics: std::sync::Arc<crate::metrics::Metrics>) -> io::Result<()> {
    serve_until(config, socket, version, metrics, Leave::NEVER).await
}

/// [`serve`] until a client asks it to shut down or `leave` says it is time.
pub async fn serve_leaving(config: runtime::Config, socket: &Path, version: &str, leave: Leave) -> io::Result<()> {
    let metrics = std::sync::Arc::new(crate::metrics::Metrics::open(&config.home));
    serve_until(config, socket, version, metrics, leave).await
}

/// When a daemon leaves on its own, with no one asking it to stop. The
/// person's own never does — it keeps the squad between screens; one a test or
/// a check started in a temporary home does, or it would outlive them for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Leave {
    /// Once its home folder is gone.
    pub home_gone: bool,
    /// After this long with no connection and no member mid-turn.
    pub idle: Option<Duration>,
    /// How often it looks.
    pub every: Duration,
    /// Once it hasn't answered its own `status` for this long, with its loop
    /// on no step: hung, it exits, for the login service to start it again
    /// ([`crate::watchdog::hung`]). The daemon's; a test's runtime stays.
    pub hung: Option<Duration>,
}

impl Leave {
    pub const NEVER: Leave = Leave { home_gone: false, idle: None, every: Duration::from_secs(5), hung: None };

    fn watches(&self) -> bool {
        self.home_gone || self.idle.is_some()
    }
}

/// The connections open now, and when the last one opened or closed.
struct Screens {
    open: std::sync::atomic::AtomicUsize,
    since: std::sync::Mutex<tokio::time::Instant>,
}

impl Screens {
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self { open: Default::default(), since: std::sync::Mutex::new(tokio::time::Instant::now()) })
    }

    /// A connection, counted until the guard is dropped.
    fn enter(self: &std::sync::Arc<Self>) -> ScreenGuard {
        self.open.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.touch();
        ScreenGuard(self.clone())
    }

    fn touch(&self) {
        *self.since.lock().unwrap_or_else(|e| e.into_inner()) = tokio::time::Instant::now();
    }

    /// How long since a connection was last open; `None` while one is.
    fn alone_for(&self) -> Option<Duration> {
        let since = *self.since.lock().unwrap_or_else(|e| e.into_inner());
        (self.open.load(std::sync::atomic::Ordering::SeqCst) == 0).then(|| since.elapsed())
    }
}

struct ScreenGuard(std::sync::Arc<Screens>);

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        self.0.touch();
        self.0.open.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Why a daemon leaves now by `leave`, or `None` while it stays.
async fn time_to_leave(leave: &Leave, home: &Path, screens: &Screens, core: &Handle) -> Option<String> {
    if leave.home_gone && !home.is_dir() {
        return Some(format!("its home {} is gone", home.display()));
    }
    let idle = leave.idle?;
    if screens.alone_for().is_none_or(|alone| alone < idle) {
        return None;
    }
    // Asked only once alone long enough: a stuck core counts as one at work.
    let busy = core.busy().await;
    (busy.working.is_empty() && busy.stalled.is_none()).then(|| format!("no screen for {}s and no one at work", idle.as_secs()))
}

async fn serve_until(
    config: runtime::Config,
    socket: &Path,
    version: &str,
    metrics: std::sync::Arc<crate::metrics::Metrics>,
    leave: Leave,
) -> io::Result<()> {
    let listener = bind(socket).await?;
    let home = config.home.clone();
    // Each connection's numbers, once a day.
    let daily = tokio::spawn(metrics.clone().daily());
    // A member's `metrics_query` asks through this one: its keys, pacing and budget.
    crate::metrics::share(&metrics);
    let (core, own_events) = runtime::start(config);
    // Screens subscribe for themselves; an unread receiver would only pile up events.
    drop(own_events);
    // The person's own daemon sets the Mac's desktop up by itself; a test's or
    // a check's (one that leaves on its own) installs nothing.
    if leave.hung.is_some() && !leave.home_gone && std::env::var_os("EQUIPE_NO_DESKTOP_AUTO").is_none() {
        core.start_desktop_auto();
    }
    let healing = leave.hung.map(|after| core.heal_when_hung(after, Some(home.join("daemon-hang.txt"))));
    let (stop_tx, mut stop_rx) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
    let screens = Screens::new();
    let mut look = tokio::time::interval(leave.every);
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let ack = loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let screen = screens.enter();
                    let client = serve_client(stream, core.clone(), home.clone(), version.to_owned(), stop_tx.clone(), metrics.clone());
                    tokio::spawn(async move {
                        client.await;
                        drop(screen);
                    });
                }
                // Out of file descriptors, say: the next screen may find one. The
                // daemon — and the agents it runs — stays.
                Err(err) => {
                    crate::daemon_log!("equipe: couldn't take a connection: {err}");
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            },
            Some(ack) = stop_rx.recv() => break Some(ack),
            _ = look.tick(), if leave.watches() => {
                if let Some(why) = time_to_leave(&leave, &home, &screens, &core).await {
                    crate::daemon_log!("equipe: {why}, so this daemon leaves");
                    break None;
                }
            }
        }
    };
    // A core that doesn't stop in time is left behind: the process ends anyway.
    if tokio::time::timeout(SHUTDOWN_WAIT, core.shutdown()).await.is_err() {
        let doing = core.stall().map_or_else(|| "?".to_owned(), |s| s.doing);
        crate::daemon_log!("equipe: stopping without the core, which is still on {doing}");
    }
    daily.abort();
    if let Some(healing) = healing {
        healing.abort();
    }
    let _ = std::fs::remove_file(socket);
    if let Some(ack) = ack {
        let _ = ack.send(());
    }
    Ok(())
}

/// How long a stop waits for the core to put its turns down.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(10);
/// How long measuring what deleting a squad would give back may take.
const FOOTPRINT_FOR: Duration = Duration::from_secs(15);
/// How long a hello waits for the core's snapshot before it says the daemon is stuck.
const HELLO_WAIT: Duration = Duration::from_secs(30);
/// A screen that takes longer than this to read one line is gone: it is let go.
const WRITE_STALL: Duration = Duration::from_secs(30);
/// Lines waiting for a screen that reads too slowly to keep up, at most; past
/// this it is let go, and comes back with a fresh snapshot.
const QUEUED_MAX: usize = 20_000;

/// Bind the socket, replacing a stale file left by a daemon that died.
#[cfg(unix)]
async fn bind(socket: &Path) -> io::Result<UnixListener> {
    if socket.exists() {
        if connect(socket).await.is_ok() {
            return Err(io::Error::new(io::ErrorKind::AddrInUse, "a daemon is already running"));
        }
        std::fs::remove_file(socket)?;
    }
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
        restrict(dir, 0o700)?;
    }
    let listener = UnixListener::bind(socket)?;
    restrict(socket, 0o600)?;
    Ok(listener)
}

#[cfg(windows)]
async fn bind(_socket: &Path) -> io::Result<UnixListener> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "daemon IPC is unsupported on Windows yet"))
}

#[cfg(unix)]
async fn connect(socket: &Path) -> io::Result<UnixStream> {
    UnixStream::connect(socket).await
}

#[cfg(windows)]
async fn connect(_socket: &Path) -> io::Result<UnixStream> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "daemon IPC is unsupported on Windows yet"))
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(windows)]
fn restrict(_path: &Path, _mode: u32) -> io::Result<()> { Ok(()) }

async fn write_line(writer: &mut OwnedWriteHalf, message: &Message) -> io::Result<()> {
    writer.write_all(message.to_line().as_bytes()).await
}

/// A screen's lines, out: replies and events as they come. A screen that
/// stops reading (a stalled SSH link, a frozen app) is let go once one line
/// waits on it for `stall`, or more than `most` lines pile up for it —
/// rather than holding them, the pictures of a browser among them, for good.
/// Hands the writer back for a browser panel's stream.
async fn write_out<W>(mut writer: W, mut out: mpsc::UnboundedReceiver<Message>, stall: Duration, most: usize) -> W
where
    W: tokio::io::AsyncWrite + Unpin,
{
    while let Some(message) = out.recv().await {
        if out.len() > most {
            crate::daemon_log!("equipe: a screen fell {} lines behind; letting it go", out.len());
            break;
        }
        match tokio::time::timeout(stall, writer.write_all(message.to_line().as_bytes())).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => break,
            Err(_) => {
                crate::daemon_log!("equipe: a screen read nothing for {}s; letting it go", stall.as_secs());
                break;
            }
        }
    }
    writer
}

/// One screen's connection: answer requests, forward its events.
async fn serve_client(
    stream: UnixStream,
    core: Handle,
    home: PathBuf,
    version: String,
    stop: UnboundedSender<oneshot::Sender<()>>,
    metrics: std::sync::Arc<crate::metrics::Metrics>,
) {
    // Who is on the other end: the person's own screen, a self-connection
    // (phone relay, Telegram), or a member's process reaching in. Read once,
    // before the stream is split, from the peer's credentials. Person-only
    // commands from a member are refused below ([`crate::origin`]).
    let peer = peer_pid(&stream);
    let origin = crate::origin::of(peer);
    let (reader, writer) = stream.into_split();
    // Replies and events share the write half; a task owns it.
    let (out_tx, out_rx) = mpsc::unbounded_channel::<Message>();
    let writer_task = tokio::spawn(write_out(writer, out_rx, WRITE_STALL, QUEUED_MAX));

    let mut lines = BufReader::new(reader).lines();
    let mut forwarder: Option<tokio::task::JoinHandle<()>> = None;
    // The squad the screen follows: the one whose pictures it may ask for.
    let mut followed: Option<String> = None;
    // Set when the connection becomes a browser panel's stream.
    let mut stream: Option<(std::sync::Arc<crate::browser::Hub>, u8)> = None;
    // Pairing a phone: this screen's line to the phone link, opened when it asks.
    let mut pairing: Option<crate::pairing::Bridge> = None;
    let mut lang: Option<crate::i18n::Lang> = None;
    // A phone: what the person sends from it is read there.
    let mut phone = false;
    // A screen with a browser panel, counted while it is attached.
    let mut panel_screen: Option<std::sync::Arc<crate::browser::Hub>> = None;
    let mut view_screen: Option<std::sync::Arc<crate::browser::Hub>> = None;
    // An outside MCP server's proxy on this connection: where its messages go.
    let mut proxy: Option<mpsc::UnboundedSender<serde_json::Value>> = None;
    // Bridged from another machine by `equipe attach --stdio` (`rpc::BRIDGED`).
    let mut bridged = false;
    // This screen's seat among those following its squad, and where it is ([`crate::screens`]).
    let mut seat: Option<crate::screens::Seat> = None;
    loop {
        // A screen let go for reading too slowly is done with, whatever it sends.
        let line = tokio::select! {
            line = lines.next_line() => line,
            () = out_tx.closed() => break,
        };
        let Ok(Some(line)) = line else { break };
        let Ok(message) = Message::from_line(&line) else {
            continue;
        };
        match (message.method.as_deref(), message.id) {
            (Some(rpc::HELLO), Some(id)) => {
                let Some(params) = message.params_as::<HelloParams>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "hello needs { version, squad }"));
                    continue;
                };
                // The screen's language is what equipe says to the person in.
                if let Some(code) = params.lang.clone() {
                    lang = crate::i18n::Lang::parse(&code);
                    core.send(Command::Language { lang: code });
                }
                phone = params.phone;
                if params.browser_panel
                    && panel_screen.is_none()
                    && let Some(hub) = core.browser_hub().await
                {
                    hub.screen(true);
                    if params.web_view {
                        hub.web_view(true);
                        view_screen = Some(hub.clone());
                    }
                    panel_screen = Some(hub);
                }
                let (snapshot, mut events) = match tokio::time::timeout(HELLO_WAIT, core.subscribe(&params.squad)).await {
                    Ok(Some(subscribed)) => subscribed,
                    Ok(None) => break,
                    // The core is stuck: the screen hears what on, rather than nothing.
                    Err(_) => {
                        let words = crate::i18n::core(lang.unwrap_or(crate::i18n::Lang::En));
                        let stall = core.stall().unwrap_or_default();
                        let since = crate::watchdog::clock(stall.since);
                        let said = words.fill("error.stuck", &[("doing", stall.doing), ("since", since)]);
                        let _ = out_tx.send(Message::failure(id, -32003, said));
                        continue;
                    }
                };
                // A screen from before a member's ticket runs sees the squad as
                // it knew it: never a run as a member, never one run picked to
                // stand for several ([`equipe_protocol::runs::Legacy`]).
                let mut legacy = (!params.runs).then(|| {
                    let words = crate::i18n::core(lang.unwrap_or(crate::i18n::Lang::En));
                    equipe_protocol::runs::Legacy::new(move |count| words.fill("notice.runs_update", &[("count", count.to_string())]))
                });
                let snapshot = match &mut legacy {
                    Some(legacy) => legacy.snapshot(snapshot),
                    None => snapshot,
                };
                let _ = out_tx.send(Message::response(id, Hello { version: version.clone(), snapshot, features: rpc::features::all() }));
                followed = Some(params.squad.clone());
                // Where the person's screen is: what equipe shows them, and what members tell them, goes by it.
                let place = crate::screens::Place::of(params.phone, params.remote, bridged);
                seat = Some(core.screens().sit(&params.squad, place, params.browser_panel || params.web_view));
                let out = out_tx.clone();
                forwarder.replace(tokio::spawn(async move {
                    while let Some(event) = events.recv().await {
                        let sent = match &mut legacy {
                            Some(legacy) => legacy.event(event).iter().all(|event| out.send(Message::event(event)).is_ok()),
                            None => out.send(Message::event(&event)).is_ok(),
                        };
                        if !sent {
                            break;
                        }
                    }
                }));
            }
            (Some(rpc::COMMAND), _) => {
                if let Some(command) = message.params_as::<Command>() {
                    if let Command::Language { lang: code } = &command
                        && let Some(now) = crate::i18n::Lang::parse(code)
                    {
                        lang = Some(now);
                        if let Some(bridge) = &mut pairing {
                            bridge.lang = now;
                        }
                    }
                    // The floor: a person-only command (an approval, an
                    // acceptance, a settings change, pairing) is refused when it
                    // comes from a member's own process rather than the person's
                    // screen — an agent never decides its own approvals. Reads
                    // and the person's own messages are untouched.
                    if crate::permissions::person_only(&command) && !origin.person_may() {
                        let squad = serde_json::to_value(&command).ok().and_then(|v| v["squad"].as_str().map(str::to_owned));
                        core.refused_person_only(squad);
                        continue;
                    }
                    if crate::pairing::is_pairing(&command) {
                        pairing.get_or_insert_with(|| crate::pairing::Bridge::new(&home, lang)).send(&command, &out_tx).await;
                    } else if phone && matches!(command, Command::Submit { .. } | Command::SubmitLater { .. } | Command::SendNow { .. } | Command::AnswerQuestions { .. }) {
                        core.send(Command::OnPhone { command: Box::new(command) });
                    } else {
                        core.send(command);
                    }
                }
            }
            (Some(rpc::TOOL), Some(id)) => {
                let Some(call) = message.params_as::<ToolCall>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "tool needs { squad, member, name, arguments }"));
                    continue;
                };
                // Answered on its own task: a tool call may wait while the runtime
                // is busy, and this connection must keep reading meanwhile.
                let core = core.clone();
                let out = out_tx.clone();
                tokio::spawn(async move {
                    // Only as the member whose session it comes from: never another's board.
                    let result = match may_act_as(origin, bound_member(&core, origin, peer).await.as_ref(), &call.squad, &call.member) {
                        Ok(()) => core.tool(call).await,
                        Err(why) => {
                            crate::daemon_log!("equipe: refused {}/{}'s board tool {}: {why}", call.squad, call.member, call.name);
                            ToolResult::error(why)
                        }
                    };
                    let _ = out.send(Message::response(id, result));
                });
            }
            (Some(rpc::MCP_PROXY), Some(id)) => {
                let Some(open) = message.params_as::<rpc::McpProxyOpen>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "mcp_proxy needs { squad, server, member }"));
                    continue;
                };
                // Only as the member whose session it comes from: never another's servers.
                if let Err(why) = may_act_as(origin, bound_member(&core, origin, peer).await.as_ref(), &open.squad, &open.member) {
                    crate::daemon_log!("equipe: refused a proxy to {}/{}'s {}: {why}", open.squad, open.member, open.server);
                    let _ = out_tx.send(Message::failure(id, -32000, why));
                    continue;
                }
                // Checked first: a server this member doesn't get is refused here.
                let read_only = match core.mcp_upstream(&open, None).await {
                    Ok(up) => up.read_only,
                    Err(why) => {
                        let _ = out_tx.send(Message::failure(id, -32000, why));
                        continue;
                    }
                };
                let (to_server, from_client) = mpsc::unbounded_channel::<serde_json::Value>();
                let (to_client, mut from_server) = mpsc::unbounded_channel::<serde_json::Value>();
                // Given only to search (the PM's design library): what doesn't read
                // is left out of its listing and refused here, before the server.
                let filter = read_only.then(|| std::sync::Arc::new(std::sync::Mutex::new(crate::mcp_gateway::ReadOnly::default())));
                let (from_client, to_client) = match &filter {
                    None => (from_client, to_client),
                    Some(filter) => {
                        // engine → filter → server: what doesn't read is answered here.
                        let (checked_tx, checked_rx) = mpsc::unbounded_channel::<serde_json::Value>();
                        let (outgoing, answers) = (filter.clone(), to_client.clone());
                        let mut asked = from_client;
                        tokio::spawn(async move {
                            while let Some(message) = asked.recv().await {
                                let verdict = outgoing.lock().map(|mut f| f.outgoing(message)).unwrap_or(Err(serde_json::Value::Null));
                                match verdict {
                                    Ok(message) => drop(checked_tx.send(message)),
                                    Err(serde_json::Value::Null) => {}
                                    Err(answer) => drop(answers.send(answer)),
                                }
                            }
                        });
                        // server → filter → engine: a listing keeps only the tools that read.
                        let (said_tx, mut said_rx) = mpsc::unbounded_channel::<serde_json::Value>();
                        let (incoming, shown) = (filter.clone(), to_client);
                        tokio::spawn(async move {
                            while let Some(message) = said_rx.recv().await {
                                let Ok(message) = incoming.lock().map(|mut f| f.incoming(message)) else { continue };
                                if shown.send(message).is_err() {
                                    break;
                                }
                            }
                        });
                        (checked_rx, said_tx)
                    }
                };
                proxy = Some(to_server);
                let ask: crate::mcp_gateway::Ask = {
                    let (core, open) = (core.clone(), open.clone());
                    std::sync::Arc::new(move |rejected| {
                        let (core, open) = (core.clone(), open.clone());
                        Box::pin(async move { core.mcp_upstream(&open, rejected).await })
                    })
                };
                let tell: crate::mcp_gateway::Tell = {
                    let (core, open) = (core.clone(), open.clone());
                    std::sync::Arc::new(move |seen| core.mcp_seen(&open, seen))
                };
                let on_call: std::sync::Arc<dyn Fn(&str) + Send + Sync> = {
                    let open = open.clone();
                    std::sync::Arc::new(move |tool: &str| crate::daemon_log!("equipe: {}/{} called {}'s tool {tool}", open.squad, open.member, open.server))
                };
                tokio::spawn(crate::mcp_gateway::serve(crate::mcp_gateway::client(), ask, tell, from_client, to_client, on_call));
                let out = out_tx.clone();
                tokio::spawn(async move {
                    while let Some(message) = from_server.recv().await {
                        if out.send(Message::notification(rpc::MCP_PROXY_RECV, rpc::McpProxyMessage { message })).is_err() {
                            break;
                        }
                    }
                });
                let _ = out_tx.send(Message::response(id, true));
            }
            (Some(rpc::MCP_PROXY_SEND), _) => {
                if let (Some(to_server), Some(sent)) = (&proxy, message.params_as::<rpc::McpProxyMessage>()) {
                    let _ = to_server.send(sent.message);
                }
            }
            (Some(rpc::VERSION), Some(id)) => {
                let _ = out_tx.send(Message::response(id, rpc::Version { version: version.clone(), protocol: rpc::PROTOCOL }));
            }
            // Whether anonymous usage events go out, and the person's yes or no to them.
            (Some(rpc::TELEMETRY), Some(id)) => {
                let _ = out_tx.send(Message::response(id, crate::telemetry::status(&home)));
            }
            (Some(rpc::TELEMETRY_SET), Some(id)) => {
                let Some(ask) = message.params_as::<equipe_protocol::telemetry::SetTelemetry>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "telemetry_set needs { on }"));
                    continue;
                };
                let _ = out_tx.send(match crate::telemetry::set(&home, ask.on) {
                    Ok(status) => Message::response(id, status),
                    Err(why) => Message::failure(id, -32000, why),
                });
            }
            // What deleting a squad would give back: folders measured, off the loop.
            (Some(rpc::SQUAD_FOOTPRINT), Some(id)) => {
                let Some(ask) = message.params_as::<rpc::SquadFootprintAsk>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "squad_footprint needs { squad }"));
                    continue;
                };
                let (home, out) = (home.clone(), out_tx.clone());
                tokio::spawn(async move {
                    let looked = tokio::task::spawn_blocking(move || crate::squads::footprint(&home, &ask.squad, FOOTPRINT_FOR)).await;
                    let _ = out.send(match looked {
                        Ok(Ok(footprint)) => Message::response(id, footprint),
                        Ok(Err(why)) => Message::failure(id, -32000, why),
                        Err(_) => Message::failure(id, -32000, "the look at the squad's folders stopped"),
                    });
                });
            }
            // Where a squad's tokens went: its journal read off the loop (`crate::usage`).
            (Some(rpc::USAGE), Some(id)) => {
                let Some(ask) = message.params_as::<rpc::UsageAsk>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "usage needs { squad }"));
                    continue;
                };
                let (home, out) = (home.clone(), out_tx.clone());
                tokio::spawn(async move {
                    let read = tokio::task::spawn_blocking(move || {
                        let until = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                        let since = ask.since.unwrap_or(until.saturating_sub(7 * 24 * 60 * 60));
                        let db = crate::journal::squad_dir(&home, &ask.squad).join("squad.db");
                        let input = crate::usage::read(&db, since, until.saturating_add(1))?;
                        serde_json::to_value(crate::usage::summarize(&input, since, until)).map_err(|e| e.to_string())
                    })
                    .await;
                    let _ = out.send(match read {
                        Ok(Ok(report)) => Message::response(id, report),
                        Ok(Err(why)) => Message::failure(id, -32000, why),
                        Err(_) => Message::failure(id, -32000, "the look at the squad's usage stopped"),
                    });
                });
            }
            // Whether the squad's work is going well and what slows it: worked out in the runtime, kept a few seconds.
            (Some(rpc::SQUAD_STATUS), Some(id)) => {
                let Some(ask) = message.params_as::<equipe_protocol::status::StatusAsk>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "squad_status needs { squad }"));
                    continue;
                };
                let (core, out) = (core.clone(), out_tx.clone());
                tokio::spawn(async move {
                    let _ = out.send(match core.squad_status(ask).await {
                        Ok(status) => Message::response(id, status),
                        Err(why) => Message::failure(id, -32000, why),
                    });
                });
            }
            // A squad's turns and its members' own doing, after a cursor: its journal read off the loop, read-only (`crate::journal_read`).
            (Some(rpc::JOURNAL_TURNS), Some(id)) => {
                let Some(ask) = message.params_as::<rpc::JournalTurnsAsk>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "journal_turns needs { squad }"));
                    continue;
                };
                let (home, out) = (home.clone(), out_tx.clone());
                tokio::spawn(async move {
                    let read = tokio::task::spawn_blocking(move || crate::journal_read::turns_of(&home, &ask)).await;
                    let _ = out.send(match read {
                        Ok(Ok(turns)) => Message::response(id, turns),
                        Ok(Err(why)) => Message::failure(id, -32000, why),
                        Err(_) => Message::failure(id, -32000, "the look at the squad's turns stopped"),
                    });
                });
            }
            (Some(rpc::JOURNAL_AUDIT), Some(id)) => {
                let Some(ask) = message.params_as::<rpc::JournalAuditAsk>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "journal_audit needs { squad }"));
                    continue;
                };
                let (home, out) = (home.clone(), out_tx.clone());
                tokio::spawn(async move {
                    let read = tokio::task::spawn_blocking(move || crate::journal_read::audit_of(&home, &ask)).await;
                    let _ = out.send(match read {
                        Ok(Ok(audit)) => Message::response(id, audit),
                        Ok(Err(why)) => Message::failure(id, -32000, why),
                        Err(_) => Message::failure(id, -32000, "the look at the squad's journal stopped"),
                    });
                });
            }
            (Some(rpc::SQUADS), Some(id)) => {
                let home = home.clone();
                let squads = tokio::task::spawn_blocking(move || squads(&home)).await.unwrap_or_default();
                let _ = out_tx.send(Message::response(id, squads));
            }
            (Some(rpc::UPLOAD), Some(id)) => {
                let Some(upload) = message.params_as::<rpc::Upload>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "upload needs { name, data }"));
                    continue;
                };
                let home = home.clone();
                let out = out_tx.clone();
                tokio::spawn(async move {
                    let saved = tokio::task::spawn_blocking(move || save_upload(&home, &upload)).await;
                    let _ = out.send(match saved {
                        Ok(Ok(path)) => Message::response(id, rpc::Uploaded { path }),
                        Ok(Err(why)) => Message::failure(id, -32000, why),
                        Err(_) => Message::failure(id, -32000, "the upload failed"),
                    });
                });
            }
            (Some(rpc::READ_UPLOAD), Some(id)) => {
                // Only a screen that said hello: what it may see was sent on this squad's behalf.
                if forwarder.is_none() {
                    let _ = out_tx.send(Message::failure(id, -32002, "say hello first"));
                    continue;
                }
                let Some(ask) = message.params_as::<rpc::ReadUpload>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "read_upload needs { path }"));
                    continue;
                };
                let home = home.clone();
                let out = out_tx.clone();
                tokio::spawn(async move {
                    let read = tokio::task::spawn_blocking(move || read_upload(&home, &ask)).await;
                    let _ = out.send(match read {
                        Ok(Ok(read)) => Message::response(id, read),
                        Ok(Err(why)) => Message::failure(id, -32000, why),
                        Err(_) => Message::failure(id, -32000, "the file couldn't be read"),
                    });
                });
            }
            (Some(rpc::READ_IMAGE), Some(id)) => {
                // A picture of the squad this screen follows, and of no other.
                let Some(ask) = message.params_as::<rpc::ReadImage>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "read_image needs { squad, path }"));
                    continue;
                };
                if followed.as_deref() != Some(ask.squad.as_str()) {
                    let _ = out_tx.send(Message::failure(id, -32002, "say hello to that squad first"));
                    continue;
                }
                let home = home.clone();
                let out = out_tx.clone();
                tokio::spawn(async move {
                    let read = tokio::task::spawn_blocking(move || crate::visuals::serve(&home, &ask, None)).await;
                    let _ = out.send(match read {
                        Ok(Ok(read)) => Message::response(id, read),
                        Ok(Err(why)) => Message::failure(id, -32000, why),
                        Err(_) => Message::failure(id, -32000, "the picture couldn't be read"),
                    });
                });
            }
            (Some(rpc::PROTOTYPE_URL), Some(id)) => {
                // A live prototype a waiting decision of the squad this screen follows names.
                let Some(ask) = message.params_as::<rpc::PrototypeUrl>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "prototype_url needs { squad, path }"));
                    continue;
                };
                if followed.as_deref() != Some(ask.squad.as_str()) || !crate::squads::valid_name(&ask.squad) {
                    let _ = out_tx.send(Message::failure(id, -32002, "say hello to that squad first"));
                    continue;
                }
                let db = crate::journal::squad_dir(&home, &ask.squad).join("squad.db");
                let out = out_tx.clone();
                tokio::spawn(async move {
                    let path = ask.path.clone();
                    let named = tokio::task::spawn_blocking(move || crate::prototype::named(&db, &path)).await.unwrap_or(false);
                    // Else a design session's page a member of the squad showed, served already (`runtime::shown`).
                    let session_page = || crate::prototype::Server::now().and_then(|s| s.address_of(Path::new(&ask.path)));
                    let served = if crate::prototype::is_address(&ask.path) {
                        Err(format!("{} isn't a prototype {} shows", ask.path, ask.squad))
                    } else if named {
                        crate::prototype::url_of(Path::new(&ask.path)).await
                    } else {
                        session_page().ok_or_else(|| format!("{} isn't a prototype {} shows", ask.path, ask.squad))
                    };
                    let _ = out.send(match served {
                        Ok(url) => Message::response(id, rpc::PrototypeServed { url }),
                        Err(why) => Message::failure(id, -32000, why),
                    });
                });
            }
            (Some(rpc::LIST_IMAGES), Some(id)) => {
                // A folder the conversation of the squad this screen follows points at.
                let Some(ask) = message.params_as::<rpc::ListImages>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "list_images needs { squad, folder }"));
                    continue;
                };
                if followed.as_deref() != Some(ask.squad.as_str()) {
                    let _ = out_tx.send(Message::failure(id, -32002, "say hello to that squad first"));
                    continue;
                }
                let home = home.clone();
                let out = out_tx.clone();
                tokio::spawn(async move {
                    let listed = tokio::task::spawn_blocking(move || crate::visuals::list(&home, &ask)).await;
                    let _ = out.send(match listed {
                        Ok(Ok(list)) => Message::response(id, list),
                        Ok(Err(why)) => Message::failure(id, -32000, why),
                        Err(_) => Message::failure(id, -32000, "the folder couldn't be read"),
                    });
                });
            }
            (Some(rpc::DESIGN_STUDIO), Some(id)) => {
                // A ticket's design work, of the squad this screen follows: read from its design folder only.
                let Some(ask) = message.params_as::<equipe_protocol::studio::StudioAsk>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "design_studio needs { squad, ticket }"));
                    continue;
                };
                if followed.as_deref() != Some(ask.squad.as_str()) {
                    let _ = out_tx.send(Message::failure(id, -32002, "say hello to that squad first"));
                    continue;
                }
                let home = home.clone();
                let out = out_tx.clone();
                tokio::spawn(async move {
                    let read = tokio::task::spawn_blocking(move || crate::design::studio::of_ticket(&home, &ask.squad, ask.ticket)).await;
                    let _ = out.send(match read {
                        Ok(Ok(studio)) => Message::response(id, studio),
                        Ok(Err(why)) => Message::failure(id, -32000, why),
                        Err(_) => Message::failure(id, -32000, "the design folder couldn't be read"),
                    });
                });
            }
            (Some(rpc::DESKTOP), Some(id)) => {
                let Some(call) = message.params_as::<ToolCall>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "desktop needs { squad, member, name, arguments }"));
                    continue;
                };
                let core = core.clone();
                let out = out_tx.clone();
                tokio::spawn(async move {
                    // Only as the member whose session it comes from: never another's desktop.
                    let result = match may_act_as(origin, bound_member(&core, origin, peer).await.as_ref(), &call.squad, &call.member) {
                        Ok(()) => core.desktop(call).await,
                        Err(why) => {
                            crate::daemon_log!("equipe: refused {}/{}'s desktop tool {}: {why}", call.squad, call.member, call.name);
                            ToolResult::error(why)
                        }
                    };
                    let _ = out.send(Message::response(id, result));
                });
            }
            (Some(rpc::PHONE), Some(id)) => {
                let Some(call) = message.params_as::<ToolCall>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "phone needs { squad, member, name, arguments }"));
                    continue;
                };
                let core = core.clone();
                let out = out_tx.clone();
                tokio::spawn(async move {
                    // Only as the member whose session it comes from: never another's phone.
                    let result = match may_act_as(origin, bound_member(&core, origin, peer).await.as_ref(), &call.squad, &call.member) {
                        Ok(()) => core.phone(call).await,
                        Err(why) => {
                            crate::daemon_log!("equipe: refused {}/{}'s phone tool {}: {why}", call.squad, call.member, call.name);
                            ToolResult::error(why)
                        }
                    };
                    let _ = out.send(Message::response(id, result));
                });
            }
            (Some(rpc::BUSY), Some(id)) => {
                let _ = out_tx.send(Message::response(id, core.busy().await));
            }
            // How it runs: asked of the process, not the core loop, so a stuck loop still answers.
            (Some(rpc::RUNS), Some(id)) => {
                let out = out_tx.clone();
                tokio::spawn(async move {
                    let runs = tokio::task::spawn_blocking(crate::engine_auth::runs_here).await.unwrap_or_default();
                    let _ = out.send(Message::response(id, runs));
                });
            }
            // The look this screen shows (`crate::looks`): kept for the squad it follows.
            // From the bridge, ahead of the screen's own lines: this one is on another machine.
            (Some(rpc::BRIDGED), None) => bridged = true,
            (Some(rpc::SCREEN_LOOK), None) => {
                if let (Some(squad), Some(look)) = (followed.clone(), message.params_as::<equipe_protocol::look::ScreenLook>()) {
                    let home = home.clone();
                    tokio::task::spawn_blocking(move || {
                        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                        if let Err(why) = crate::looks::report(&home, &squad, look, now) {
                            crate::daemon_log!("equipe: a screen's look wasn't kept: {why}");
                        }
                    });
                }
            }
            // The look of the screen the person used last: what the UI map's real view is shot in.
            (Some(rpc::PERSON_LOOK), Some(id)) => {
                let (home, out) = (home.clone(), out_tx.clone());
                tokio::spawn(async move {
                    let look = tokio::task::spawn_blocking(move || crate::looks::person(&home)).await.ok().flatten();
                    let _ = out.send(Message::response(id, equipe_protocol::look::PersonLook { look }));
                });
            }
            // A look at the disk, and a clean: their own task, a look takes seconds.
            (Some(rpc::DISK), Some(id)) => {
                let (core, out) = (core.clone(), out_tx.clone());
                tokio::spawn(async move {
                    let _ = out.send(match core.disk_report().await {
                        Some(report) => Message::response(id, report),
                        None => Message::failure(id, -32000, "the daemon didn't answer"),
                    });
                });
            }
            (Some(rpc::DISK_CLEAN), Some(id)) => {
                let Some(ask) = message.params_as::<rpc::DiskClean>() else {
                    let _ = out_tx.send(Message::failure(id, -32602, "disk_clean needs { ids }"));
                    continue;
                };
                let (core, out) = (core.clone(), out_tx.clone());
                tokio::spawn(async move {
                    let _ = out.send(match core.disk_clean(ask.ids).await {
                        Some(cleaned) => Message::response(id, cleaned),
                        None => Message::failure(id, -32000, "the daemon didn't answer"),
                    });
                });
            }
            (Some(rpc::BROWSER_WINDOW), Some(id)) => {
                let url: String = message.params_as().unwrap_or_default();
                let _ = out_tx.send(Message::response(id, core.person_window(url).await));
            }
            (Some(rpc::BROWSER_SIGN_IN), Some(id)) => {
                let url: String = message.params_as().unwrap_or_default();
                let _ = out_tx.send(Message::response(id, core.sign_in(url).await));
            }
            (Some(rpc::BROWSER_STREAM), Some(id)) => {
                let hello = message.params_as::<equipe_protocol::stream::StreamHello>().unwrap_or_default();
                let Some(hub) = core.browser_hub().await else {
                    break;
                };
                let _ = out_tx.send(Message::response(id, true));
                stream = Some((hub, hello.quality.unwrap_or(70).clamp(10, 95)));
                break;
            }
            (Some(rpc::SHUTDOWN), Some(id)) => {
                let (ack_tx, ack_rx) = oneshot::channel();
                let _ = stop.send(ack_tx);
                let _ = ack_rx.await;
                let _ = out_tx.send(Message::response(id, "stopped"));
                break;
            }
            // The product's numbers (docs/METRICS.md): each on its own task, a refresh takes seconds.
            // An ad-hoc query is the person's own clients' (a member asks
            // through `metrics_query`, which checks its role).
            (Some(equipe_protocol::metrics::HOGQL), Some(id)) if !origin.person_may() => {
                crate::daemon_log!("equipe: refused metrics.hogql from a member's process");
                let _ = out_tx.send(Message::failure(id, -32000, "ad-hoc metrics queries are the person's; a member uses its metrics_query tool"));
            }
            // The growth loop (docs/GROWTH.md): a run is the person's own clients' to start.
            (Some(method), Some(id)) if method.starts_with("growth.") => {
                if method == equipe_protocol::growth::RUN && !origin.person_may() {
                    let _ = out_tx.send(Message::failure(id, -32000, "a growth run is the person's to start"));
                    continue;
                }
                let (core, out, method) = (core.clone(), out_tx.clone(), method.to_owned());
                let params = message.params.clone().unwrap_or(serde_json::Value::Null);
                tokio::spawn(async move {
                    let _ = out.send(match core.growth(&method, params).await {
                        Ok(result) => Message::response(id, result),
                        Err((code, why)) => Message::failure(id, code, why),
                    });
                });
            }
            // The sprint loop (docs/SPRINTS.md): ending a sprint and its settings are the person's own clients'.
            (Some(method), Some(id)) if method.starts_with("sprint.") => {
                if method != equipe_protocol::sprint::GET && !origin.person_may() {
                    let _ = out_tx.send(Message::failure(id, -32000, "the sprint loop's settings and ending a sprint are the person's"));
                    continue;
                }
                let (core, out, method) = (core.clone(), out_tx.clone(), method.to_owned());
                let params = message.params.clone().unwrap_or(serde_json::Value::Null);
                tokio::spawn(async move {
                    let _ = out.send(match core.sprint(&method, params).await {
                        Ok(result) => Message::response(id, result),
                        Err((code, why)) => Message::failure(id, code, why),
                    });
                });
            }
            (Some(method), Some(id)) if method.starts_with("metrics.") => {
                let (metrics, out, method) = (metrics.clone(), out_tx.clone(), method.to_owned());
                let params = message.params.clone().unwrap_or(serde_json::Value::Null);
                tokio::spawn(async move {
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                    let answered = metrics.call(&method, params, now).await;
                    // A new connection, or new keys: its first numbers, right after.
                    if method == equipe_protocol::metrics::CONNECT
                        && let Ok(connection) = &answered
                        && let Some(id) = connection.get("id").and_then(serde_json::Value::as_str)
                    {
                        let (metrics, id) = (metrics.clone(), id.to_owned());
                        tokio::spawn(async move {
                            let today = crate::metrics::day_of(&crate::routines::Local, now);
                            metrics.refresh_one(&id, now, today).await;
                        });
                    }
                    let _ = out.send(match answered {
                        Ok(result) => Message::response(id, result),
                        Err(e) => Message::failure(id, e.code, e.message),
                    });
                });
            }
            (Some(_), Some(id)) => {
                let _ = out_tx.send(Message::failure(id, -32601, "unknown method"));
            }
            _ => {}
        }
    }
    // The screen left. Its agents keep working; only its view goes away.
    drop(seat);
    if let Some(forwarder) = forwarder {
        forwarder.abort();
    }
    if let Some(hub) = panel_screen {
        hub.screen(false);
    }
    if let Some(hub) = view_screen {
        hub.web_view(false);
    }
    // Its line to the phone link closes, and any code it had open with it.
    drop(pairing);
    drop(out_tx);
    let writer = writer_task.await;
    if let (Some((hub, quality)), Ok(writer)) = (stream, writer) {
        serve_stream(lines.into_inner(), writer, hub, quality).await;
    }
}

/// How long a connection from under an engine waits for that engine's start
/// to reach the runtime, and how often it looks: the engine starts its MCP
/// servers moments after it is spawned, and its pid is told meanwhile.
const ENGINE_KNOWN_WAIT: Duration = Duration::from_secs(10);
const ENGINE_KNOWN_EVERY: Duration = Duration::from_millis(100);

/// The member session a connection from `peer` is bound to: for a member's
/// process (a daemon descendant), the session whose turn runs as the engine
/// it is under ([`crate::origin::engine`]); `None` for anything else, or an
/// engine no member's turn runs as.
async fn bound_member(core: &Handle, origin: crate::origin::Origin, peer: Option<u32>) -> Option<equipe_protocol::MemberRef> {
    if origin != crate::origin::Origin::Member {
        return None;
    }
    let engine = crate::origin::engine(peer)?;
    let until = tokio::time::Instant::now() + ENGINE_KNOWN_WAIT;
    // The loop is asked once at a time; the turn's own note is looked at
    // meanwhile — it doesn't wait on the loop, which may be busy with a long
    // step (a merge) just as a fresh conversation's engine starts.
    let mut asked = Box::pin(core.engine_member(engine));
    loop {
        if let Some(member) = crate::engine_bind::member_of(engine) {
            return Some(member);
        }
        tokio::select! {
            answer = &mut asked => {
                if let Some(member) = answer.or_else(|| crate::engine_bind::member_of(engine)) {
                    return Some(member);
                }
                if tokio::time::Instant::now() >= until {
                    return None;
                }
                tokio::time::sleep(ENGINE_KNOWN_EVERY).await;
                asked = Box::pin(core.engine_member(engine));
            }
            _ = tokio::time::sleep(ENGINE_KNOWN_EVERY) => {
                if tokio::time::Instant::now() >= until {
                    return crate::engine_bind::member_of(engine);
                }
            }
        }
    }
}

/// Whether a connection from `origin`, bound to the member session `bound`,
/// may act as `member` of `squad` — use that member's board, desktop, phone
/// or outside MCP servers. The name in the request is only a claim: a
/// member's process acts only as the member whose engine it runs under. The
/// person's own clients and the daemon's self-connections aren't a member's
/// session and act as they say; a peer that couldn't be told apart is
/// refused (fail closed).
fn may_act_as(origin: crate::origin::Origin, bound: Option<&equipe_protocol::MemberRef>, squad: &str, member: &str) -> Result<(), String> {
    use crate::origin::Origin;
    match (origin, bound) {
        (Origin::Daemon | Origin::Person, _) => Ok(()),
        (Origin::Member, Some(b)) if b.squad == squad && b.member == member => Ok(()),
        (Origin::Member, Some(b)) => Err(format!("this connection comes from {}/{}'s session; it can't act as {squad}/{member}", b.squad, b.member)),
        (Origin::Member, None) => Err(format!("this connection doesn't come from a turn equipe runs for {squad}/{member}")),
        (Origin::Unknown, _) => Err("equipe couldn't tell which session this connection comes from".to_owned()),
    }
}

/// A browser panel's stream (`equipe_protocol::stream`): frames of the page it
/// watches, as fast as it draws them and no faster than it asks; its input,
/// straight to the page.
async fn serve_stream<R>(mut reader: R, mut writer: OwnedWriteHalf, hub: std::sync::Arc<crate::browser::Hub>, quality: u8)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    use equipe_protocol::stream::{self, Pacer, StreamIn};
    use tokio::io::AsyncReadExt as _;

    hub.panel(true);
    let watcher = hub.watcher();
    let mut frames = hub.frames();
    let (in_tx, mut incoming) = mpsc::unbounded_channel::<StreamIn>();
    let read = tokio::spawn(async move {
        let mut decoder = stream::Decoder::default();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = match reader.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            decoder.push(&buf[..n]);
            loop {
                match decoder.message() {
                    Ok(Some((stream::JSON, payload))) => {
                        if let Ok(message) = serde_json::from_slice::<StreamIn>(&payload)
                            && in_tx.send(message).is_err()
                        {
                            return;
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => return,
                }
            }
        }
    });
    let mut pacer = Pacer::new(30);
    let mut watching: Option<u64> = None;
    let mut wake: Option<tokio::time::Instant> = None;
    loop {
        let nap = async {
            match wake {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            message = incoming.recv() => match message {
                None => break,
                Some(StreamIn::Watch { page, fps, max_w, max_h, fit }) => {
                    watching = Some(page);
                    pacer.watch(fps);
                    // The box it is shown in: the page is laid out at it — the largest
                    // any panel shows it in — whoever drives it.
                    let fit = fit.filter(|f| f.w >= 64 && f.h >= 64).map(|fit| {
                        let dpr = if fit.dpr.is_finite() { fit.dpr.clamp(1., 4.) } else { 2. };
                        (page, crate::browser::Fit { w: fit.w.min(4096), h: fit.h.min(4096), dpr })
                    });
                    hub.fit(watcher, fit);
                    hub.watch(watcher, crate::browser::Want { page, fps: fps.clamp(1, 60), max_w: max_w.clamp(64, 4096), max_h: max_h.clamp(64, 4096), quality });
                }
                Some(StreamIn::Unwatch) => {
                    watching = None;
                    hub.fit(watcher, None);
                    hub.unwatch(watcher);
                }
                Some(StreamIn::Credit { n }) => pacer.credit(n),
                Some(StreamIn::Input { page, ev }) => {
                    hub.op(&serde_json::json!({ "op": "input", "page": page, "ev": ev }));
                }
            },
            changed = frames.changed() => if changed.is_err() { break },
            () = nap => {}
        }
        wake = None;
        let Some(page) = watching else { continue };
        let Some(frame) = hub.latest(page) else { continue };
        match pacer.take(page, frame.header.seq, std::time::Instant::now()) {
            Ok(true) => {
                let message = stream::encode(stream::FRAME, &stream::frame_payload(&frame.header, &frame.jpeg));
                if writer.write_all(&message).await.is_err() {
                    break;
                }
            }
            Ok(false) => {}
            Err(wait) => wake = Some(tokio::time::Instant::now() + wait),
        }
    }
    hub.unwatch(watcher);
    hub.panel(false);
    read.abort();
}

fn squads(home: &Path) -> rpc::Squads {
    let squads = crate::squads::list(home)
        .into_iter()
        .map(|s| rpc::SquadEntry { home: crate::squad_home::path(home, &s.name), name: s.name, projects: s.projects })
        .collect();
    rpc::Squads { squads, last: crate::squads::default_squad(home) }
}

/// An `upload` line carries at most this much (≈ 30 MB of file); bigger
/// files come over their own channel (`equipe receive`).
const UPLOAD_MAX: usize = 40 << 20;
/// What `equipe receive` takes at most.
pub const RECEIVE_MAX: u64 = 2 << 30;
/// Uploads no sent message keeps are swept this long after they came, when
/// another arrives.
pub const UPLOAD_KEEP: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);
const IMAGE_KINDS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

/// Where uploads are kept on this machine.
pub fn uploads_dir(home: &Path) -> PathBuf {
    home.join("uploads")
}

/// The stem and extension an upload is kept under: the extension lowercased,
/// the stem reduced to letters, digits, `-` and `_` (no folders, no dots) —
/// or why `kind` doesn't take that name.
pub fn upload_name(name: &str, kind: Option<rpc::UploadKind>) -> Result<(String, String), String> {
    use rpc::UploadKind as K;
    let path = Path::new(name.rsplit(['/', '\\']).next().unwrap_or(name));
    let ext: String = path.extension().and_then(|e| e.to_str()).unwrap_or("").chars().filter(char::is_ascii_alphanumeric).take(10).collect::<String>().to_ascii_lowercase();
    match kind {
        None | Some(K::Image) if !IMAGE_KINDS.contains(&ext.as_str()) => {
            return Err(format!("only images can be uploaded ({})", IMAGE_KINDS.join(", ")));
        }
        Some(K::Pdf) if ext != "pdf" => return Err("a PDF has to end in .pdf".into()),
        _ => {}
    }
    let mut stem = String::new();
    for c in path.file_stem().and_then(|s| s.to_str()).unwrap_or("").chars() {
        let c = if c.is_alphanumeric() || c == '_' { c } else { '-' };
        if !(c == '-' && (stem.is_empty() || stem.ends_with('-'))) {
            stem.push(c);
        }
        if stem.chars().count() >= 48 {
            break;
        }
    }
    let stem = stem.trim_end_matches('-').to_owned();
    Ok((if stem.is_empty() { "upload".into() } else { stem }, ext))
}

/// Sweep, as of `now`, the uploads no sent message keeps (a draft given up)
/// that are older than [`UPLOAD_KEEP`]: what a sent message attached stays
/// until the person removes it (`crate::kept`). How many went.
pub fn sweep_uploads(home: &Path, now: std::time::SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(uploads_dir(home)) else { return 0 };
    let kept = crate::kept::names(home);
    let mut swept = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let old = meta.modified().ok().and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age > UPLOAD_KEEP);
        if old && !meta.is_dir() && !kept.contains(entry.file_name().to_string_lossy().as_ref()) && std::fs::remove_file(entry.path()).is_ok() {
            swept += 1;
        }
    }
    swept
}

/// A new file under `<home>/uploads` (0600 in a 0700 folder) for `name`,
/// named by equipe — `<stamp>-<stem>.<ext>`, never a folder of the screen's
/// choosing — and old drafts swept while there ([`sweep_uploads`]).
pub fn create_upload(home: &Path, name: &str, kind: Option<rpc::UploadKind>) -> Result<(std::fs::File, PathBuf), String> {
    let (stem, ext) = upload_name(name, kind)?;
    let dir = uploads_dir(home);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    restrict(&dir, 0o700).map_err(|e| e.to_string())?;
    sweep_uploads(home, std::time::SystemTime::now());
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
    let dot = if ext.is_empty() { String::new() } else { format!(".{ext}") };
    for n in 0.. {
        let again = if n == 0 { String::new() } else { format!("-{n}") };
        let path = dir.join(format!("{stamp}-{stem}{again}{dot}"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        { use std::os::unix::fs::OpenOptionsExt as _; options.mode(0o600); }
        match options.open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    unreachable!("some name is free")
}

/// Keep an `upload` line's file.
fn save_upload(home: &Path, upload: &rpc::Upload) -> Result<PathBuf, String> {
    use base64::Engine as _;
    use std::io::Write as _;
    upload_name(&upload.name, upload.kind)?;
    if upload.data.len() > UPLOAD_MAX / 3 * 4 + 4 {
        return Err("the file is too big to send this way".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(upload.data.trim()).map_err(|_| "the file isn't base64".to_owned())?;
    let (mut file, path) = create_upload(home, &upload.name, upload.kind)?;
    if let Err(e) = file.write_all(&bytes) {
        let _ = std::fs::remove_file(&path);
        return Err(e.to_string());
    }
    Ok(path)
}

/// The tag a kept attachment goes into a message as: `[image: p]`, `[pdf: p]`,
/// `[video: p]`, `[audio: p]`, `[file: p]`.
fn attachment_tag(kind: rpc::UploadKind, mime: &str, path: &Path) -> String {
    let word = match kind {
        rpc::UploadKind::Image => "image",
        rpc::UploadKind::Pdf => "pdf",
        rpc::UploadKind::Video => "video",
        rpc::UploadKind::File if mime.starts_with("audio/") => "audio",
        rpc::UploadKind::File => "file",
    };
    format!("[{word}: {}]", path.display())
}

/// What an inline attachment is kept as: its kind, and the name it is kept
/// under (an image or PDF whose name doesn't say so gets the extension its
/// media type has). Only the name's last part counts — never a folder.
fn attachment_kind(name: &str, mime: &str) -> (rpc::UploadKind, String) {
    use rpc::UploadKind as K;
    let mime = mime.trim().to_ascii_lowercase();
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    let base = if base.is_empty() || base == "." || base == ".." { "attachment" } else { base };
    let ext = Path::new(base).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let image_ext = match mime.as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    };
    if IMAGE_KINDS.contains(&ext.as_str()) && (mime.is_empty() || mime.starts_with("image/")) {
        return (K::Image, base.to_owned());
    }
    if let Some(want) = image_ext {
        return (K::Image, format!("{base}.{want}"));
    }
    if mime == "application/pdf" || (mime.is_empty() && ext == "pdf") {
        return (K::Pdf, if ext == "pdf" { base.to_owned() } else { format!("{base}.pdf") });
    }
    if mime.starts_with("video/") {
        return (K::Video, base.to_owned());
    }
    (K::File, base.to_owned())
}

/// Keep what a `say` carried inline, each under `<home>/uploads` by the same
/// rules as an `upload`; the tag of each, for the message to name it by. At
/// most [`equipe_protocol::ATTACHMENTS_MAX`] files of at most
/// [`equipe_protocol::ATTACHMENT_MAX_BYTES`] — more, or one too big or not
/// base64, keeps nothing.
pub fn keep_attachments(home: &Path, attachments: &[equipe_protocol::Attachment]) -> Result<Vec<String>, String> {
    use base64::Engine as _;
    use std::io::Write as _;
    use equipe_protocol::{ATTACHMENTS_MAX, ATTACHMENT_MAX_BYTES};
    if attachments.len() > ATTACHMENTS_MAX {
        return Err(format!("at most {ATTACHMENTS_MAX} files can go with a message"));
    }
    let mut decoded = Vec::with_capacity(attachments.len());
    for a in attachments {
        let label = if a.name.trim().is_empty() { "a file" } else { a.name.trim() };
        if a.data_base64.len() > ATTACHMENT_MAX_BYTES / 3 * 4 + 8 {
            return Err(format!("{label} is bigger than {} MB", ATTACHMENT_MAX_BYTES >> 20));
        }
        let bytes = base64::engine::general_purpose::STANDARD.decode(a.data_base64.trim()).map_err(|_| format!("{label} isn't base64"))?;
        if bytes.len() > ATTACHMENT_MAX_BYTES {
            return Err(format!("{label} is bigger than {} MB", ATTACHMENT_MAX_BYTES >> 20));
        }
        decoded.push(bytes);
    }
    let mut saved: Vec<PathBuf> = Vec::new();
    let mut tags = Vec::new();
    for (a, bytes) in attachments.iter().zip(decoded) {
        let (kind, name) = attachment_kind(&a.name, &a.mime);
        let kept = create_upload(home, &name, Some(kind)).and_then(|(mut file, path)| match file.write_all(&bytes) {
            Ok(()) => Ok(path),
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                Err(e.to_string())
            }
        });
        match kept {
            Ok(path) => {
                tags.push(attachment_tag(kind, &a.mime.to_ascii_lowercase(), &path));
                saved.push(path);
            }
            Err(why) => {
                for path in saved {
                    let _ = std::fs::remove_file(path);
                }
                return Err(why);
            }
        }
    }
    Ok(tags)
}

/// Keep exactly `size` bytes read from `from` (`equipe receive`, a big file
/// streamed over SSH). Anything short of `size` keeps nothing.
pub fn receive_upload(home: &Path, name: &str, kind: Option<rpc::UploadKind>, size: u64, from: impl io::Read) -> Result<PathBuf, String> {
    if size > RECEIVE_MAX {
        return Err(format!("the file is bigger than {} GB", RECEIVE_MAX >> 30));
    }
    let (mut file, path) = create_upload(home, name, kind)?;
    let copied = io::copy(&mut from.take(size), &mut file);
    match copied {
        Ok(n) if n == size => Ok(path),
        Ok(n) => {
            let _ = std::fs::remove_file(&path);
            Err(format!("the file ended after {n} of {size} bytes"))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            Err(e.to_string())
        }
    }
}

/// The most `read_upload` gives back: a picture is at most 8 MB once a screen
/// made it ready, a video's frames far less.
pub const READ_UPLOAD_MAX: u64 = 12 << 20;

/// `path`, when it is a file of this machine's uploads — and nothing else: no
/// `..`, not a link, not in a folder under it, not reached through a link out
/// of it. What a screen asks back is only what screens put there.
pub fn upload_file(home: &Path, path: &Path) -> Result<PathBuf, String> {
    use std::path::Component;
    let refused = || "not an upload".to_owned();
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
        return Err(refused());
    }
    let meta = std::fs::symlink_metadata(path).map_err(|_| "the file is gone".to_owned())?;
    if !meta.file_type().is_file() {
        return Err(refused());
    }
    let dir = std::fs::canonicalize(uploads_dir(home)).map_err(|_| refused())?;
    let real = std::fs::canonicalize(path).map_err(|_| refused())?;
    if real.parent() != Some(dir.as_path()) {
        return Err(refused());
    }
    Ok(real)
}

/// Answer a `read_upload`: the file's size, and its bytes unless only the
/// size was asked; one bigger than [`READ_UPLOAD_MAX`] is refused.
pub fn read_upload(home: &Path, ask: &rpc::ReadUpload) -> Result<rpc::UploadRead, String> {
    use base64::Engine as _;
    use io::Read as _;
    let path = upload_file(home, &ask.path)?;
    let mut file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    if ask.size_only {
        return Ok(rpc::UploadRead { size, data: None });
    }
    let too_big = || format!("the file is bigger than {} MB", READ_UPLOAD_MAX >> 20);
    if size > READ_UPLOAD_MAX {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    file.by_ref().take(READ_UPLOAD_MAX + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > READ_UPLOAD_MAX {
        return Err(too_big());
    }
    Ok(rpc::UploadRead { size: bytes.len() as u64, data: Some(base64::engine::general_purpose::STANDARD.encode(&bytes)) })
}

/// Where a split [`Client`] sends its commands.
#[derive(Clone)]
pub struct Commands(UnboundedSender<Message>);

impl Commands {
    pub fn send(&self, command: Command) {
        let _ = self.0.send(Message::command(&command));
    }
}

/// A screen's side of the socket.
pub struct Client {
    commands: UnboundedSender<Message>,
    events: UnboundedReceiver<Event>,
}

impl Client {
    /// Attach to the daemon and follow `squad`. Returns the daemon's greeting,
    /// with the squad's snapshot.
    pub async fn connect(socket: &Path, version: &str, squad: &str) -> io::Result<(Self, Hello)> {
        Self::connect_in(socket, version, squad, None).await
    }

    /// [`Client::connect`], saying the screen speaks `lang`: what the daemon
    /// says to the person is in it from now on.
    pub async fn connect_in(socket: &Path, version: &str, squad: &str, lang: Option<crate::i18n::Lang>) -> io::Result<(Self, Hello)> {
        Self::connect_from(socket, version, squad, lang, false).await
    }

    /// [`Client::connect_in`], saying whether the screen is on another
    /// machine than the daemon (`remote`: a terminal over SSH).
    pub async fn connect_from(socket: &Path, version: &str, squad: &str, lang: Option<crate::i18n::Lang>, remote: bool) -> io::Result<(Self, Hello)> {
        Self::attach(socket, HelloParams { version: version.to_owned(), squad: squad.to_owned(), lang: lang.map(|l| l.code().to_owned()), browser_panel: false, phone: false, web_view: false, runs: false, remote }).await
    }

    /// [`Client::connect`] for a phone, through the relay: what the person
    /// sends from it reaches members marked as sent from a phone.
    pub async fn connect_phone(socket: &Path, version: &str, squad: &str) -> io::Result<(Self, Hello)> {
        Self::attach(socket, HelloParams { version: version.to_owned(), squad: squad.to_owned(), lang: None, browser_panel: false, phone: true, web_view: false, runs: false, remote: false }).await
    }

    async fn attach(socket: &Path, params: HelloParams) -> io::Result<(Self, Hello)> {
        let stream = connect(socket).await?;
        let (reader, mut writer) = stream.into_split();
        let hello = Message::request(1, rpc::HELLO, params);
        write_line(&mut writer, &hello).await?;

        let mut lines = BufReader::new(reader).lines();
        let greeting = loop {
            let line = lines
                .next_line()
                .await?
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "the daemon closed the connection"))?;
            let message = Message::from_line(&line).map_err(io::Error::other)?;
            if message.id == Some(1) {
                break message
                    .result_as::<Hello>()
                    .ok_or_else(|| io::Error::other("the daemon refused the hello"))?;
            }
        };

        let (evt_tx, evt_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(message) = Message::from_line(&line)
                    && message.method.as_deref() == Some(rpc::EVENT)
                    && let Some(event) = message.params_as::<Event>()
                    && evt_tx.send(event).is_err()
                {
                    break;
                }
            }
        });
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Message>();
        tokio::spawn(async move {
            while let Some(message) = cmd_rx.recv().await {
                if write_line(&mut writer, &message).await.is_err() {
                    break;
                }
            }
        });
        Ok((Self { commands: cmd_tx, events: evt_rx }, greeting))
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(Message::command(&command));
    }

    /// Its two directions apart: a sender to keep (and clone), and the events.
    pub fn split(self) -> (Commands, UnboundedReceiver<Event>) {
        (Commands(self.commands), self.events)
    }

    /// The next event, or `None` once the daemon is gone.
    pub async fn next_event(&mut self) -> Option<Event> {
        self.events.recv().await
    }

    /// An event already waiting, without waiting for one.
    pub fn try_event(&mut self) -> Option<Event> {
        self.events.try_recv().ok()
    }
}

/// Ask the daemon at `socket` to stop. Its open sessions stay journaled and
/// resume when it starts again. `Ok(false)` when no daemon was running.
pub async fn shutdown(socket: &Path) -> io::Result<bool> {
    let Ok(stream) = connect(socket).await else {
        return Ok(false);
    };
    let (reader, mut writer) = stream.into_split();
    write_line(&mut writer, &Message::request(1, rpc::SHUTDOWN, ())).await?;
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        if Message::from_line(&line).map(|m| m.id == Some(1)).unwrap_or(false) {
            return Ok(true);
        }
    }
    Ok(true)
}

/// What the daemon at `socket` is in the middle of; `None` when none answers.
pub async fn busy(socket: &Path) -> io::Result<Option<rpc::Busy>> {
    let Ok(stream) = connect(socket).await else {
        return Ok(None);
    };
    let (reader, mut writer) = stream.into_split();
    write_line(&mut writer, &Message::request(1, rpc::BUSY, ())).await?;
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(message) = Message::from_line(&line) else {
            continue;
        };
        if message.id == Some(1) {
            return Ok(message.result_as::<rpc::Busy>());
        }
    }
    Ok(None)
}

/// How the daemon at `socket` runs, as it tells it; `None` when none answers
/// (or it is older than `runs`).
pub async fn runs(socket: &Path) -> Option<rpc::Runs> {
    ask_once(socket, rpc::RUNS, ()).await.ok().flatten()
}

/// What uses the disk, as the daemon at `socket` looks at it; `None` when
/// none answers.
pub async fn disk_report(socket: &Path) -> io::Result<Option<crate::disk::DiskReport>> {
    ask_once(socket, rpc::DISK, ()).await
}

/// Have the daemon at `socket` give back these items of its look.
pub async fn disk_clean(socket: &Path, ids: Vec<String>) -> io::Result<Option<crate::disk::DiskCleaned>> {
    ask_once(socket, rpc::DISK_CLEAN, rpc::DiskClean { ids }).await
}

/// One ad-hoc read-only query through a squad's connection, asked of the
/// daemon at `socket` (`metrics.hogql`); `None` when none answers.
pub async fn metrics_hogql(socket: &Path, p: &equipe_protocol::metrics::HogqlParams) -> io::Result<Option<equipe_protocol::metrics::HogqlResult>> {
    ask_once(socket, equipe_protocol::metrics::HOGQL, p).await
}

/// A `growth.*` request of the daemon at `socket` (docs/GROWTH.md); `None`
/// when none answers.
pub async fn growth(socket: &Path, method: &str, p: &equipe_protocol::growth::GrowthParams) -> io::Result<Option<serde_json::Value>> {
    ask_once(socket, method, p).await
}

/// A `sprint.*` request of the daemon at `socket` (docs/SPRINTS.md); `None`
/// when none answers.
pub async fn sprint<P: serde::Serialize>(socket: &Path, method: &str, p: &P) -> io::Result<Option<serde_json::Value>> {
    ask_once(socket, method, p).await
}

/// One request to the daemon at `socket`, and its answer.
async fn ask_once<P: serde::Serialize, R: serde::de::DeserializeOwned>(socket: &Path, method: &str, params: P) -> io::Result<Option<R>> {
    let Ok(stream) = connect(socket).await else {
        return Ok(None);
    };
    let (reader, mut writer) = stream.into_split();
    write_line(&mut writer, &Message::request(1, method, params)).await?;
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(message) = Message::from_line(&line) else {
            continue;
        };
        if message.id == Some(1) {
            if let Some(error) = message.error {
                return Err(io::Error::other(error.message));
            }
            return Ok(message.result_as::<R>());
        }
    }
    Ok(None)
}

/// Call a member's board tool on the daemon at `socket` — what `equipe mcp`
/// does for each call its engine makes.
pub async fn call_tool(socket: &Path, call: &ToolCall) -> io::Result<ToolResult> {
    call_on(socket, rpc::TOOL, call).await
}

/// Call a member's desktop tool through the daemon at `socket`.
pub async fn call_desktop(socket: &Path, call: &ToolCall) -> io::Result<ToolResult> {
    call_on(socket, rpc::DESKTOP, call).await
}

/// Call a member's phone tool through the daemon at `socket`.
pub async fn call_phone(socket: &Path, call: &ToolCall) -> io::Result<ToolResult> {
    call_on(socket, rpc::PHONE, call).await
}

async fn call_on(socket: &Path, method: &str, call: &ToolCall) -> io::Result<ToolResult> {
    let stream = connect(socket).await?;
    let (reader, mut writer) = stream.into_split();
    write_line(&mut writer, &Message::request(1, method, call)).await?;
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(message) = Message::from_line(&line) else {
            continue;
        };
        if message.id != Some(1) {
            continue;
        }
        if let Some(error) = message.error {
            return Ok(ToolResult { text: error.message, is_error: true, image: None });
        }
        return message.result_as::<ToolResult>().ok_or_else(|| io::Error::other("the daemon answered something unexpected"));
    }
    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the daemon closed the connection"))
}

/// Open a window for the person in the members' shared Chrome, at `url`.
/// `Ok(false)` when no daemon answers or members use a Chrome each.
pub async fn person_window(socket: &Path, url: &str) -> io::Result<bool> {
    let Ok(stream) = connect(socket).await else {
        return Ok(false);
    };
    let (reader, mut writer) = stream.into_split();
    write_line(&mut writer, &Message::request(1, rpc::BROWSER_WINDOW, url)).await?;
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(message) = Message::from_line(&line) else {
            continue;
        };
        if message.id == Some(1) {
            return Ok(message.result_as::<bool>().unwrap_or(false));
        }
    }
    Ok(false)
}

/// Sign in to `url` in equipe's own browser, where the person is — the
/// panel of an attached app, else the separate Chrome window — as the app's
/// "Sign in to a site" does. `Ok(None)` when no daemon answers, it is older
/// than the method, or it has no browser to open.
pub async fn sign_in(socket: &Path, url: &str) -> io::Result<Option<rpc::BrowserSignInOpened>> {
    let Ok(stream) = connect(socket).await else {
        return Ok(None);
    };
    let (reader, mut writer) = stream.into_split();
    write_line(&mut writer, &Message::request(1, rpc::BROWSER_SIGN_IN, url)).await?;
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(message) = Message::from_line(&line) else {
            continue;
        };
        if message.id == Some(1) {
            return Ok(message.result_as::<rpc::BrowserSignInOpened>().filter(|o| o.opened));
        }
    }
    Ok(None)
}

/// Which daemon answers at `socket`: `Ok(None)` when it is older than the
/// `version` method.
pub async fn version(socket: &Path) -> io::Result<Option<rpc::Version>> {
    let stream = connect(socket).await?;
    let (reader, mut writer) = stream.into_split();
    write_line(&mut writer, &Message::request(1, rpc::VERSION, ())).await?;
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(message) = Message::from_line(&line) else {
            continue;
        };
        if message.id == Some(1) {
            return Ok(message.result_as::<rpc::Version>());
        }
    }
    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the daemon closed the connection"))
}

/// Whether a daemon answers at `socket`.
pub async fn is_running(socket: &Path) -> bool {
    connect(socket).await.is_ok()
}

/// The process listening at `socket`, as the system tells it — to stop a
/// daemon that no longer answers.
pub async fn daemon_pid(socket: &Path) -> Option<u32> {
    let stream = connect(socket).await.ok()?;
    peer_pid(&stream).filter(|pid| *pid > 1)
}

#[cfg(unix)]
fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let pid = stream.peer_cred().ok()?.pid()?;
    u32::try_from(pid).ok()
}

// The TCP compatibility listener is only a compile-time bridge. T-514
// replaces it with named pipes and their client-process identity.
#[cfg(windows)]
fn peer_pid(_stream: &UnixStream) -> Option<u32> {
    None
}

#[cfg(test)]
mod binding_tests {
    use super::*;
    use crate::origin::Origin;
    use equipe_protocol::MemberRef;

    fn dana() -> MemberRef {
        MemberRef { squad: "acme".into(), member: "dana".into() }
    }

    #[test]
    fn a_member_session_acts_as_its_own_member() {
        assert_eq!(may_act_as(Origin::Member, Some(&dana()), "acme", "dana"), Ok(()));
    }

    #[test]
    fn a_member_session_claiming_another_member_is_refused() {
        let refused = may_act_as(Origin::Member, Some(&dana()), "acme", "lee").unwrap_err();
        assert!(refused.contains("acme/dana") && refused.contains("acme/lee"), "{refused}");
        // The same name in another squad is another member.
        assert!(may_act_as(Origin::Member, Some(&dana()), "other", "dana").is_err());
    }

    #[test]
    fn a_members_process_under_no_known_turn_is_refused() {
        assert!(may_act_as(Origin::Member, None, "acme", "dana").is_err());
        assert!(may_act_as(Origin::Unknown, None, "acme", "dana").is_err());
        assert!(may_act_as(Origin::Unknown, Some(&dana()), "acme", "dana").is_err());
    }

    #[test]
    fn the_persons_clients_and_the_daemon_itself_act_as_they_say() {
        assert_eq!(may_act_as(Origin::Person, None, "acme", "lee"), Ok(()));
        assert_eq!(may_act_as(Origin::Daemon, None, "acme", "lee"), Ok(()));
    }

    /// A burst of "doesn't come from a turn equipe runs" refusals — board,
    /// desktop and outside servers at once, for several members and a
    /// ticket run — came while the loop spent 19s on a worktree: the binding
    /// went through the loop then. A run's engine, bound as its member as its
    /// turn starts, is known at once with the loop busy, and its desktop and
    /// board calls act as that member; once its turn ends, nothing is bound.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_runs_engine_is_bound_to_its_member_while_the_loop_is_busy() {
        let (core, _busy) = crate::runtime::test_support::unanswered();
        // The run's engine: a child of this process, as every engine is the daemon's.
        let mut engine = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = engine.id();
        // A run of qa binds as qa — a run's member is its member's (`runtime::session_member`).
        let qa = MemberRef { squad: "acme".into(), member: "qa".into() };
        let bound = crate::engine_bind::bind(pid, qa.clone());
        let waited = std::time::Instant::now();
        let who = bound_member(&core, Origin::Member, Some(pid)).await;
        assert_eq!(who.as_ref(), Some(&qa));
        assert!(waited.elapsed() < Duration::from_secs(2), "never waits on the busy loop: {:?}", waited.elapsed());
        assert_eq!(may_act_as(Origin::Member, who.as_ref(), "acme", "qa"), Ok(()), "its desktop and board calls go through");
        assert!(may_act_as(Origin::Member, who.as_ref(), "acme", "pm").is_err(), "never another member's");
        // Its turn over: nothing is bound to its engine any more.
        drop(bound);
        assert_eq!(crate::engine_bind::member_of(pid), None);
        assert!(may_act_as(Origin::Member, None, "acme", "qa").unwrap_err().contains("doesn't come from a turn"));
        let _ = engine.kill();
        let _ = engine.wait();
    }
}

#[cfg(test)]
mod writer_tests {
    use super::*;

    fn line(n: u64) -> Message {
        Message::response(n, "x".repeat(1024))
    }

    #[tokio::test]
    async fn a_screen_that_reads_nothing_is_let_go_after_the_stall() {
        // A pipe of 64 bytes nobody reads: the first line can't even be written.
        let (writer, _unread) = tokio::io::duplex(64);
        let (tx, rx) = mpsc::unbounded_channel();
        for n in 0..10 {
            tx.send(line(n)).unwrap();
        }
        let started = std::time::Instant::now();
        let task = tokio::spawn(write_out(writer, rx, Duration::from_millis(200), QUEUED_MAX));
        tokio::time::timeout(Duration::from_secs(5), task).await.expect("let go, not waited on for good").unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(tx.is_closed(), "its line closes, so the connection does too");
    }

    #[tokio::test]
    async fn a_screen_too_far_behind_is_let_go() {
        let (writer, mut reader) = tokio::io::duplex(1 << 20);
        let (tx, rx) = mpsc::unbounded_channel();
        for n in 0..100 {
            tx.send(line(n)).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), write_out(writer, rx, WRITE_STALL, 10)).await.expect("let go");
        assert!(tx.is_closed());
        let mut got = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut got).await.unwrap();
        assert!(got.is_empty(), "nothing of a backlog it would never catch up on");
    }

    #[tokio::test]
    async fn a_screen_that_keeps_up_gets_every_line() {
        let (writer, mut reader) = tokio::io::duplex(1 << 20);
        let (tx, rx) = mpsc::unbounded_channel();
        for n in 0..5 {
            tx.send(line(n)).unwrap();
        }
        drop(tx);
        write_out(writer, rx, WRITE_STALL, QUEUED_MAX).await;
        let mut got = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut reader, &mut got).await.unwrap();
        assert_eq!(got.lines().count(), 5);
    }
}

#[cfg(test)]
mod upload_tests {
    use super::*;
    use rpc::UploadKind as K;

    fn home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("equipe-uploads-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn names_keep_a_tidy_stem_and_the_extension_and_never_a_folder() {
        assert_eq!(upload_name("../../Screen Shot 2026.PNG", None), Ok(("Screen-Shot-2026".into(), "png".into())));
        assert_eq!(upload_name("/etc/기획서 v2.pdf", Some(K::Pdf)), Ok(("기획서-v2".into(), "pdf".into())));
        assert_eq!(upload_name("..hidden.md", Some(K::File)), Ok(("hidden".into(), "md".into())));
        assert_eq!(upload_name("Makefile", Some(K::File)), Ok(("Makefile".into(), String::new())));
        assert_eq!(upload_name("!!!.txt", Some(K::File)), Ok(("upload".into(), "txt".into())));
        assert!(upload_name("notes.sh", None).is_err(), "without a kind, only images");
        assert!(upload_name("notes.sh", Some(K::Image)).is_err());
        assert!(upload_name("x.docx", Some(K::Pdf)).is_err());
        assert!(upload_name("clip.mov", Some(K::Video)).is_ok());
    }

    #[test]
    fn a_line_upload_is_kept_private_under_its_name() {
        use base64::Engine as _;
        use std::os::unix::fs::PermissionsExt as _;
        let home = home("line");
        let data = base64::engine::general_purpose::STANDARD.encode("# 메모\n");
        let path = save_upload(&home, &rpc::Upload { name: "회의 메모.md".into(), data, kind: Some(K::File) }).unwrap();
        assert_eq!(path.parent(), Some(uploads_dir(&home).as_path()));
        assert!(path.file_name().unwrap().to_str().unwrap().ends_with("-회의-메모.md"), "{path:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# 메모\n");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        // The same name twice: two files.
        let again = save_upload(&home, &rpc::Upload { name: "회의 메모.md".into(), data: "AA==".into(), kind: Some(K::File) }).unwrap();
        assert_ne!(again, path);
        std::fs::remove_dir_all(home).unwrap();
    }

    fn read(home: &Path, path: &Path) -> Result<Vec<u8>, String> {
        use base64::Engine as _;
        let read = read_upload(home, &rpc::ReadUpload { path: path.to_owned(), size_only: false })?;
        Ok(base64::engine::general_purpose::STANDARD.decode(read.data.unwrap()).unwrap())
    }

    #[test]
    fn only_a_file_in_the_uploads_folder_is_read_back() {
        use std::os::unix::fs::symlink;
        let home = home("read");
        let (_, shot) = create_upload(&home, "shot.png", None).unwrap();
        std::fs::write(&shot, b"png bytes").unwrap();
        assert_eq!(read(&home, &shot).unwrap(), b"png bytes");
        let sized = read_upload(&home, &rpc::ReadUpload { path: shot.clone(), size_only: true }).unwrap();
        assert_eq!((sized.size, sized.data), (9, None));

        // Beside the uploads, outside them, and a way out through `..`.
        let secret = home.join("credentials.json");
        std::fs::write(&secret, b"{}").unwrap();
        let uploads = uploads_dir(&home);
        assert!(read(&home, &secret).is_err());
        assert!(read(&home, &uploads.join("../credentials.json")).is_err());
        assert!(read(&home, Path::new("uploads/x.png")).is_err(), "only absolute paths");
        assert!(read(&home, Path::new("/etc/passwd")).is_err());
        // A link in the uploads to a file outside, or to the folder above.
        symlink(&secret, uploads.join("link.png")).unwrap();
        assert!(read(&home, &uploads.join("link.png")).is_err());
        symlink(&home, uploads.join("up")).unwrap();
        assert!(read(&home, &uploads.join("up/credentials.json")).is_err());
        // A folder under the uploads, the folder itself, a file that is gone.
        std::fs::create_dir(uploads.join("sub")).unwrap();
        std::fs::write(uploads.join("sub/a.png"), b"x").unwrap();
        assert!(read(&home, &uploads.join("sub/a.png")).is_err());
        assert!(read(&home, &uploads).is_err());
        assert!(read(&home, &uploads.join("gone.png")).is_err());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn an_uploads_folder_reached_through_a_link_still_reads_its_own_files() {
        let real = home("linked-real");
        let (_, shot) = create_upload(&real, "a.png", None).unwrap();
        std::fs::write(&shot, b"ok").unwrap();
        let linked = home("linked");
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        let through = uploads_dir(&linked).join(shot.file_name().unwrap());
        assert_eq!(read(&linked, &through).unwrap(), b"ok");
        std::fs::remove_file(linked).unwrap();
        std::fs::remove_dir_all(real).unwrap();
    }

    #[test]
    fn a_file_too_big_to_read_back_is_refused_but_its_size_is_told() {
        let home = home("big");
        let (file, big) = create_upload(&home, "big.png", None).unwrap();
        file.set_len(READ_UPLOAD_MAX + 1).unwrap();
        assert!(read(&home, &big).unwrap_err().contains("MB"));
        assert_eq!(read_upload(&home, &rpc::ReadUpload { path: big, size_only: true }).unwrap().size, READ_UPLOAD_MAX + 1);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_streamed_upload_keeps_exactly_its_size_or_nothing() {
        let home = home("stream");
        let path = receive_upload(&home, "clip.mov", Some(K::Video), 5, &b"12345678"[..]).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"12345");
        assert!(receive_upload(&home, "short.mov", Some(K::Video), 10, &b"123"[..]).is_err());
        let left: Vec<_> = std::fs::read_dir(uploads_dir(&home)).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left.len(), 1, "the short one leaves nothing behind: {left:?}");
        std::fs::remove_dir_all(home).unwrap();
    }
}
