//! Where the runtime starts its engines, for a member's turns.
//!
//! The daemon runs the person's own Claude Code ([`SystemLauncher`]): a
//! process for each turn, and `claude auth status` for its sign-in. A test
//! hands the runtime a [`FakeLauncher`] instead ([`crate::runtime::start_with`])
//! with the turns it should answer, so a conversation, a failed turn or a
//! resumed one goes through the whole runtime in memory, with no engine
//! process or stand-in script at all.
//!
//! Only Claude Code goes through here for now: the turn and the sign-in
//! check before it. Its side turns (a conversation's title, a suggestion,
//! the plan's usage read) and Codex still run their engines directly.

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use equipe_providers::claude_code::{self, Activity, AuthStatus};

/// A launch under way: what it gives once done.
pub type Launch<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Where the runtime starts Claude Code's turns and asks about its sign-in.
pub trait EngineLauncher: Send + Sync {
    /// Whether Claude Code at `binary` is signed in, as
    /// [`claude_code::auth_status`] says: `None` when it isn't installed.
    fn claude_auth_status<'a>(&'a self, binary: &'a str) -> Launch<'a, equipe_providers::Result<Option<AuthStatus>>>;

    /// One Claude Code turn, as [`claude_code::run_turn_with`] runs it: what
    /// it shows as it goes to `on_activity`, and how it ended.
    fn run_claude_turn<'a>(
        &'a self,
        binary: &'a str,
        cwd: &'a Path,
        request: claude_code::TurnRequest<'a>,
        controls: claude_code::Controls,
        on_activity: &'a mut (dyn FnMut(Activity) + Send),
    ) -> Launch<'a, equipe_providers::Result<claude_code::Turn>>;
}

/// The person's own Claude Code, a process for each turn: what the daemon runs on.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemLauncher;

impl EngineLauncher for SystemLauncher {
    fn claude_auth_status<'a>(&'a self, binary: &'a str) -> Launch<'a, equipe_providers::Result<Option<AuthStatus>>> {
        Box::pin(claude_code::auth_status(binary))
    }

    fn run_claude_turn<'a>(
        &'a self,
        binary: &'a str,
        cwd: &'a Path,
        request: claude_code::TurnRequest<'a>,
        controls: claude_code::Controls,
        on_activity: &'a mut (dyn FnMut(Activity) + Send),
    ) -> Launch<'a, equipe_providers::Result<claude_code::Turn>> {
        Box::pin(claude_code::run_turn_with(binary, cwd, request, controls, on_activity))
    }
}

/// A turn as the runtime asked it of Claude Code: what a [`FakeLauncher`] kept of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenTurn {
    pub binary: String,
    pub cwd: PathBuf,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub access: claude_code::Access,
    /// The conversation it continues.
    pub resume: Option<String>,
    pub fork: bool,
    pub charter: Option<String>,
    pub tools: Vec<String>,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub mcp_config: Option<String>,
    pub env: Vec<(String, String)>,
}

impl SeenTurn {
    fn of(binary: &str, cwd: &Path, request: &claude_code::TurnRequest<'_>) -> Self {
        Self {
            binary: binary.to_owned(),
            cwd: cwd.to_owned(),
            prompt: request.prompt.to_owned(),
            model: request.model.map(str::to_owned),
            effort: request.effort.map(str::to_owned),
            access: request.access,
            resume: request.resume.map(str::to_owned),
            fork: request.fork,
            charter: request.charter.map(str::to_owned),
            tools: request.tools.to_vec(),
            allowed_tools: request.allowed_tools.to_vec(),
            disallowed_tools: request.disallowed_tools.to_vec(),
            mcp_config: request.mcp_config.map(str::to_owned),
            env: request.env.to_vec(),
        }
    }
}

/// A turn a [`FakeLauncher`] answers: what it shows, in order, then how it
/// ends (`None`: never — [`FakeLauncher::hold`]).
struct Scripted {
    activity: Vec<Activity>,
    outcome: Option<equipe_providers::Result<claude_code::Turn>>,
}

#[derive(Default)]
struct Script {
    sign_in: Option<AuthStatus>,
    next: VecDeque<Scripted>,
    seen: Vec<SeenTurn>,
}

/// Claude Code in memory, for tests: signed in, answering each turn with the
/// next one queued ([`Self::answer`]) and keeping what each turn was asked
/// ([`Self::turns`]). A turn with nothing queued fails, saying so. Clones
/// share one script, so a test keeps one and hands the runtime the other.
#[derive(Clone)]
pub struct FakeLauncher(Arc<Mutex<Script>>);

impl Default for FakeLauncher {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeLauncher {
    /// Signed in to a Claude subscription, nothing queued yet.
    pub fn new() -> Self {
        let sign_in = AuthStatus { logged_in: true, auth_method: Some("claude.ai".into()), api_provider: None, subscription_type: None, email: None };
        Self(Arc::new(Mutex::new(Script { sign_in: Some(sign_in), ..Script::default() })))
    }

    /// Queue the next turn: it shows `activity` in order, then ends with `outcome`.
    pub fn answer(&self, activity: Vec<Activity>, outcome: equipe_providers::Result<claude_code::Turn>) {
        self.script().next.push_back(Scripted { activity, outcome: Some(outcome) });
    }

    /// Queue a turn that never ends: as one a daemon stopped mid-way leaves.
    pub fn hold(&self) {
        self.script().next.push_back(Scripted { activity: Vec::new(), outcome: None });
    }

    /// Every turn asked so far, oldest first.
    pub fn turns(&self) -> Vec<SeenTurn> {
        self.script().seen.clone()
    }

    fn script(&self) -> std::sync::MutexGuard<'_, Script> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl EngineLauncher for FakeLauncher {
    fn claude_auth_status<'a>(&'a self, _binary: &'a str) -> Launch<'a, equipe_providers::Result<Option<AuthStatus>>> {
        let sign_in = self.script().sign_in.clone();
        Box::pin(async move { Ok(sign_in) })
    }

    fn run_claude_turn<'a>(
        &'a self,
        binary: &'a str,
        cwd: &'a Path,
        request: claude_code::TurnRequest<'a>,
        _controls: claude_code::Controls,
        on_activity: &'a mut (dyn FnMut(Activity) + Send),
    ) -> Launch<'a, equipe_providers::Result<claude_code::Turn>> {
        let scripted = {
            let mut script = self.script();
            script.seen.push(SeenTurn::of(binary, cwd, &request));
            script.next.pop_front()
        };
        Box::pin(async move {
            let Some(Scripted { activity, outcome }) = scripted else {
                return Err(equipe_providers::Error::Protocol(format!("no turn queued on the fake launcher for: {}", request.prompt)));
            };
            for one in activity {
                on_activity(one);
            }
            match outcome {
                Some(outcome) => outcome,
                None => std::future::pending().await,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use equipe_providers::turn::TurnResult;

    fn answered(text: &str) -> claude_code::Turn {
        claude_code::Turn { result: TurnResult { text: text.into(), status: "completed".into(), usage: None }, session_id: Some("sess-1".into()) }
    }

    #[tokio::test]
    async fn a_fake_launcher_answers_in_order_keeps_what_it_was_asked_and_fails_when_nothing_is_queued() {
        let fake = FakeLauncher::new();
        let runtimes: Arc<dyn EngineLauncher> = Arc::new(fake.clone());
        assert!(runtimes.claude_auth_status("claude").await.unwrap().is_some_and(|s| s.logged_in));
        fake.answer(vec![Activity::Text("hi".into())], Ok(answered("hi")));

        let mut heard = Vec::new();
        let request = claude_code::TurnRequest { prompt: "hello", model: Some("sonnet"), resume: Some("sess-0"), ..Default::default() };
        let turn = runtimes.run_claude_turn("claude", Path::new("/work"), request, claude_code::Controls::default(), &mut |a| heard.push(a)).await.unwrap();
        assert_eq!((turn, heard), (answered("hi"), vec![Activity::Text("hi".into())]));

        let request = claude_code::TurnRequest { prompt: "again", ..Default::default() };
        let err = runtimes.run_claude_turn("claude", Path::new("/work"), request, claude_code::Controls::default(), &mut |_| {}).await.unwrap_err();
        assert!(err.to_string().contains("no turn queued") && err.to_string().contains("again"), "{err}");

        let seen = fake.turns();
        assert_eq!(seen.iter().map(|t| t.prompt.as_str()).collect::<Vec<_>>(), ["hello", "again"]);
        assert_eq!((seen[0].model.as_deref(), seen[0].resume.as_deref(), seen[0].cwd.as_path()), (Some("sonnet"), Some("sess-0"), Path::new("/work")));
    }
}
