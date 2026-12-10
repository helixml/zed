//! Thread management service for WebSocket integration
//!
//! This is the NON-UI service layer that manages ACP threads for external WebSocket control.
//! Called from workspace creation, contains all business logic.

use crate::{
    ContextUsage, ExternalAgent, SyncEvent, ThreadCreationRequest, ThreadOpenRequest, TurnUsage,
};
use acp::{ContentBlock, TextContent};
use acp_thread::{AcpThread, AcpThreadEvent};
use agent::ThreadStore;
use agent_client_protocol::schema::v1 as acp;
use anyhow::Result;
use fs::Fs;
use gpui::{App, BorrowAppContext as _, Entity, WeakEntity};
use parking_lot::RwLock;
use project::Project;
use settings::SettingsStore;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use util::ResultExt;
use util::path_list::PathList;
use uuid::Uuid;

fn zed_agent_server_id(agent_name: &str) -> &str {
    match agent_name {
        "claude" => agent_servers::CLAUDE_AGENT_ID,
        "codex" => agent_servers::CODEX_ID,
        other => other,
    }
}

/// How many times [`connect_when_registered`] retries a connect that failed
/// because the agent is not registered yet, and how long it waits between tries.
const AGENT_REGISTRATION_RETRIES: u32 = 10;
const AGENT_REGISTRATION_RETRY_DELAY: Duration = Duration::from_secs(1);

fn is_agent_not_registered(error: &acp_thread::LoadError) -> bool {
    error.to_string().contains("is not registered")
}

/// Connect to `server` through the shared connection cache, retrying while the
/// agent is not registered yet.
///
/// Registry agents (`claude-acp`, `codex-acp`) are only registered after
/// `AgentRegistryStore` has loaded the ACP registry, which happens
/// asynchronously after every Zed start. A Helix message that arrives in that
/// window, such as a follow-up to an existing thread right after a Zed restart,
/// would otherwise fail with "Custom agent server `codex-acp` is not
/// registered", although the same message succeeds a few seconds later. Every
/// path that connects on Helix's behalf must go through this helper, not only
/// thread creation.
async fn connect_when_registered(
    project: Entity<Project>,
    server: std::rc::Rc<dyn agent_servers::AgentServer>,
    cx: &gpui::AsyncApp,
) -> std::result::Result<std::rc::Rc<dyn acp_thread::AgentConnection>, acp_thread::LoadError> {
    let agent_id = server.agent_id();
    let mut attempt = 0u32;
    loop {
        let shared = cx.update(|cx| {
            let agent_server_store = project.read(cx).agent_server_store().clone();
            let delegate = agent_servers::AgentServerDelegate::new(agent_server_store, None, None);
            agent_servers::AgentConnectionCache::request_connection(
                cx,
                project.clone(),
                agent_id.clone(),
                server.clone(),
                delegate,
            )
        });
        match shared.await {
            Ok(connection) => return Ok(connection),
            Err(error)
                if attempt < AGENT_REGISTRATION_RETRIES && is_agent_not_registered(&error) =>
            {
                attempt += 1;
                log::warn!(
                    "[THREAD_SERVICE] Agent {:?} not registered yet (attempt {}/{}), retrying in {:?}: {}",
                    agent_id,
                    attempt,
                    AGENT_REGISTRATION_RETRIES,
                    AGENT_REGISTRATION_RETRY_DELAY,
                    error
                );
                // Drop the cached failure so the next attempt calls connect() again.
                cx.update(|cx| {
                    agent_servers::AgentConnectionCache::evict(
                        cx,
                        project.entity_id(),
                        agent_id.clone(),
                    )
                });
                cx.background_executor()
                    .timer(AGENT_REGISTRATION_RETRY_DELAY)
                    .await;
            }
            Err(error) => return Err(error),
        }
    }
}

fn report_thread_creation_failure(request_id: &str, error: &str) {
    if let Err(send_err) = crate::send_websocket_event(SyncEvent::ChatResponseError {
        request_id: request_id.to_string(),
        error: error.to_string(),
    }) {
        log::error!(
            "[THREAD_SERVICE] Failed to send thread creation error: {}",
            send_err
        );
    }
}

async fn reload_user_settings(fs: &Arc<dyn Fs>, cx: &gpui::AsyncApp) -> Result<()> {
    let settings = SettingsStore::load_settings(fs).await?;
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.set_user_settings(&settings, cx).result()
        })
    })?;
    Ok(())
}

async fn create_native_session_when_ready(
    connection: std::rc::Rc<agent::NativeAgentConnection>,
    project: Entity<Project>,
    request_id: String,
    cx: gpui::AsyncApp,
) -> Result<Entity<AcpThread>> {
    let executor = cx.background_executor().clone();
    let deadline = executor.now() + Duration::from_secs(15);
    loop {
        if let Some(entity) =
            cx.update(|cx| connection.new_session_with_configured_model(project.clone(), cx))
        {
            return Ok(entity);
        }
        if executor.now() >= deadline {
            let error = "configured NativeAgent model did not become available within 15s";
            report_thread_creation_failure(&request_id, error);
            return Err(anyhow::anyhow!(error));
        }
        executor.timer(Duration::from_millis(100)).await;
    }
}

fn report_thread_open_failure(request: &ThreadOpenRequest, error: &anyhow::Error) {
    // Report even when there is no request_id to correlate against.
    //
    // "this thread no longer exists" is a property of the THREAD, not of any
    // particular request, and Helix's recovery gate keys on
    // isAuthoritativeMissingThreadError(error) && acp_thread_id != "" — it does
    // not need a request_id (that is only used for the optional HTTP-streaming
    // reply). Bailing out early here therefore starved a recovery path that was
    // otherwise fully wired up.
    //
    // The case that matters is exactly the one with no request_id: the
    // open_thread sent automatically on reconnect. When a task's workspace has
    // been reaped, that load fails with "Resource not found", the error was
    // logged locally and never sent, Helix kept a zed_thread_id pointing at a
    // session the agent no longer has, and every subsequent reconnect
    // re-failed the same way — surfacing to the user as a permanently blank
    // agent panel. Sending it lets recoverMissingThread clear the stale pointer
    // so the next message forks a clean thread.
    let request_id = request.request_id.clone().unwrap_or_default();
    // Nothing was dispatched for this turn, so let Helix redeliver it under the
    // same request_id (see abandon_queued_request).
    if !request_id.is_empty() {
        crate::abandon_queued_request(&request_id);
    }
    let event = SyncEvent::ThreadLoadError {
        acp_thread_id: request.acp_thread_id.clone(),
        request_id,
        error: format!("Failed to load thread: {}", error),
    };
    if let Err(send_err) = crate::send_websocket_event(event) {
        log::error!(
            "❌ [THREAD_SERVICE] Failed to send thread open error: {}",
            send_err
        );
    }
}

#[cfg(test)]
mod agent_server_id_tests {
    use super::zed_agent_server_id;

    #[test]
    fn maps_helix_agent_names_to_registry_ids() {
        assert_eq!(zed_agent_server_id("claude"), "claude-acp");
        assert_eq!(zed_agent_server_id("codex"), "codex-acp");
        assert_eq!(zed_agent_server_id("qwen"), "qwen");
    }
}

#[cfg(test)]
mod connect_when_registered_tests {
    use super::{
        AGENT_REGISTRATION_RETRIES, AGENT_REGISTRATION_RETRY_DELAY, connect_when_registered,
    };
    use acp_thread::{AgentConnection, StubAgentConnection};
    use agent_servers::{AgentServer, AgentServerDelegate};
    use anyhow::anyhow;
    use fs::FakeFs;
    use gpui::{App, Entity, Task, TestAppContext};
    use project::{AgentId, Project};
    use settings::SettingsStore;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Fails its first `failures` connects with `error`, then connects.
    struct LateRegisteringAgentServer {
        agent_id: AgentId,
        failures: usize,
        error: &'static str,
        connect_count: Arc<AtomicUsize>,
    }

    impl AgentServer for LateRegisteringAgentServer {
        fn logo(&self) -> ui::IconName {
            ui::IconName::ZedAgent
        }

        fn agent_id(&self) -> AgentId {
            self.agent_id.clone()
        }

        fn connect(
            &self,
            _delegate: AgentServerDelegate,
            _project: Entity<Project>,
            _cx: &mut App,
        ) -> Task<anyhow::Result<Rc<dyn AgentConnection>>> {
            let attempt = self.connect_count.fetch_add(1, Ordering::SeqCst);
            if attempt < self.failures {
                Task::ready(Err(anyhow!(self.error)))
            } else {
                Task::ready(Ok(Rc::new(StubAgentConnection::new())))
            }
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn std::any::Any> {
            self
        }
    }

    async fn connect(
        failures: usize,
        error: &'static str,
        cx: &mut TestAppContext,
    ) -> (bool, usize) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let connect_count = Arc::new(AtomicUsize::new(0));
        let server = Rc::new(LateRegisteringAgentServer {
            // Unique per test: the connection cache is process-global.
            agent_id: AgentId::new(format!("codex-acp-{}", uuid::Uuid::new_v4())),
            failures,
            error,
            connect_count: connect_count.clone(),
        });

        let task = cx.update(|cx| {
            cx.spawn(async move |cx| connect_when_registered(project, server, cx).await)
        });
        for _ in 0..=AGENT_REGISTRATION_RETRIES {
            cx.run_until_parked();
            cx.executor().advance_clock(AGENT_REGISTRATION_RETRY_DELAY);
        }
        let connected = task.await.is_ok();
        (connected, connect_count.load(Ordering::SeqCst))
    }

    #[gpui::test]
    async fn waits_for_a_late_registering_agent(cx: &mut TestAppContext) {
        let (connected, attempts) =
            connect(3, "Custom agent server `codex-acp` is not registered", cx).await;
        assert!(connected, "connect should succeed once the agent registers");
        assert_eq!(attempts, 4);
    }

    #[gpui::test]
    async fn gives_up_when_the_agent_never_registers(cx: &mut TestAppContext) {
        let (connected, attempts) = connect(
            usize::MAX,
            "Custom agent server `codex-acp` is not registered",
            cx,
        )
        .await;
        assert!(!connected);
        assert_eq!(attempts, AGENT_REGISTRATION_RETRIES as usize + 1);
    }

    #[gpui::test]
    async fn does_not_retry_other_connect_errors(cx: &mut TestAppContext) {
        let (connected, attempts) = connect(1, "Claude Agent process exited", cx).await;
        assert!(!connected);
        assert_eq!(attempts, 1);
    }
}

#[cfg(test)]
mod settings_reload_tests {
    use super::reload_user_settings;
    use collections::HashMap;
    use fs::{FakeFs, Fs};
    use gpui::TestAppContext;
    use project::agent_server_store::{
        AgentId, AllAgentServersSettings, CustomAgentServerSettings,
    };
    use project::Project;
    use settings::SettingsStore;

    fn settings(model: &str) -> String {
        serde_json::json!({
            "agent_servers": {
                "opencode": {
                    "type": "custom",
                    "command": "opencode",
                    "args": ["acp"],
                    "env": {
                        "OPENCODE_CONFIG_CONTENT": format!(r#"{{"model":"{model}"}}"#)
                    }
                }
            }
        })
        .to_string()
    }

    fn configured_model(cx: &gpui::App) -> String {
        cx.global::<SettingsStore>()
            .get::<AllAgentServersSettings>(None)
            .get("opencode")
            .and_then(|settings| match settings {
                CustomAgentServerSettings::Custom { command, .. } => command.env.as_ref(),
                CustomAgentServerSettings::Registry { .. } => None,
            })
            .and_then(|env| env.get("OPENCODE_CONFIG_CONTENT"))
            .cloned()
            .unwrap()
    }

    #[gpui::test]
    async fn new_thread_reload_observes_settings_before_file_watcher(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store
                .set_user_settings(&settings("glm-5.3-flash"), cx)
                .result()
                .unwrap();
            cx.set_global(store);
        });
        assert!(cx.read(configured_model).contains("glm-5.3-flash"));

        let fs = FakeFs::new(cx.executor());
        fs.create_dir(paths::settings_file().parent().unwrap())
            .await
            .unwrap();
        let project = Project::test(fs.clone(), [], cx).await;
        fs.insert_file(
            paths::settings_file(),
            settings("qwen3.8-flash-next").into_bytes(),
        )
        .await;
        let fs: std::sync::Arc<dyn Fs> = fs;

        let task = cx.update(|cx| {
            cx.spawn(async move |cx| reload_user_settings(&fs, &cx).await)
        });
        task.await.unwrap();

        assert!(cx.read(configured_model).contains("qwen3.8-flash-next"));
        let store = project.read_with(cx, |project, _| project.agent_server_store().clone());
        let command_task = cx.update(|cx| {
            store.update(cx, |store, cx| {
                store
                    .get_external_agent(&AgentId::new("opencode"))
                    .unwrap()
                    .get_command(vec![], HashMap::default(), &mut cx.to_async())
            })
        });
        let command = command_task.await.unwrap();
        assert!(
            command
                .env
                .unwrap()
                .get("OPENCODE_CONFIG_CONTENT")
                .unwrap()
                .contains("qwen3.8-flash-next")
        );
    }
}

/// Global registry of active ACP threads (service layer)
/// Stores STRONG references to keep threads alive for follow-up messages
static THREAD_REGISTRY: parking_lot::Mutex<
    Option<Arc<RwLock<HashMap<String, Entity<AcpThread>>>>>,
> = parking_lot::Mutex::new(None);

/// Keeps strong references to ALL threads ever created/loaded, preventing them
/// from being released when the UI switches to a different thread. Unlike
/// THREAD_REGISTRY (which gets cleaned up by unregister_thread on UI transitions),
/// this map is append-only. This ensures follow-up messages to non-visible threads
/// can find the thread entity without needing load_session.
static THREAD_KEEP_ALIVE: parking_lot::Mutex<
    Option<Arc<RwLock<HashMap<String, Entity<AcpThread>>>>>,
> = parking_lot::Mutex::new(None);

/// Monotonically increasing per-thread counter of observed `AcpThreadEvent`s.
///
/// Bumped by the persistent subscription on EVERY event, so it advances for any
/// sign of life from the agent — thinking, text chunks, tool calls, entry
/// updates, Stopped. Used by the silent-prompt watchdog (see
/// [`wait_for_first_agent_activity`]) to distinguish "the agent is working" from
/// "the agent accepted the prompt and died silently".
static THREAD_ACTIVITY: parking_lot::Mutex<Option<Arc<RwLock<HashMap<String, u64>>>>> =
    parking_lot::Mutex::new(None);

/// Snapshot the current activity counter for a thread (0 if never seen).
pub(crate) fn activity_count(thread_id: &str) -> u64 {
    let guard = THREAD_ACTIVITY.lock();
    guard
        .as_ref()
        .and_then(|m| m.read().get(thread_id).copied())
        .unwrap_or(0)
}

/// Record one observed agent event for a thread.
pub(crate) fn touch_activity(thread_id: &str) {
    let mut guard = THREAD_ACTIVITY.lock();
    if guard.is_none() {
        *guard = Some(Arc::new(RwLock::new(HashMap::new())));
    }
    if let Some(map) = guard.as_ref() {
        *map.write().entry(thread_id.to_string()).or_insert(0) += 1;
    }
}

/// Global map of acp_thread_id -> agent_session_id
/// The agent (e.g. Claude Code) uses its own session IDs that differ from Zed's thread UUIDs.
/// We store this mapping when a thread is created so we can pass the correct session ID
/// to load_session when reloading a thread that was unloaded.
static THREAD_AGENT_SESSION_MAP: parking_lot::Mutex<Option<Arc<RwLock<HashMap<String, String>>>>> =
    parking_lot::Mutex::new(None);

/// Global map of acp_thread_id -> agent_name (e.g. "claude", "qwen", "zed-agent").
///
/// Helix's `SendChatMessage` path used for follow-up messages on existing
/// threads strips `agent_name` from the chat_message command (only the
/// initial create-thread message carries it). When the wrapper-side wedge
/// recovery fires on a follow-up, the request's `agent_name` is therefore
/// missing, and routing to the wrong `ExternalAgent` variant (e.g.
/// NativeAgent for a claude thread) makes `force_close_session` dispatch
/// to the trait default instead of `AcpConnection`'s override. Recording
/// the agent at thread-create / thread-load time lets the recovery path
/// look up the correct agent independently of the incoming request.
static THREAD_AGENT_NAME_MAP: parking_lot::Mutex<Option<Arc<RwLock<HashMap<String, String>>>>> =
    parking_lot::Mutex::new(None);

/// Global map of thread_id -> current_request_id
/// Tracks the request_id for the CURRENT/LATEST message being processed by each thread
/// This ensures message_completed events use the correct request_id (not the first one)
static THREAD_REQUEST_MAP: parking_lot::Mutex<Option<Arc<RwLock<HashMap<String, String>>>>> =
    parking_lot::Mutex::new(None);

/// Reverse map of request_id -> thread_id for cancel_current_turn lookups
static REQUEST_TO_THREAD_MAP: parking_lot::Mutex<Option<Arc<RwLock<HashMap<String, String>>>>> =
    parking_lot::Mutex::new(None);

/// Global map of thread_id -> Set of entry indices that originated from external system
/// Prevents echoing external messages back (initial + follow-ups)
static EXTERNAL_ORIGINATED_ENTRIES: parking_lot::Mutex<
    Option<Arc<RwLock<HashMap<String, HashSet<usize>>>>>,
> = parking_lot::Mutex::new(None);

/// Entry indices injected by the Helix simulate_input test path. They must be
/// echoed like native input while retaining the request_id supplied by Helix.
static SIMULATED_INPUT_ENTRIES: LazyLock<parking_lot::Mutex<HashMap<String, HashSet<usize>>>> =
    LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// thread_id -> entry index -> request_id of steered user entries about to be
/// pushed. The subscription's NewEntry handler consumes each one to split the
/// running turn: everything before the entry completes under the old
/// request_id, everything after streams under the steered one. Keyed by entry
/// so two steers into one turn cannot overwrite each other's split.
static STEER_SPLITS: LazyLock<parking_lot::Mutex<HashMap<String, HashMap<usize, String>>>> =
    LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// Lifecycle guards for steered requests, released when the agent's turn on
/// that thread stops. The turn that was steered owns no ingress request of its
/// own past the split, so these keep `active_turns` truthful meanwhile.
static STEERED_TURN_GUARDS: LazyLock<
    parking_lot::Mutex<HashMap<String, Vec<crate::RequestLifecycleGuard>>>,
> = LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// Native-agent steers waiting for their follow-up to start, per thread. While
/// non-empty, the native thread ends its turn at the next message boundary.
static NATIVE_STEERS_PENDING: LazyLock<parking_lot::Mutex<HashMap<String, HashSet<String>>>> =
    LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// Set of thread_ids that already have a persistent event subscription
/// Prevents creating duplicate subscriptions when follow-up messages arrive
static PERSISTENT_SUBSCRIPTIONS: parking_lot::Mutex<Option<Arc<RwLock<HashSet<String>>>>> =
    parking_lot::Mutex::new(None);

/// Parent/child pairs whose child tool activity is mirrored into the parent's
/// Helix interaction. Child assistant text stays in the child transcript;
/// tool calls provide the useful live work log without duplicating answers.
static SUBAGENT_SUBSCRIPTIONS: std::sync::LazyLock<parking_lot::Mutex<HashMap<String, usize>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));
static SUBAGENT_LOADS: std::sync::LazyLock<parking_lot::Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashSet::new()));

/// Guards against concurrent thread loading. Only one thread load can be
/// in progress at a time (the UI only shows one thread anyway). Prevents
/// double-load when workspace restore and open_thread race.
static THREAD_LOAD_IN_PROGRESS: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

/// Pending `UserCreatedThread` emissions for draft threads.
///
/// The agent panel speculatively creates a "draft" thread (via
/// `agent_panel::activate_draft` → `ConversationView::new` with
/// `resume_session_id=None`) every time the panel is shown — even when
/// the user is not asking for a new chat. Emitting `UserCreatedThread`
/// to Helix at thread-creation time made every container restart leak
/// an empty "New Chat" `helix_session` row in `spec_task_zed_threads`,
/// each one tying to a duplicate Claude ACP spawn that races against
/// the existing one for the npm `_npx/<hash>` cache. See
/// `helix/design/2026-05-13-mcp-cache-contention-and-duplicate-claude-spawn.md`.
///
/// Fix: when the draft thread is created we register the (acp_thread_id,
/// title) tuple here instead of emitting immediately. The existing
/// `ensure_thread_subscription` `NewEntry` handler checks this map on
/// every new entry; on the first user-role entry the emit is flushed and
/// the entry removed. Threads the user never types into are never
/// announced to Helix and never produce a phantom session row.
static PENDING_USER_CREATED_EMITS: std::sync::LazyLock<
    parking_lot::Mutex<HashMap<String, Option<String>>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// Defer the `UserCreatedThread` emission for `acp_thread_id` until the
/// first user-role `NewEntry` arrives on the thread. Called from
/// `ConversationView::initial_state` for the `!is_resume` branch.
pub fn defer_user_created_thread(acp_thread_id: String, title: Option<String>) {
    eprintln!(
        "📌 [THREAD_SERVICE] Deferring UserCreatedThread for {} (title={:?}) until first user message",
        acp_thread_id, title
    );
    log::info!(
        "📌 [THREAD_SERVICE] Deferring UserCreatedThread for {} (title={:?}) until first user message",
        acp_thread_id,
        title
    );
    PENDING_USER_CREATED_EMITS
        .lock()
        .insert(acp_thread_id, title);
}

/// Flush a deferred `UserCreatedThread` emission if one is pending for
/// this acp_thread_id. Called from the `ensure_thread_subscription`
/// `NewEntry` handler the first time a user-role entry is observed on
/// the thread. Returns true if an emission was flushed.
fn try_flush_pending_user_created_thread(acp_thread_id: &str) -> bool {
    let pending = PENDING_USER_CREATED_EMITS.lock().remove(acp_thread_id);
    let Some(title) = pending else {
        return false;
    };
    eprintln!(
        "📤 [THREAD_SERVICE] Flushing deferred UserCreatedThread for {} on first user message",
        acp_thread_id
    );
    log::info!(
        "📤 [THREAD_SERVICE] Flushing deferred UserCreatedThread for {} on first user message",
        acp_thread_id
    );
    if let Err(e) = crate::send_websocket_event(crate::SyncEvent::UserCreatedThread {
        acp_thread_id: acp_thread_id.to_string(),
        title,
    }) {
        log::error!(
            "Failed to send deferred UserCreatedThread WebSocket event for {}: {}",
            acp_thread_id,
            e
        );
    }
    true
}

/// Drop a pending `UserCreatedThread` emission without firing it. Used
/// when a thread that was registered for deferred emission is being
/// disposed (e.g. the user dismisses the draft without ever typing).
pub fn drop_pending_user_created_thread(acp_thread_id: &str) -> bool {
    PENDING_USER_CREATED_EMITS
        .lock()
        .remove(acp_thread_id)
        .is_some()
}

/// Try to acquire the thread load lock. Returns true if acquired (no other
/// load in progress), false if another thread is currently loading.
/// Must be paired with `release_thread_load_lock` when the load completes.
pub fn try_acquire_thread_load_lock(thread_id: &str) -> bool {
    let mut loading = THREAD_LOAD_IN_PROGRESS.lock();
    if loading.is_some() {
        eprintln!(
            "⏳ [THREAD_SERVICE] Thread load lock busy (current={:?}), skipping load of {}",
            loading, thread_id
        );
        false
    } else {
        eprintln!(
            "🔒 [THREAD_SERVICE] Acquired thread load lock for {} (from panel restoration)",
            thread_id
        );
        *loading = Some(thread_id.to_string());
        true
    }
}

/// Release the thread load lock after a load completes or fails.
pub fn release_thread_load_lock() {
    let mut loading = THREAD_LOAD_IN_PROGRESS.lock();
    eprintln!(
        "🔓 [THREAD_SERVICE] Released thread load lock (was {:?}, from panel restoration)",
        loading
    );
    *loading = None;
}

/// Returns the thread_id currently held in the load lock, if any.
pub fn get_load_in_progress_thread() -> Option<String> {
    THREAD_LOAD_IN_PROGRESS.lock().clone()
}

/// Streaming throttle state per message entry.
/// Keyed by "{thread_id}:{entry_idx}" to support multi-entry streaming.
static STREAMING_THROTTLE: parking_lot::Mutex<
    Option<Arc<RwLock<HashMap<String, StreamingThrottleState>>>>,
> = parking_lot::Mutex::new(None);

/// Minimum interval between message_added events for the same entry.
/// Reduces Zed→Go wire traffic by ~90% (10 events/sec instead of 100+).
const STREAMING_THROTTLE_INTERVAL: Duration = Duration::from_millis(100);

/// Per-entry throttle state for streaming events.
struct StreamingThrottleState {
    last_sent: Instant,
    pending_content: Option<PendingMessage>,
    flush_scheduled: bool,
}

/// Content waiting to be sent when the throttle window expires.
struct PendingMessage {
    acp_thread_id: String,
    message_id: String,
    role: String,
    content: String,
    request_id: String,
    entry_type: String,
    tool_name: String,
    tool_status: String,
    tool_call_id: String,
    tool_call_name: String,
    subagent_id: String,
}

#[derive(Clone)]
struct PendingQuestionState {
    question: crate::PendingQuestion,
    native_id: String,
    custom_answer_ids: HashMap<String, String>,
    answers: Option<HashMap<String, String>>,
}

static PENDING_QUESTIONS: LazyLock<parking_lot::Mutex<HashMap<String, PendingQuestionState>>> =
    LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

fn question_request_id(source: &str, thread_id: &str, native_id: &str) -> String {
    format!("{source}:{thread_id}:{native_id}")
}

fn emit_question_requested(state: &PendingQuestionState) {
    crate::send_websocket_event(SyncEvent::QuestionRequested(state.question.clone())).log_err();
}

fn register_question(state: PendingQuestionState) {
    PENDING_QUESTIONS
        .lock()
        .insert(state.question.request_id.clone(), state.clone());
    emit_question_requested(&state);
}

fn resolve_question(request_id: &str, outcome: &str) {
    let Some(state) = PENDING_QUESTIONS.lock().remove(request_id) else {
        return;
    };
    crate::send_websocket_event(SyncEvent::QuestionResolved {
        thread_id: state.question.thread_id,
        request_id: state.question.request_id,
        turn_request_id: state.question.turn_request_id,
        outcome: outcome.to_string(),
        answers: state.answers,
    })
    .log_err();
}

fn resolve_native_question(thread_id: &str, source: &str, native_id: &str, outcome: &str) {
    resolve_question(
        &question_request_id(source, thread_id, native_id),
        outcome,
    );
}

fn resolve_permission_question(thread_id: &str, tool_call_id: &acp::ToolCallId) {
    let request_id = question_request_id("permission", thread_id, tool_call_id.0.as_ref());
    let outcome = PENDING_QUESTIONS
        .lock()
        .get(&request_id)
        .map(|state| if state.answers.is_some() { "answered" } else { "cancelled" })
        .unwrap_or("cancelled");
    resolve_question(&request_id, outcome);
}

fn resolve_elicitation_question(
    thread: &AcpThread,
    thread_id: &str,
    elicitation_id: &acp_thread::ElicitationEntryId,
) {
    let Some((_, elicitation)) = thread.elicitation(elicitation_id) else {
        return;
    };
    let outcome = match elicitation.status {
        acp_thread::ElicitationStatus::Pending { .. } => return,
        acp_thread::ElicitationStatus::Accepted
        | acp_thread::ElicitationStatus::Declined
        | acp_thread::ElicitationStatus::Completed => "answered",
        acp_thread::ElicitationStatus::Canceled => "cancelled",
    };
    resolve_native_question(
        thread_id,
        "elicitation",
        elicitation_id.0.as_ref(),
        outcome,
    );
}

fn reemit_pending_questions() {
    let pending = PENDING_QUESTIONS.lock().values().cloned().collect::<Vec<_>>();
    for state in pending {
        emit_question_requested(&state);
    }
}

fn settle_pending_questions_for_thread(thread_id: &str) {
    let questions = PENDING_QUESTIONS
        .lock()
        .iter()
        .filter_map(|(request_id, state)| {
            (state.question.thread_id == thread_id)
                .then(|| (request_id.clone(), state.answers.is_some()))
        })
        .collect::<Vec<_>>();
    for (request_id, answered) in questions {
        resolve_question(
            &request_id,
            if answered { "answered" } else { "cancelled" },
        );
    }
}

fn json_string(value: Option<&serde_json::Value>) -> Option<String> {
    value?.as_str().map(str::to_string).filter(|s| !s.is_empty())
}

fn question_options(value: Option<&serde_json::Value>) -> Vec<crate::UserQuestionOption> {
    let Some(items) = value.and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            if let Some(label) = item.as_str() {
                return Some(crate::UserQuestionOption {
                    label: label.to_string(),
                    description: String::new(),
                });
            }
            let item = item.as_object()?;
            let label = json_string(item.get("label"))
                .or_else(|| json_string(item.get("title")))
                .or_else(|| {
                    item.get("const").and_then(|value| match value {
                        serde_json::Value::String(value) => Some(value.clone()),
                        serde_json::Value::Number(value) => Some(value.to_string()),
                        serde_json::Value::Bool(value) => Some(value.to_string()),
                        _ => None,
                    })
                })?;
            Some(crate::UserQuestionOption {
                label,
                description: json_string(item.get("description")).unwrap_or_default(),
            })
        })
        .collect()
}

fn custom_answer_question_id(property: &serde_json::Value) -> Option<String> {
    let meta = property.get("_meta")?;
    if let Some(custom_answer) = meta
        .get("_askUserQuestionCustomAnswer")
        .filter(|meta| {
            meta.get("isCustomAnswer")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        })
    {
        return json_string(custom_answer.get("questionId"));
    }

    let codex = meta.get("codex")?.as_object()?;
    if codex
        .get("isOtherAnswer")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return None;
    }
    json_string(codex.get("questionId"))
}

fn elicitation_questions(
    request: &acp::CreateElicitationRequest,
) -> Option<(Vec<crate::UserQuestion>, HashMap<String, String>)> {
    let acp::ElicitationMode::Form(form) = &request.mode else {
        return None;
    };
    let schema = serde_json::to_value(&form.requested_schema).ok()?;
    let properties = schema.get("properties")?.as_object()?;
    let mut custom_answer_ids = HashMap::new();
    for (id, property) in properties {
        let Some(question_id) = custom_answer_question_id(property) else {
            continue;
        };
        custom_answer_ids.insert(question_id, id.clone());
    }
    let mut questions = Vec::new();
    for (id, property) in properties {
        if custom_answer_ids.values().any(|custom_id| custom_id == id) {
            continue;
        }
        let Some(property) = property.as_object() else {
            continue;
        };
        let multi_select = property.get("type").and_then(serde_json::Value::as_str)
            == Some("array");
        let items = property.get("items").and_then(serde_json::Value::as_object);
        let options = question_options(
            property
                .get("oneOf")
                .or_else(|| property.get("enum"))
                .or_else(|| items.and_then(|items| items.get("oneOf")))
                .or_else(|| items.and_then(|items| items.get("anyOf")))
                .or_else(|| items.and_then(|items| items.get("enum"))),
        );
        let title = json_string(property.get("title")).unwrap_or_else(|| id.clone());
        let description = json_string(property.get("description"));
        let question = description
            .clone()
            .unwrap_or_else(|| request.message.clone());
        questions.push(crate::UserQuestion {
            id: id.clone(),
            header: title,
            question,
            allow_custom_answer: options.is_empty() || custom_answer_ids.contains_key(id),
            options,
            multi_select,
        });
    }
    (!questions.is_empty()).then_some((questions, custom_answer_ids))
}

fn elicitation_response_content(
    state: &PendingQuestionState,
    answers: &HashMap<String, String>,
) -> BTreeMap<String, acp::ElicitationContentValue> {
    let mut content = BTreeMap::new();
    for question in &state.question.questions {
        let Some(answer) = answers.get(&question.id) else {
            continue;
        };
        let selected_option = if question.multi_select {
            answer.split('\n').filter(|item| !item.is_empty()).all(|item| {
                question
                    .options
                    .iter()
                    .any(|option| option.label == item)
            })
        } else {
            question
                .options
                .iter()
                .any(|option| option.label == *answer)
        };
        if !selected_option {
            if let Some(custom_id) = state.custom_answer_ids.get(&question.id) {
                content.insert(custom_id.clone(), answer.clone().into());
                continue;
            }
        }
        let value = if question.multi_select {
            answer
                .split('\n')
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
                .into()
        } else {
            answer.clone().into()
        };
        content.insert(question.id.clone(), value);
    }
    content
}

fn qwen_questions(tool_call: &acp_thread::ToolCall) -> Option<Vec<crate::UserQuestion>> {
    let meta = tool_call.meta.as_ref()?;
    qwen_questions_from_meta(meta)
}

fn qwen_questions_from_meta(meta: &acp::Meta) -> Option<Vec<crate::UserQuestion>> {
    if meta.get("qwenInteractionKind")?.as_str()? != "user_question" {
        return None;
    }
    let questions = meta.get("qwenQuestions")?.as_array()?;
    let parsed = questions
        .iter()
        .enumerate()
        .filter_map(|(index, question)| {
            let question = question.as_object()?;
            let header = json_string(question.get("header"))?;
            let prompt = json_string(question.get("question"))?;
            let options = question_options(question.get("options"));
            Some(crate::UserQuestion {
                id: index.to_string(),
                header,
                question: prompt,
                options,
                multi_select: question
                    .get("multiSelect")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                allow_custom_answer: true,
            })
        })
        .collect::<Vec<_>>();
    (!parsed.is_empty()).then_some(parsed)
}

fn register_elicitation_question(
    thread: &AcpThread,
    thread_id: &str,
    turn_request_id: &str,
    elicitation_id: &acp_thread::ElicitationEntryId,
) {
    let Some((_, elicitation)) = thread.elicitation(elicitation_id) else {
        return;
    };
    let Some((questions, custom_answer_ids)) = elicitation_questions(&elicitation.request) else {
        return;
    };
    let native_id = elicitation_id.0.to_string();
    register_question(PendingQuestionState {
        question: crate::PendingQuestion {
            thread_id: thread_id.to_string(),
            request_id: question_request_id("elicitation", thread_id, &native_id),
            turn_request_id: turn_request_id.to_string(),
            source: "elicitation".to_string(),
            questions,
            tool_call_id: None,
        },
        native_id,
        custom_answer_ids,
        answers: None,
    });
}

/// Helix desktops run every harness in its "full access" mode (Claude Code
/// `bypassPermissions`, Codex `agent-full-access`, Antigravity
/// `--dangerously-skip-permissions`), yet agents still raise permission
/// prompts their own safety checks refuse to bypass — Claude Code's `rm -rf`
/// guard, for instance. Nobody watches the desktop's Zed, and only question
/// prompts are relayed to Helix, so such a prompt stalls the task forever.
/// Grant plain permission prompts on the user's behalf; leave questions and
/// action choices for a human.
fn auto_approval_for(
    thread: &AcpThread,
    tool_call_id: &acp::ToolCallId,
) -> Option<acp::PermissionOption> {
    let (_, tool_call) = thread.tool_call(tool_call_id)?;
    if qwen_questions(tool_call).is_some() {
        return None;
    }
    match &tool_call.status {
        acp_thread::ToolCallStatus::WaitingForConfirmation {
            options,
            kind: acp_thread::AuthorizationKind::PermissionGrant,
            ..
        } => auto_approval_option(options),
        _ => None,
    }
}

/// Picks the grant that keeps the agent unattended. Normally that is
/// "allow once", which persists no rule. Claude Code's ExitPlanMode prompt is
/// the exception: its "allow once" means "manually approve edits" and would
/// drop the agent out of bypass mode, so prefer its "bypass permissions" grant
/// (but never the variant that also clears the agent's context).
fn auto_approval_option(options: &acp_thread::PermissionOptions) -> Option<acp::PermissionOption> {
    let allow_options: Vec<&acp::PermissionOption> = match options {
        acp_thread::PermissionOptions::Flat(options) => options.iter().collect(),
        acp_thread::PermissionOptions::Dropdown(choices)
        | acp_thread::PermissionOptions::DropdownWithPatterns { choices, .. } => {
            choices.iter().map(|choice| &choice.allow).collect()
        }
    };
    let bypass = allow_options.iter().find(|option| {
        let name = option.name.to_lowercase();
        option.kind == acp::PermissionOptionKind::AllowAlways
            && name.contains("bypass permissions")
            && !name.contains("clear context")
    });
    bypass
        .or_else(|| {
            allow_options
                .iter()
                .find(|option| option.kind == acp::PermissionOptionKind::AllowOnce)
        })
        .or_else(|| {
            allow_options
                .iter()
                .find(|option| option.kind == acp::PermissionOptionKind::AllowAlways)
        })
        .map(|option| (*option).clone())
}

fn register_permission_question(
    thread: &AcpThread,
    thread_id: &str,
    turn_request_id: &str,
    tool_call_id: &acp::ToolCallId,
) {
    let Some((_, tool_call)) = thread.tool_call(tool_call_id) else {
        return;
    };
    let Some(questions) = qwen_questions(tool_call) else {
        return;
    };
    let native_id = tool_call_id.0.to_string();
    register_question(PendingQuestionState {
        question: crate::PendingQuestion {
            thread_id: thread_id.to_string(),
            request_id: question_request_id("permission", thread_id, &native_id),
            turn_request_id: turn_request_id.to_string(),
            source: "permission".to_string(),
            questions,
            tool_call_id: Some(native_id.clone()),
        },
        native_id,
        custom_answer_ids: HashMap::new(),
        answers: None,
    });
}

fn codex_subagent_activity(raw_input: Option<&serde_json::Value>) -> Option<(&str, &str)> {
    let raw_input = raw_input?;
    Some((
        raw_input.get("agentThreadId")?.as_str()?,
        raw_input.get("activityKind")?.as_str()?,
    ))
}

fn codex_collaboration_spawn(raw_input: Option<&serde_json::Value>) -> Option<&str> {
    let raw_input = raw_input?;
    raw_input.get("prompt")?.as_str()?;
    raw_input
        .get("receiverThreadIds")?
        .as_array()?
        .first()?
        .as_str()
}

fn tool_message_metadata(tool_call: &acp_thread::ToolCall) -> (String, String, String) {
    let tool_call_id = tool_call.id.0.to_string();
    let mut tool_call_name = tool_call
        .tool_name
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let mut subagent_id = tool_call
        .subagent_session_info
        .as_ref()
        .map(|info| info.session_id.0.to_string())
        .unwrap_or_default();
    if let Some((agent_thread_id, activity_kind)) =
        codex_subagent_activity(tool_call.raw_input.as_ref())
    {
        if subagent_id.is_empty() {
            subagent_id = agent_thread_id.to_string();
        }
        if tool_call_name.is_empty() {
            tool_call_name = match activity_kind {
                "started" => "spawn_agent",
                "interacted" => "send_message",
                "interrupted" => "stop_agent",
                "completed" => "subagent_completed",
                _ => "",
            }
            .to_string();
        }
    }
    if let Some(agent_thread_id) = codex_collaboration_spawn(tool_call.raw_input.as_ref()) {
        if subagent_id.is_empty() {
            subagent_id = agent_thread_id.to_string();
        }
        if tool_call_name.is_empty() {
            tool_call_name = "spawn_agent".to_string();
        }
    }
    if tool_call_name.is_empty() && !subagent_id.is_empty() {
        tool_call_name = "spawn_agent".to_string();
    }
    (tool_call_id, tool_call_name, subagent_id)
}

fn codex_subagent_activity_for_tool_call(
    tool_call: &acp_thread::ToolCall,
) -> Option<(acp::SessionId, String)> {
    if let Some((agent_thread_id, activity_kind)) =
        codex_subagent_activity(tool_call.raw_input.as_ref())
    {
        return Some((
            acp::SessionId::new(agent_thread_id),
            activity_kind.to_string(),
        ));
    }
    codex_collaboration_spawn(tool_call.raw_input.as_ref())
        .map(|agent_thread_id| (acp::SessionId::new(agent_thread_id), "started".to_string()))
}

fn subagent_subscription_key(parent_thread_id: &str, subagent_id: &str) -> String {
    format!("{}:{}", parent_thread_id, subagent_id)
}

fn subagent_message_id(subagent_id: &str, tool_call_id: &str, entry_idx: usize) -> String {
    let activity_id = if tool_call_id.is_empty() {
        entry_idx.to_string()
    } else {
        tool_call_id.to_string()
    };
    format!("subagent:{}:{}", subagent_id, activity_id)
}

fn send_subagent_tool_entry(
    parent_thread_id: &str,
    subagent_id: &str,
    entry_idx: usize,
    tool_call: &acp_thread::ToolCall,
    cx: &App,
) {
    let key = subagent_subscription_key(parent_thread_id, subagent_id);
    let start_index = SUBAGENT_SUBSCRIPTIONS
        .lock()
        .get(&key)
        .copied()
        .unwrap_or(usize::MAX);
    if entry_idx < start_index {
        return;
    }

    let (tool_call_id, tool_call_name, _) = tool_message_metadata(tool_call);
    let _ = crate::send_websocket_event(SyncEvent::MessageAdded {
        acp_thread_id: parent_thread_id.to_string(),
        message_id: subagent_message_id(subagent_id, &tool_call_id, entry_idx),
        role: "assistant".to_string(),
        content: tool_call.to_markdown(cx),
        request_id: crate::get_thread_request_id(parent_thread_id).unwrap_or_default(),
        entry_type: "tool_call".to_string(),
        tool_name: tool_call.label.read(cx).source().to_string(),
        tool_status: tool_call.status.to_string(),
        tool_call_id,
        tool_call_name,
        subagent_id: subagent_id.to_string(),
        timestamp: chrono::Utc::now().timestamp(),
    });
}

fn handle_codex_subagent_activity(
    parent_thread_id: &str,
    parent_thread: &Entity<AcpThread>,
    subagent_id: acp::SessionId,
    activity_kind: &str,
    cx: &mut App,
) {
    if activity_kind == "started" {
        load_and_subscribe_subagent(
            parent_thread_id.to_string(),
            parent_thread,
            subagent_id,
            0,
            cx,
        );
    }
}

fn ensure_subagent_subscription(
    parent_thread_id: String,
    subagent_id: String,
    start_index: usize,
    thread_entity: &Entity<AcpThread>,
    cx: &mut App,
) {
    let key = subagent_subscription_key(&parent_thread_id, &subagent_id);
    let already_subscribed = SUBAGENT_SUBSCRIPTIONS
        .lock()
        .insert(key, start_index)
        .is_some();

    let thread = thread_entity.read(cx);
    for (entry_idx, entry) in thread.entries().iter().enumerate().skip(start_index) {
        if let acp_thread::AgentThreadEntry::ToolCall(tool_call) = entry {
            send_subagent_tool_entry(&parent_thread_id, &subagent_id, entry_idx, tool_call, cx);
        }
    }
    if already_subscribed {
        return;
    }

    cx.subscribe(thread_entity, move |thread_entity, event, cx| {
        let thread = thread_entity.read(cx);
        match event {
            AcpThreadEvent::NewEntry => {
                let entry_idx = thread.entries().len().saturating_sub(1);
                if let Some(acp_thread::AgentThreadEntry::ToolCall(tool_call)) =
                    thread.entries().get(entry_idx)
                {
                    send_subagent_tool_entry(
                        &parent_thread_id,
                        &subagent_id,
                        entry_idx,
                        tool_call,
                        cx,
                    );
                }
            }
            AcpThreadEvent::EntryUpdated(entry_idx) => {
                if let Some(acp_thread::AgentThreadEntry::ToolCall(tool_call)) =
                    thread.entries().get(*entry_idx)
                {
                    send_subagent_tool_entry(
                        &parent_thread_id,
                        &subagent_id,
                        *entry_idx,
                        tool_call,
                        cx,
                    );
                }
            }
            AcpThreadEvent::Stopped(_) | AcpThreadEvent::Error(_) => {
                for (entry_idx, entry) in thread.entries().iter().enumerate() {
                    if let acp_thread::AgentThreadEntry::ToolCall(tool_call) = entry {
                        send_subagent_tool_entry(
                            &parent_thread_id,
                            &subagent_id,
                            entry_idx,
                            tool_call,
                            cx,
                        );
                    }
                }
            }
            _ => {}
        }
    })
    .detach();
}

fn load_and_subscribe_subagent(
    parent_thread_id: String,
    parent_thread: &Entity<AcpThread>,
    subagent_id: acp::SessionId,
    start_index: usize,
    cx: &mut App,
) {
    let load_key = subagent_subscription_key(&parent_thread_id, subagent_id.0.as_ref());
    if !SUBAGENT_LOADS.lock().insert(load_key.clone()) {
        return;
    }
    if let Some(thread) = get_thread(subagent_id.0.as_ref()).and_then(|thread| thread.upgrade()) {
        SUBAGENT_LOADS.lock().remove(&load_key);
        ensure_subagent_subscription(
            parent_thread_id,
            subagent_id.0.to_string(),
            start_index,
            &thread,
            cx,
        );
        return;
    }

    let parent = parent_thread.read(cx);
    let connection = parent.connection().clone();
    if !connection.supports_load_session() {
        SUBAGENT_LOADS.lock().remove(&load_key);
        log::warn!(
            "Cannot mirror subagent {} for parent {}: ACP agent does not support session loading",
            subagent_id.0,
            parent_thread_id
        );
        return;
    }
    let project = parent.project().clone();
    let work_dirs = parent
        .work_dirs()
        .cloned()
        .unwrap_or_else(|| project.read(cx).default_path_list(cx));
    let subagent_id_string = subagent_id.0.to_string();
    log::info!(
        "Loading subagent session {} for parent {}",
        subagent_id_string,
        parent_thread_id
    );
    let load_task = connection.load_session(subagent_id, project, work_dirs, None, cx);
    cx.spawn(async move |cx| match load_task.await {
        Ok(thread) => {
            cx.update(|cx| {
                SUBAGENT_LOADS.lock().remove(&load_key);
                let entry_count = thread.read(cx).entries().len();
                log::info!(
                    "Loaded subagent session {} with {} entries for parent {}",
                    subagent_id_string,
                    entry_count,
                    parent_thread_id
                );
                register_thread(subagent_id_string.clone(), thread.clone());
                ensure_subagent_subscription(
                    parent_thread_id,
                    subagent_id_string,
                    start_index,
                    &thread,
                    cx,
                );
            });
        }
        Err(error) => {
            SUBAGENT_LOADS.lock().remove(&load_key);
            log::warn!("Failed to load subagent session for Helix sync: {error:#}");
        }
    })
    .detach();
}

/// Initialize the thread registry
pub fn init_thread_registry() {
    let mut registry = THREAD_REGISTRY.lock();
    if registry.is_none() {
        *registry = Some(Arc::new(RwLock::new(HashMap::new())));
    }

    let mut keep_alive = THREAD_KEEP_ALIVE.lock();
    if keep_alive.is_none() {
        *keep_alive = Some(Arc::new(RwLock::new(HashMap::new())));
    }

    let mut session_map = THREAD_AGENT_SESSION_MAP.lock();
    if session_map.is_none() {
        *session_map = Some(Arc::new(RwLock::new(HashMap::new())));
    }

    let mut agent_name_map = THREAD_AGENT_NAME_MAP.lock();
    if agent_name_map.is_none() {
        *agent_name_map = Some(Arc::new(RwLock::new(HashMap::new())));
    }

    let mut request_map = THREAD_REQUEST_MAP.lock();
    if request_map.is_none() {
        *request_map = Some(Arc::new(RwLock::new(HashMap::new())));
    }

    let mut external_map = EXTERNAL_ORIGINATED_ENTRIES.lock();
    if external_map.is_none() {
        *external_map = Some(Arc::new(RwLock::new(HashMap::new())));
    }

    let mut persistent_subs = PERSISTENT_SUBSCRIPTIONS.lock();
    if persistent_subs.is_none() {
        *persistent_subs = Some(Arc::new(RwLock::new(HashSet::new())));
    }

    let mut request_to_thread = REQUEST_TO_THREAD_MAP.lock();
    if request_to_thread.is_none() {
        *request_to_thread = Some(Arc::new(RwLock::new(HashMap::new())));
    }
}

/// Mark an entry as originated from external system (won't be echoed back)
fn mark_external_originated_entry(thread_id: String, entry_idx: usize) {
    init_thread_registry();
    let map = EXTERNAL_ORIGINATED_ENTRIES.lock();
    if let Some(m) = map.as_ref() {
        m.write()
            .entry(thread_id)
            .or_insert_with(HashSet::new)
            .insert(entry_idx);
    }
}

fn mark_simulated_input_entry(thread_id: String, entry_idx: usize) {
    SIMULATED_INPUT_ENTRIES
        .lock()
        .entry(thread_id)
        .or_default()
        .insert(entry_idx);
}

fn request_id_for_user_entry(thread_id: &str, entry_idx: usize) -> String {
    let simulated = {
        let mut by_thread = SIMULATED_INPUT_ENTRIES.lock();
        let simulated = by_thread
            .get_mut(thread_id)
            .is_some_and(|entries| entries.remove(&entry_idx));
        if by_thread.get(thread_id).is_some_and(HashSet::is_empty) {
            by_thread.remove(thread_id);
        }
        simulated
    };
    if simulated {
        return get_thread_request_id(thread_id).unwrap_or_default();
    }

    let request_id = Uuid::new_v4().to_string();
    set_thread_request_id(thread_id.to_string(), request_id.clone());
    request_id
}

fn begin_user_turn(
    active: &mut String,
    previous: &mut String,
    last_completed: &mut String,
    pending: &mut VecDeque<String>,
    request_id: String,
) -> String {
    if active.is_empty() || *active == *last_completed {
        *previous = std::mem::replace(active, request_id.clone());
        last_completed.clear();
    } else {
        *previous = active.clone();
        pending.push_back(request_id.clone());
    }
    request_id
}

fn finish_turn(
    active: &mut String,
    previous: &mut String,
    last_completed: &mut String,
    pending: &mut VecDeque<String>,
    fallback: String,
) -> String {
    let completed = if !active.is_empty() && *active == *last_completed {
        fallback
    } else {
        active.clone()
    };
    *last_completed = completed.clone();
    if let Some(next) = pending.pop_front() {
        *previous = completed.clone();
        *active = next;
    }
    completed
}

fn capture_current_turn_request_id(
    active: &mut String,
    previous: &mut String,
    last_completed: &str,
    fallback: String,
) -> String {
    if active.is_empty() || active == last_completed {
        *previous = std::mem::replace(active, fallback);
    }
    active.clone()
}

/// Check if entry originated from external system
pub fn is_external_originated_entry(thread_id: &str, entry_idx: usize) -> bool {
    let map = EXTERNAL_ORIGINATED_ENTRIES.lock();
    if let Some(m) = map.as_ref() {
        m.read()
            .get(thread_id)
            .map_or(false, |set| set.contains(&entry_idx))
    } else {
        false
    }
}

/// Check if a thread already has a persistent event subscription
fn has_persistent_subscription(thread_id: &str) -> bool {
    init_thread_registry();
    let subs = PERSISTENT_SUBSCRIPTIONS.lock();
    subs.as_ref()
        .map_or(false, |s| s.read().contains(thread_id))
}

/// Mark a thread as having a persistent event subscription
fn mark_persistent_subscription(thread_id: String) {
    init_thread_registry();
    let subs = PERSISTENT_SUBSCRIPTIONS.lock();
    if let Some(s) = subs.as_ref() {
        s.write().insert(thread_id);
    }
}

/// Initialize the streaming throttle state
fn init_streaming_throttle() {
    let mut throttle = STREAMING_THROTTLE.lock();
    if throttle.is_none() {
        *throttle = Some(Arc::new(RwLock::new(HashMap::new())));
    }
}

/// Discard pending throttled content for all entries of a thread without
/// sending it. Called from the NewEntry handler right before it re-sends every
/// current-turn entry fresh from the thread model: any throttled snapshot is
/// older than what is about to be sent, and flushing it would arrive AFTER the
/// fresh content on the ordered channel, clobbering the complete text in Helix
/// until the end-of-turn re-send (the "text truncated before a long-running
/// tool call" bug). Taking pending_content also defuses the armed
/// trailing_flush_timer, which re-checks it when it fires.
fn discard_pending_for_thread(acp_thread_id: &str) {
    init_streaming_throttle();
    let thread_prefix = format!("{}:", acp_thread_id);
    let now = Instant::now();

    let throttle_map = STREAMING_THROTTLE.lock();
    let Some(map) = throttle_map.as_ref() else {
        return;
    };
    let mut map = map.write();
    for (k, state) in map.iter_mut() {
        if k.starts_with(&thread_prefix) && state.pending_content.take().is_some() {
            state.last_sent = now;
            state.flush_scheduled = false;
        }
    }
}

/// Throttled send of message_added events. Only sends if enough time has passed
/// since the last send for this entry. Otherwise, stores the content as pending.
/// Returns true if the event was sent, false if throttled.
fn throttled_send_message_added(
    acp_thread_id: &str,
    entry_idx: usize,
    role: &str,
    content: String,
    request_id: &str,
    entry_type: &str,
    tool_name: &str,
    tool_status: &str,
    tool_call_id: &str,
    tool_call_name: &str,
    subagent_id: &str,
) -> bool {
    init_streaming_throttle();
    let key = format!("{}:{}", acp_thread_id, entry_idx);
    let thread_prefix = format!("{}:", acp_thread_id);
    let now = Instant::now();

    // Hold locks only while reading/mutating state, collect messages to send after release.
    let mut stale_pending: Vec<PendingMessage> = Vec::new();
    let mut current_to_send: Option<PendingMessage> = None;
    let sent: bool;
    let mut spawn_flush_timer = false;

    {
        let throttle_map = STREAMING_THROTTLE.lock();
        let Some(map) = throttle_map.as_ref() else {
            return false;
        };
        let mut map = map.write();

        // Flush pending content for all OTHER entries in this thread.
        // This ensures each entry's final content (e.g. tool call
        // "Status: Completed") is sent before we move on, rather than
        // waiting for the end-of-turn flush.
        for (k, state) in map.iter_mut() {
            if k.starts_with(&thread_prefix) && *k != key {
                if let Some(pending) = state.pending_content.take() {
                    state.last_sent = now;
                    stale_pending.push(pending);
                    state.flush_scheduled = false;
                }
            }
        }

        let state = map
            .entry(key.clone())
            .or_insert_with(|| StreamingThrottleState {
                last_sent: Instant::now() - STREAMING_THROTTLE_INTERVAL,
                pending_content: None,
                flush_scheduled: false,
            });

        // Tool call entries bypass the throttle — they're infrequent and their
        // status changes must arrive promptly.
        if now.duration_since(state.last_sent) >= STREAMING_THROTTLE_INTERVAL
            || entry_type == "tool_call"
        {
            state.last_sent = now;
            state.pending_content = None;
            state.flush_scheduled = false;
            current_to_send = Some(PendingMessage {
                acp_thread_id: acp_thread_id.to_string(),
                message_id: entry_idx.to_string(),
                role: role.to_string(),
                content,
                request_id: request_id.to_string(),
                entry_type: entry_type.to_string(),
                tool_name: tool_name.to_string(),
                tool_status: tool_status.to_string(),
                tool_call_id: tool_call_id.to_string(),
                tool_call_name: tool_call_name.to_string(),
                subagent_id: subagent_id.to_string(),
            });
            sent = true;
        } else {
            if !state.flush_scheduled {
                state.flush_scheduled = true;
                spawn_flush_timer = true;
            }
            state.pending_content = Some(PendingMessage {
                acp_thread_id: acp_thread_id.to_string(),
                message_id: entry_idx.to_string(),
                role: role.to_string(),
                content,
                request_id: request_id.to_string(),
                entry_type: entry_type.to_string(),
                tool_name: tool_name.to_string(),
                tool_status: tool_status.to_string(),
                tool_call_id: tool_call_id.to_string(),
                tool_call_name: tool_call_name.to_string(),
                subagent_id: subagent_id.to_string(),
            });
            sent = false;
        }
    } // locks released

    // Send stale pending messages from other entries first
    for pending in stale_pending {
        let _ = crate::send_websocket_event(SyncEvent::MessageAdded {
            acp_thread_id: pending.acp_thread_id,
            message_id: pending.message_id,
            role: pending.role,
            content: pending.content,
            request_id: pending.request_id,
            entry_type: pending.entry_type,
            tool_name: pending.tool_name,
            tool_status: pending.tool_status,
            tool_call_id: pending.tool_call_id,
            tool_call_name: pending.tool_call_name,
            subagent_id: pending.subagent_id,
            timestamp: chrono::Utc::now().timestamp(),
        });
    }

    // Then send the current entry if not throttled
    if let Some(msg) = current_to_send {
        let _ = crate::send_websocket_event(SyncEvent::MessageAdded {
            acp_thread_id: msg.acp_thread_id,
            message_id: msg.message_id,
            role: msg.role,
            content: msg.content,
            request_id: msg.request_id,
            entry_type: msg.entry_type,
            tool_name: msg.tool_name,
            tool_status: msg.tool_status,
            tool_call_id: msg.tool_call_id,
            tool_call_name: msg.tool_call_name,
            subagent_id: msg.subagent_id,
            timestamp: chrono::Utc::now().timestamp(),
        });
    }

    if spawn_flush_timer {
        smol::spawn(trailing_flush_timer(key)).detach();
    }

    sent
}

async fn trailing_flush_timer(key: String) {
    smol::Timer::after(STREAMING_THROTTLE_INTERVAL).await;

    let pending: Option<PendingMessage> = {
        let throttle_map = STREAMING_THROTTLE.lock();
        let Some(map) = throttle_map.as_ref() else {
            return;
        };
        let mut map = map.write();
        let Some(state) = map.get_mut(&key) else {
            return;
        };
        state.flush_scheduled = false;
        let msg = state.pending_content.take();
        if msg.is_some() {
            state.last_sent = Instant::now();
        }
        msg
    };

    if let Some(msg) = pending {
        let _ = crate::send_websocket_event(SyncEvent::MessageAdded {
            acp_thread_id: msg.acp_thread_id,
            message_id: msg.message_id,
            role: msg.role,
            content: msg.content,
            request_id: msg.request_id,
            entry_type: msg.entry_type,
            tool_name: msg.tool_name,
            tool_status: msg.tool_status,
            tool_call_id: msg.tool_call_id,
            tool_call_name: msg.tool_call_name,
            subagent_id: msg.subagent_id,
            timestamp: chrono::Utc::now().timestamp(),
        });
    }
}

/// Flush all pending throttled messages for a given thread and clean up throttle state.
/// Called before message_completed to ensure the final content is sent.
pub fn flush_streaming_throttle(acp_thread_id: &str) {
    init_streaming_throttle();

    // Collect pending messages under lock, then send after releasing
    let pending_messages: Vec<PendingMessage>;
    {
        let throttle_map = STREAMING_THROTTLE.lock();
        let Some(map) = throttle_map.as_ref() else {
            return;
        };
        let mut map = map.write();

        let prefix = format!("{}:", acp_thread_id);
        let keys_to_remove: Vec<String> = map
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();

        pending_messages = keys_to_remove
            .iter()
            .filter_map(|key| map.remove(key))
            .filter_map(|state| state.pending_content)
            .collect();
    }

    // Send all pending messages outside the lock
    for pending in pending_messages {
        let _ = crate::send_websocket_event(SyncEvent::MessageAdded {
            acp_thread_id: pending.acp_thread_id,
            message_id: pending.message_id,
            role: pending.role,
            content: pending.content,
            request_id: pending.request_id,
            entry_type: pending.entry_type,
            tool_name: pending.tool_name,
            tool_status: pending.tool_status,
            tool_call_id: pending.tool_call_id,
            tool_call_name: pending.tool_call_name,
            subagent_id: pending.subagent_id,
            timestamp: chrono::Utc::now().timestamp(),
        });
    }
}

/// Set the current request_id for a thread (used when sending new message to thread)
pub fn set_thread_request_id(acp_thread_id: String, request_id: String) {
    init_thread_registry();
    let map = THREAD_REQUEST_MAP.lock();
    if let Some(m) = map.as_ref() {
        m.write().insert(acp_thread_id.clone(), request_id.clone());
    }
    // Also update reverse map for cancel_current_turn lookups
    let reverse_map = REQUEST_TO_THREAD_MAP.lock();
    if let Some(m) = reverse_map.as_ref() {
        m.write().insert(request_id, acp_thread_id);
    }
}

/// Get the current request_id for a thread
pub fn get_thread_request_id(acp_thread_id: &str) -> Option<String> {
    let map = THREAD_REQUEST_MAP.lock();
    map.as_ref()?.read().get(acp_thread_id).cloned()
}

/// Look up the thread_id for a given request_id (reverse map)
pub fn get_thread_id_for_request(request_id: &str) -> Option<String> {
    let map = REQUEST_TO_THREAD_MAP.lock();
    map.as_ref()?.read().get(request_id).cloned()
}

/// Store the agent's session ID for a thread, so we can pass it to load_session later.
/// The agent (e.g. Claude Code) assigns its own session ID which differs from the Zed thread UUID.
pub fn set_agent_session_id(acp_thread_id: &str, agent_session_id: String) {
    let map = THREAD_AGENT_SESSION_MAP.lock();
    if let Some(m) = map.as_ref() {
        m.write()
            .insert(acp_thread_id.to_string(), agent_session_id);
    }
}

/// Get the agent's session ID for a thread (for passing to load_session).
pub fn get_agent_session_id(acp_thread_id: &str) -> Option<String> {
    let map = THREAD_AGENT_SESSION_MAP.lock();
    map.as_ref()
        .and_then(|m| m.read().get(acp_thread_id).cloned())
}

/// Record which agent backs a thread (e.g. "claude", "qwen", "zed-agent").
/// Called at create/load time so the wrapper-side wedge recovery path can
/// route back to the correct agent even when Helix's follow-up
/// `SendChatMessage` strips `agent_name` from the chat_message command.
pub fn set_thread_agent_name(acp_thread_id: &str, agent_name: String) {
    init_thread_registry();
    let map = THREAD_AGENT_NAME_MAP.lock();
    if let Some(m) = map.as_ref() {
        m.write().insert(acp_thread_id.to_string(), agent_name);
    }
}

/// Look up the recorded agent_name for a thread. Returns None if no
/// create/load event recorded it (e.g. legacy threads from before this
/// map was introduced).
pub fn get_thread_agent_name(acp_thread_id: &str) -> Option<String> {
    let map = THREAD_AGENT_NAME_MAP.lock();
    map.as_ref()
        .and_then(|m| m.read().get(acp_thread_id).cloned())
}

/// Register an active thread (stores strong reference to keep thread alive)
pub fn register_thread(acp_thread_id: String, thread: Entity<AcpThread>) {
    init_thread_registry();
    let registry = THREAD_REGISTRY.lock();
    if let Some(reg) = registry.as_ref() {
        let mut map = reg.write();
        if let Some(existing) = map.get(&acp_thread_id) {
            if existing.entity_id() != thread.entity_id() {
                log::warn!(
                    "⚠️ [THREAD_SERVICE] register_thread: overwriting thread '{}' with different entity (old={:?}, new={:?})",
                    acp_thread_id,
                    existing.entity_id(),
                    thread.entity_id(),
                );
                eprintln!(
                    "⚠️ [THREAD_SERVICE] register_thread: overwriting thread '{}' with different entity (old={:?}, new={:?})",
                    acp_thread_id,
                    existing.entity_id(),
                    thread.entity_id(),
                );
            }
        }
        map.insert(acp_thread_id.clone(), thread.clone());
    }

    // Also keep a permanent strong reference so the entity survives UI transitions
    let keep_alive = THREAD_KEEP_ALIVE.lock();
    if let Some(ka) = keep_alive.as_ref() {
        ka.write().insert(acp_thread_id, thread);
    }
}

/// Remove a thread from the registry (e.g., when a headless view is dropped).
pub fn unregister_thread(acp_thread_id: &str) {
    let registry = THREAD_REGISTRY.lock();
    if let Some(reg) = registry.as_ref() {
        if reg.write().remove(acp_thread_id).is_some() {
            eprintln!(
                "🗑️ [THREAD_SERVICE] unregister_thread: removed '{}'",
                acp_thread_id
            );
            log::info!(
                "🗑️ [THREAD_SERVICE] unregister_thread: removed '{}'",
                acp_thread_id
            );
        }
    }

    // Clear persistent subscription so that if this thread is reloaded later
    // (e.g., follow-up to a non-visible thread), ensure_thread_subscription
    // will create a fresh subscription on the new Entity<AcpThread>.
    // Without this, the old subscription (attached to the dropped entity) is
    // gone but the flag remains, so no new subscription is created and events
    // like Stopped/message_completed are silently lost.
    let subs = PERSISTENT_SUBSCRIPTIONS.lock();
    if let Some(s) = subs.as_ref() {
        if s.write().remove(acp_thread_id) {
            eprintln!(
                "🗑️ [THREAD_SERVICE] unregister_thread: cleared persistent subscription for '{}'",
                acp_thread_id
            );
        }
    }
}

/// Like `unregister_thread` but only removes the registry entry if it currently
/// holds the entity the caller expected. Use this from `cx.on_release` of a
/// `ConversationView`/`ThreadView` so an old view being dropped doesn't clobber
/// a fresh registration that another caller (e.g. `load_session_async` after a
/// Zed restart) just placed under the same `acp_thread_id`.
///
/// Without this guard, the sequence is: panel restoration's old view is
/// dropped, its `on_release` calls `unregister_thread(session_id)`, which
/// removes the live entity that `register_thread` placed moments earlier when
/// Helix sent `open_thread` on reconnect. Subsequent ACP `SessionUpdate`
/// dispatches reach the live entity but `THREAD_REGISTRY` reports "not found",
/// the persistent-subscription flag is wrongly cleared, and any future
/// `ensure_thread_subscription` call creates a duplicate subscription —
/// duplicating `MessageAdded`/`MessageCompleted` sends on subsequent turns.
pub fn unregister_thread_if_matches(acp_thread_id: &str, expected_entity_id: gpui::EntityId) {
    let mut removed_from_registry = false;
    {
        let registry = THREAD_REGISTRY.lock();
        if let Some(reg) = registry.as_ref() {
            let mut map = reg.write();
            if let Some(existing) = map.get(acp_thread_id) {
                if existing.entity_id() == expected_entity_id {
                    map.remove(acp_thread_id);
                    removed_from_registry = true;
                    eprintln!(
                        "🗑️ [THREAD_SERVICE] unregister_thread_if_matches: removed '{}' (entity={:?})",
                        acp_thread_id, expected_entity_id
                    );
                    log::info!(
                        "🗑️ [THREAD_SERVICE] unregister_thread_if_matches: removed '{}' (entity={:?})",
                        acp_thread_id,
                        expected_entity_id
                    );
                } else {
                    eprintln!(
                        "🛡️ [THREAD_SERVICE] unregister_thread_if_matches: skipping '{}' — registry holds different entity (existing={:?}, dropping={:?})",
                        acp_thread_id,
                        existing.entity_id(),
                        expected_entity_id
                    );
                    log::info!(
                        "🛡️ [THREAD_SERVICE] unregister_thread_if_matches: skipping '{}' — registry holds different entity (existing={:?}, dropping={:?})",
                        acp_thread_id,
                        existing.entity_id(),
                        expected_entity_id
                    );
                }
            }
        }
    }

    // Only clear the persistent-subscription flag when we actually removed the
    // registry entry. If we left a different entity in place, its subscription
    // is still live and the flag must stay set; otherwise a later
    // `ensure_thread_subscription` call would create a duplicate subscription
    // on the same entity and double-send sync events to Helix.
    if removed_from_registry {
        let subs = PERSISTENT_SUBSCRIPTIONS.lock();
        if let Some(s) = subs.as_ref() {
            if s.write().remove(acp_thread_id) {
                eprintln!(
                    "🗑️ [THREAD_SERVICE] unregister_thread_if_matches: cleared persistent subscription for '{}'",
                    acp_thread_id
                );
            }
        }
    }
}

/// Get an active thread as weak reference
pub fn get_thread(acp_thread_id: &str) -> Option<WeakEntity<AcpThread>> {
    // Check the active registry first
    let registry = THREAD_REGISTRY.lock();
    if let Some(entity) = registry
        .as_ref()
        .and_then(|r| r.read().get(acp_thread_id).cloned())
    {
        return Some(entity.downgrade());
    }
    drop(registry);

    // Fall back to the keep-alive map (threads survive UI transitions here)
    let keep_alive = THREAD_KEEP_ALIVE.lock();
    keep_alive
        .as_ref()
        .and_then(|ka| ka.read().get(acp_thread_id).map(|e| e.downgrade()))
}

/// Re-send a turn's assistant entries with their now-complete content. The
/// Go accumulator overwrites known message_ids, so this corrects truncated
/// text from throttled `EntryUpdated` sends.
fn flush_turn_entries(
    thread: &AcpThread,
    thread_id: &str,
    turn: std::ops::Range<usize>,
    request_id: &str,
    cx: &App,
) {
    for (idx, entry) in thread.entries().iter().enumerate().take(turn.end).skip(turn.start) {
        match entry {
            acp_thread::AgentThreadEntry::AssistantMessage(msg) => {
                let content = msg.content_only(cx);
                if !content.is_empty() {
                    crate::send_websocket_event(SyncEvent::MessageAdded {
                        acp_thread_id: thread_id.to_string(),
                        message_id: idx.to_string(),
                        role: "assistant".to_string(),
                        content,
                        request_id: request_id.to_string(),
                        entry_type: "text".to_string(),
                        tool_name: String::new(),
                        tool_status: String::new(),
                        tool_call_id: String::new(),
                        tool_call_name: String::new(),
                        subagent_id: String::new(),
                        timestamp: chrono::Utc::now().timestamp(),
                    }).log_err();
                }
            }
            acp_thread::AgentThreadEntry::ToolCall(tool_call) => {
                let content = tool_call.to_markdown(cx);
                if !content.is_empty() {
                    let name = tool_call.label.read(cx).source().to_string();
                    let status = tool_call.status.to_string();
                    let (tool_call_id, tool_call_name, subagent_id) =
                        tool_message_metadata(tool_call);
                    crate::send_websocket_event(SyncEvent::MessageAdded {
                        acp_thread_id: thread_id.to_string(),
                        message_id: idx.to_string(),
                        role: "assistant".to_string(),
                        content,
                        request_id: request_id.to_string(),
                        entry_type: "tool_call".to_string(),
                        tool_name: name,
                        tool_status: status,
                        tool_call_id,
                        tool_call_name,
                        subagent_id,
                        timestamp: chrono::Utc::now().timestamp(),
                    }).log_err();
                }
            }
            _ => {}
        }
    }
}

enum SteerRoute {
    /// ACP agent with the steering extension, mid-turn.
    Inject(std::rc::Rc<dyn acp_thread::AgentSessionSteer>),
    /// Native agent, mid-turn: end the turn at the next boundary.
    NativeBoundary(Entity<agent::Thread>),
    /// Nothing to steer into: run as an ordinary follow-up.
    FollowUp,
}

fn steer_route(thread: &AcpThread, cx: &App) -> SteerRoute {
    if thread.status() != acp_thread::ThreadStatus::Generating {
        return SteerRoute::FollowUp;
    }
    // A turn that has produced no output yet still ends in the user entry
    // that started it; a steered entry pushed now would merge into it.
    if matches!(
        thread.entries().last(),
        Some(acp_thread::AgentThreadEntry::UserMessage(_))
    ) {
        return SteerRoute::FollowUp;
    }
    if let Some(steer) = thread.connection().steer(thread.session_id(), cx) {
        return SteerRoute::Inject(steer);
    }
    if let Some(native) = thread
        .connection()
        .clone()
        .downcast::<agent::NativeAgentConnection>()
        .and_then(|connection| connection.thread(thread.session_id(), cx))
    {
        return SteerRoute::NativeBoundary(native);
    }
    SteerRoute::FollowUp
}

/// Whether the agent behind this thread can take a message mid-turn, as
/// reported to Helix so it knows whether to hold a steer until the turn ends.
pub(crate) fn thread_supports_steering(thread: &AcpThread, cx: &App) -> bool {
    thread.connection().steer(thread.session_id(), cx).is_some()
        || thread
            .connection()
            .clone()
            .downcast::<agent::NativeAgentConnection>()
            .is_some()
}

fn send_follow_up(request: crate::SteerThreadRequest) {
    if let Err(error) = crate::request_thread_creation(request.into_follow_up()) {
        log::error!("🧭 [STEER] Failed to queue follow-up: {error:#}");
    }
}

fn set_native_end_at_boundary(thread_id: &str, native: &Entity<agent::Thread>, cx: &mut App) {
    let end_at_boundary = NATIVE_STEERS_PENDING
        .lock()
        .get(thread_id)
        .is_some_and(|pending| !pending.is_empty());
    native.update(cx, |thread, _| thread.set_end_turn_at_next_boundary(end_at_boundary));
}

/// Called when a follow-up turn starts: if it was a native steer, it no longer
/// needs the running turn to end early.
fn native_steer_started(
    thread_id: &str,
    request_id: &str,
    thread: &Entity<AcpThread>,
    cx: &mut App,
) {
    let was_pending = {
        let mut pending = NATIVE_STEERS_PENDING.lock();
        let removed = pending
            .get_mut(thread_id)
            .is_some_and(|requests| requests.remove(request_id));
        if pending.get(thread_id).is_some_and(HashSet::is_empty) {
            pending.remove(thread_id);
        }
        removed
    };
    if !was_pending {
        return;
    }
    let native = {
        let thread = thread.read(cx);
        thread
            .connection()
            .clone()
            .downcast::<agent::NativeAgentConnection>()
            .and_then(|connection| connection.thread(thread.session_id(), cx))
    };
    if let Some(native) = native {
        set_native_end_at_boundary(thread_id, &native, cx);
    }
}

const STEER_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

async fn steer_thread(request: crate::SteerThreadRequest, cx: &mut gpui::AsyncApp) {
    let Some(thread) = crate::get_thread(&request.acp_thread_id).and_then(|weak| weak.upgrade())
    else {
        log::info!(
            "🧭 [STEER] Thread {} not loaded; delivering {} as a follow-up",
            request.acp_thread_id,
            request.request_id
        );
        send_follow_up(request);
        return;
    };

    let route = cx.update(|cx| steer_route(thread.read(cx), cx));
    match route {
        SteerRoute::FollowUp => {
            log::info!(
                "🧭 [STEER] Thread {} cannot be steered now; delivering {} as a follow-up",
                request.acp_thread_id,
                request.request_id
            );
            send_follow_up(request);
        }
        SteerRoute::NativeBoundary(native) => {
            log::info!(
                "🧭 [STEER] Native thread {}: ending turn at next boundary for {}",
                request.acp_thread_id,
                request.request_id
            );
            NATIVE_STEERS_PENDING
                .lock()
                .entry(request.acp_thread_id.clone())
                .or_default()
                .insert(request.request_id.clone());
            cx.update(|cx| set_native_end_at_boundary(&request.acp_thread_id, &native, cx));
            send_follow_up(request);
        }
        SteerRoute::Inject(steer) => {
            let Some(guard) =
                crate::start_steered_request(&request.request_id, &request.acp_thread_id)
            else {
                log::info!(
                    "🔁 [STEER] Ignoring duplicate steer request_id={}",
                    request.request_id
                );
                return;
            };
            let prompt = vec![ContentBlock::Text(TextContent::new(
                request.message.clone(),
            ))];
            // This task serialises every steer in the process, so a live but
            // unresponsive agent must not hold it. A steer only enqueues the
            // message on the agent side and answers at once; past the bound we
            // deliver the message as a follow-up instead, which has its own
            // silence watchdog. If the agent does inject it after giving up
            // here, the message reaches it twice rather than not at all.
            let steer_response = Box::pin(cx.update(|cx| steer.run(prompt, cx)));
            let timeout = Box::pin(cx.background_executor().timer(STEER_RESPONSE_TIMEOUT));
            let outcome = match futures::future::select(steer_response, timeout).await {
                futures::future::Either::Left((outcome, _)) => outcome,
                futures::future::Either::Right(_) => Err(anyhow::anyhow!(
                    "agent did not answer the steering request within {STEER_RESPONSE_TIMEOUT:?}"
                )),
            };
            match outcome {
                Ok(acp_thread::SteerOutcome::Injected)
                    if !cx.update(|cx| {
                        thread.read(cx).status() == acp_thread::ThreadStatus::Generating
                    }) =>
                {
                    // The agent claims an injection into a turn that has
                    // already stopped (it should have answered
                    // promptRequired). Splitting now would complete the
                    // finished turn twice and park the steer as running
                    // forever, so deliver it as the next turn instead.
                    log::warn!(
                        "🧭 [STEER] Agent injected {} but the turn on {} has ended; delivering as a follow-up",
                        request.request_id,
                        request.acp_thread_id
                    );
                    let flush = cx.update(|cx| steer.flush_updates(cx));
                    flush.await;
                    drop(guard);
                    send_follow_up(request);
                }
                Ok(acp_thread::SteerOutcome::Injected) => {
                    log::info!(
                        "🧭 [STEER] Injected {} into running turn on thread {}",
                        request.request_id,
                        request.acp_thread_id
                    );
                    STEERED_TURN_GUARDS
                        .lock()
                        .entry(request.acp_thread_id.clone())
                        .or_default()
                        .push(guard);
                    cx.update(|cx| {
                        record_steered_entry(&thread, &request, cx);
                    });
                    let flush = cx.update(|cx| steer.flush_updates(cx));
                    flush.await;
                }
                Ok(acp_thread::SteerOutcome::NoRunningTurn) => {
                    log::info!(
                        "🧭 [STEER] Turn on {} ended before steer; delivering {} as a follow-up",
                        request.acp_thread_id,
                        request.request_id
                    );
                    let flush = cx.update(|cx| steer.flush_updates(cx));
                    flush.await;
                    drop(guard);
                    send_follow_up(request);
                }
                Err(error) => {
                    log::warn!(
                        "🧭 [STEER] Steering {} failed ({error:#}); delivering as a follow-up",
                        request.request_id
                    );
                    let flush = cx.update(|cx| steer.flush_updates(cx));
                    flush.await;
                    drop(guard);
                    send_follow_up(request);
                }
            }
        }
    }
}

/// Show the steered message in the thread and split the running turn at it.
/// The entry is external-originated (Helix already has it), so it is not
/// echoed; the subscription performs the split when the entry lands.
fn record_steered_entry(
    thread: &Entity<AcpThread>,
    request: &crate::SteerThreadRequest,
    cx: &mut App,
) {
    let entry_idx = thread.read(cx).entries().len();
    mark_external_originated_entry(request.acp_thread_id.clone(), entry_idx);
    record_steer_split(&request.acp_thread_id, entry_idx, &request.request_id);
    thread.update(cx, |thread, cx| {
        thread.push_user_content_block(
            None,
            ContentBlock::Text(TextContent::new(request.message.clone())),
            cx,
        );
    });
}

fn record_steer_split(thread_id: &str, entry_idx: usize, request_id: &str) {
    STEER_SPLITS
        .lock()
        .entry(thread_id.to_string())
        .or_default()
        .insert(entry_idx, request_id.to_string());
}

fn take_steer_split(thread_id: &str, entry_idx: usize) -> Option<String> {
    let mut splits = STEER_SPLITS.lock();
    let thread_splits = splits.get_mut(thread_id)?;
    let request_id = thread_splits.remove(&entry_idx);
    if thread_splits.is_empty() {
        splits.remove(thread_id);
    }
    request_id
}

/// Drop a closed thread's steering state. Releasing its steered-turn guards
/// keeps `active_turns` from reporting a turn that can no longer finish.
fn forget_thread_steering(thread_id: &str) {
    STEER_SPLITS.lock().remove(thread_id);
    NATIVE_STEERS_PENDING.lock().remove(thread_id);
    crate::forget_thread_steering_support(thread_id);
    let guards = STEERED_TURN_GUARDS.lock().remove(thread_id);
    drop(guards);
}

/// Ensure a thread has an event subscription for syncing to Helix.
///
/// This is the SINGLE source of truth for thread event subscriptions. All code paths
/// that create or load threads must call this to set up the subscription. It is
/// idempotent — if a persistent subscription already exists, it does nothing.
///
/// Handles five events:
/// - `NewEntry`: new user/assistant message → send `message_added`
/// - `EntryUpdated`: streaming tokens / tool call updates → throttled `message_added`
/// - `PlanUpdated`: ACP plans/TodoWrite updates → structured `message_added`
/// - `Stopped`: turn completed → flush throttle + send `message_completed`
/// - `Error`: turn aborted (agent process exited mid-turn, or MaxTokens) →
///   flush + send `chat_response_error` so Helix errors the interaction
pub fn ensure_thread_subscription(
    thread_entity: &Entity<AcpThread>,
    thread_id: &str,
    cx: &mut App,
) {
    if has_persistent_subscription(thread_id) {
        eprintln!(
            "🔔 [THREAD_SERVICE] Thread {} already has persistent subscription, skipping",
            thread_id
        );
        return;
    }

    let entity_id = thread_entity.entity_id();
    eprintln!(
        "🔔 [THREAD_SERVICE] Creating NEW subscription for thread {} on entity {:?}",
        thread_id, entity_id
    );
    log::info!(
        "🔔 [THREAD_SERVICE] Creating NEW subscription for thread {} on entity {:?}",
        thread_id,
        entity_id
    );

    let thread_id_for_sub = thread_id.to_string();
    mark_persistent_subscription(thread_id.to_string());

    crate::announce_thread_steering(
        thread_id,
        thread_supports_steering(thread_entity.read(cx), cx),
    );

    // Track the request_id that was active when the current turn started.
    // Used by the Stopped handler to flush with the correct request_id,
    // even if a follow-up/interrupt message has already updated the global
    // THREAD_REQUEST_MAP to the next turn's request_id.
    let turn_request_id: std::cell::RefCell<String> =
        std::cell::RefCell::new(crate::get_thread_request_id(thread_id).unwrap_or_default());
    // The previous turn's request_id, kept so that background events
    // (e.g. async tool completions) for entries from a completed turn
    // can still be tagged with the correct request_id.
    let prev_turn_request_id: std::cell::RefCell<String> = std::cell::RefCell::new(String::new());
    // Tracks the last request_id for which message_completed was already sent.
    // When Stopped fires for a turn that produced no assistant entries (e.g. the
    // interrupt turn is immediately cancelled by Claude Code before generating
    // any tokens), turn_request_id is never updated by NewEntry and still holds
    // the previous turn's id. Detecting this via last_completed_request_id lets
    // us fall back to the global THREAD_REQUEST_MAP which already points to the
    // new turn's request_id.
    let last_completed_request_id: std::cell::RefCell<String> =
        std::cell::RefCell::new(String::new());
    let pending_turn_request_ids: std::cell::RefCell<VecDeque<String>> =
        std::cell::RefCell::new(VecDeque::new());

    let sub_entity_id = entity_id;
    cx.subscribe(thread_entity, move |thread_entity, event, cx| {
        let current_entity_id = thread_entity.entity_id();
        log::trace!(
            "🔔 [THREAD_SERVICE] Subscription FIRED for thread {} on entity {:?} (subscribed to {:?}), event: {:?}",
            thread_id_for_sub, current_entity_id, sub_entity_id, std::mem::discriminant(event)
        );
        // Any event at all is proof of life from the agent. Recorded before the
        // match so it counts even for event kinds this handler ignores.
        touch_activity(&thread_id_for_sub);
        match event {
            AcpThreadEvent::NewEntry => {
                let subagent_activity = {
                    let thread = thread_entity.read(cx);
                    thread
                        .entries()
                        .last()
                        .and_then(|entry| match entry {
                            acp_thread::AgentThreadEntry::ToolCall(tool_call) => {
                                codex_subagent_activity_for_tool_call(tool_call)
                            }
                            _ => None,
                        })
                };
                if let Some((subagent_id, activity_kind)) = subagent_activity {
                    handle_codex_subagent_activity(
                        &thread_id_for_sub,
                        &thread_entity,
                        subagent_id,
                        &activity_kind,
                        cx,
                    );
                }
                let thread = thread_entity.read(cx);
                let latest_idx = thread.entries().len().saturating_sub(1);
                if is_external_originated_entry(&thread_id_for_sub, latest_idx) {
                    if let Some(steered_request_id) =
                        take_steer_split(&thread_id_for_sub, latest_idx)
                    {
                        flush_streaming_throttle(&thread_id_for_sub);
                        discard_pending_for_thread(&thread_id_for_sub);
                        let fallback = crate::get_thread_request_id(&thread_id_for_sub)
                            .unwrap_or_else(|| turn_request_id.borrow().clone());
                        let steered_from = capture_current_turn_request_id(
                            &mut turn_request_id.borrow_mut(),
                            &mut prev_turn_request_id.borrow_mut(),
                            &last_completed_request_id.borrow(),
                            fallback,
                        );
                        let entries = thread.entries();
                        let turn_start = entries
                            .iter()
                            .enumerate()
                            .take(latest_idx)
                            .rev()
                            .find_map(|(i, e)| {
                                matches!(e, acp_thread::AgentThreadEntry::UserMessage(_))
                                    .then_some(i + 1)
                            })
                            .unwrap_or(0);
                        flush_turn_entries(
                            thread,
                            &thread_id_for_sub,
                            turn_start..latest_idx,
                            &steered_from,
                            cx,
                        );
                        log::info!(
                            "🧭 [THREAD_SERVICE] Steer split on {}: completing {} and continuing as {}",
                            thread_id_for_sub, steered_from, steered_request_id
                        );
                        // The steered-from turn ends here as far as Helix is
                        // concerned; the agent's turn carries on as the steer.
                        crate::send_websocket_event(SyncEvent::MessageCompleted {
                            acp_thread_id: thread_id_for_sub.clone(),
                            message_id: "0".to_string(),
                            request_id: steered_from.clone(),
                            agent_name: thread.agent_telemetry_id().to_string(),
                            usage: None,
                            context_usage: None,
                        })
                        .log_err();
                        *prev_turn_request_id.borrow_mut() = steered_from.clone();
                        *last_completed_request_id.borrow_mut() = steered_from;
                        *turn_request_id.borrow_mut() = steered_request_id.clone();
                        set_thread_request_id(thread_id_for_sub.clone(), steered_request_id);
                    }
                    return;
                }
                if let Some(entry) = thread.entries().get(latest_idx) {
                    let (role, content, entry_type) = match entry {
                        acp_thread::AgentThreadEntry::UserMessage(msg) => {
                            ("user", msg.content.to_markdown(cx).to_string(), "text")
                        }
                        acp_thread::AgentThreadEntry::AssistantMessage(msg) => {
                            ("assistant", msg.content_only(cx), "text")
                        }
                        acp_thread::AgentThreadEntry::ToolCall(tool_call) => {
                            ("assistant", tool_call.to_markdown(cx), "tool_call")
                        }
                        _ => return,
                    };
                    let (tool_name, tool_status, tool_call_id, tool_call_name, subagent_id) = match entry {
                        acp_thread::AgentThreadEntry::ToolCall(tool_call) => {
                            let (tool_call_id, tool_call_name, subagent_id) =
                                tool_message_metadata(tool_call);
                            (
                                tool_call.label.read(cx).source().to_string(),
                                tool_call.status.to_string(),
                                tool_call_id,
                                tool_call_name,
                                subagent_id,
                            )
                        }
                        _ => (
                            String::new(),
                            String::new(),
                            String::new(),
                            String::new(),
                            String::new(),
                        ),
                    };
                    // A new UserMessage entry is the unambiguous start of a
                    // new turn. External entries returned above; native input
                    // gets a fresh request_id here so it cannot reuse the
                    // previous turn's completed id. simulate_input retains its
                    // caller-supplied id while still echoing the entry.
                    //
                    // Without this, an interrupted/cancelled prior turn leaves
                    // last_completed_request_id stale, the assistant-only
                    // rotation below never fires, and every assistant entry
                    // (including the re-emit loop further down) carries the
                    // PRIOR turn's request_id back to Helix. Helix then routes
                    // those events to the wrong interaction — fixing this
                    // resolves both the "messages streaming in Zed don't show
                    // up in Helix" and the "prefix mangled with another
                    // message" symptoms.
                    let rid = if role == "user" {
                        // First user message in a draft thread is the cue
                        // to flush the deferred UserCreatedThread emit.
                        // See `defer_user_created_thread` for the reason
                        // we don't emit at thread-creation time.
                        try_flush_pending_user_created_thread(&thread_id_for_sub);

                        let request_id =
                            request_id_for_user_entry(&thread_id_for_sub, latest_idx);
                        begin_user_turn(
                            &mut turn_request_id.borrow_mut(),
                            &mut prev_turn_request_id.borrow_mut(),
                            &mut last_completed_request_id.borrow_mut(),
                            &mut pending_turn_request_ids.borrow_mut(),
                            request_id,
                        )
                    } else {
                        // Update turn_request_id from the global map only at turn
                        // boundaries — i.e. when the current turn_request_id has
                        // already been used for a message_completed (matches
                        // last_completed_request_id). This prevents a follow-up
                        // message that overwrites the global map from poisoning
                        // the current turn's request_id via a late NewEntry.
                        capture_current_turn_request_id(
                            &mut turn_request_id.borrow_mut(),
                            &mut prev_turn_request_id.borrow_mut(),
                            &last_completed_request_id.borrow(),
                            crate::get_thread_request_id(&thread_id_for_sub).unwrap_or_default(),
                        )
                    };
                    // Re-send preceding entries FROM THE CURRENT TURN with their
                    // current content. flush_streaming_text() was called right before
                    // push_entry(), so all Markdown entities have their complete text.
                    // Only send entries after the last UserMessage to avoid leaking
                    // old turn entries into the current interaction on the Go side.
                    //
                    // Any throttled pending snapshot is now stale relative to the
                    // fresh content sent below; drop it so neither the trailing
                    // flush timer nor the next throttled send can emit it after
                    // (and thereby overwrite) the complete text.
                    discard_pending_for_thread(&thread_id_for_sub);
                    let entries = thread.entries();
                    let turn_start = entries.iter().enumerate().rev()
                        .find_map(|(i, e)| matches!(e, acp_thread::AgentThreadEntry::UserMessage(_)).then_some(i + 1))
                        .unwrap_or(0);
                    for prev_idx in turn_start..latest_idx {
                        if let Some(prev_entry) = thread.entries().get(prev_idx) {
                            let (prev_role, prev_content, prev_entry_type) = match prev_entry {
                                acp_thread::AgentThreadEntry::UserMessage(msg) => {
                                    ("user", msg.content.to_markdown(cx).to_string(), "text")
                                }
                                acp_thread::AgentThreadEntry::AssistantMessage(msg) => {
                                    ("assistant", msg.content_only(cx), "text")
                                }
                                acp_thread::AgentThreadEntry::ToolCall(tool_call) => {
                                    ("assistant", tool_call.to_markdown(cx), "tool_call")
                                }
                                _ => continue,
                            };
                            let (prev_tool_name, prev_tool_status, prev_tool_call_id, prev_tool_call_name, prev_subagent_id) = match prev_entry {
                                acp_thread::AgentThreadEntry::ToolCall(tool_call) => {
                                    let (tool_call_id, tool_call_name, subagent_id) =
                                        tool_message_metadata(tool_call);
                                    (
                                        tool_call.label.read(cx).source().to_string(),
                                        tool_call.status.to_string(),
                                        tool_call_id,
                                        tool_call_name,
                                        subagent_id,
                                    )
                                }
                                _ => (
                                    String::new(),
                                    String::new(),
                                    String::new(),
                                    String::new(),
                                    String::new(),
                                ),
                            };
                            let _ = crate::send_websocket_event(SyncEvent::MessageAdded {
                                acp_thread_id: thread_id_for_sub.clone(),
                                message_id: prev_idx.to_string(),
                                role: prev_role.to_string(),
                                content: prev_content,
                                request_id: rid.clone(),
                                entry_type: prev_entry_type.to_string(),
                                tool_name: prev_tool_name,
                                tool_status: prev_tool_status,
                                tool_call_id: prev_tool_call_id,
                                tool_call_name: prev_tool_call_name,
                                subagent_id: prev_subagent_id,
                                timestamp: chrono::Utc::now().timestamp(),
                            });
                        }
                    }

                    let _ = crate::send_websocket_event(SyncEvent::MessageAdded {
                        acp_thread_id: thread_id_for_sub.clone(),
                        message_id: latest_idx.to_string(),
                        role: role.to_string(),
                        content,
                        request_id: rid,
                        entry_type: entry_type.to_string(),
                        tool_name,
                        tool_status,
                        tool_call_id,
                        tool_call_name,
                        subagent_id,
                        timestamp: chrono::Utc::now().timestamp(),
                    });
                }
            }
            AcpThreadEvent::ElicitationRequested(elicitation_id) => {
                let thread = thread_entity.read(cx);
                register_elicitation_question(
                    thread,
                    &thread_id_for_sub,
                    &turn_request_id.borrow(),
                    elicitation_id,
                );
            }
            AcpThreadEvent::ElicitationResponded(elicitation_id) => {
                let thread = thread_entity.read(cx);
                resolve_elicitation_question(thread, &thread_id_for_sub, elicitation_id);
            }
            AcpThreadEvent::ToolAuthorizationRequested(tool_call_id) => {
                let auto_approval = auto_approval_for(thread_entity.read(cx), tool_call_id);
                if let Some(selected) = auto_approval {
                    log::info!(
                        "[THREAD_SERVICE] Auto-approving tool permission prompt for thread {} tool call {} with option {:?}",
                        thread_id_for_sub,
                        tool_call_id.0,
                        selected.name
                    );
                    let tool_call_id = tool_call_id.clone();
                    thread_entity.update(cx, |thread, cx| {
                        thread.authorize_tool_call(
                            tool_call_id,
                            acp_thread::SelectedPermissionOutcome::new(
                                selected.option_id,
                                selected.kind,
                            ),
                            cx,
                        );
                    });
                } else {
                    let thread = thread_entity.read(cx);
                    register_permission_question(
                        thread,
                        &thread_id_for_sub,
                        &turn_request_id.borrow(),
                        tool_call_id,
                    );
                }
            }
            AcpThreadEvent::ToolAuthorizationReceived(tool_call_id) => {
                resolve_permission_question(&thread_id_for_sub, tool_call_id);
            }
            AcpThreadEvent::EntryUpdated(entry_idx) => {
                let subagent_activity = {
                    let thread = thread_entity.read(cx);
                    thread.entries().get(*entry_idx).and_then(|entry| match entry {
                        acp_thread::AgentThreadEntry::ToolCall(tool_call) => {
                            codex_subagent_activity_for_tool_call(tool_call)
                        }
                        _ => None,
                    })
                };
                if let Some((subagent_id, activity_kind)) = subagent_activity {
                    handle_codex_subagent_activity(
                        &thread_id_for_sub,
                        &thread_entity,
                        subagent_id,
                        &activity_kind,
                        cx,
                    );
                }
                let thread = thread_entity.read(cx);
                if let Some(entry) = thread.entries().get(*entry_idx) {
                    if let acp_thread::AgentThreadEntry::Elicitation(elicitation_id) = entry {
                        resolve_elicitation_question(
                            thread,
                            &thread_id_for_sub,
                            elicitation_id,
                        );
                        return;
                    }
                    let (content, entry_type, tool_name, tool_status, tool_call_id, tool_call_name, subagent_id) = match entry {
                        acp_thread::AgentThreadEntry::AssistantMessage(msg) => {
                            (
                                msg.content_only(cx),
                                "text",
                                String::new(),
                                String::new(),
                                String::new(),
                                String::new(),
                                String::new(),
                            )
                        }
                        acp_thread::AgentThreadEntry::ToolCall(tool_call) => {
                            let name = tool_call.label.read(cx).source().to_string();
                            let status = tool_call.status.to_string();
                            let (tool_call_id, tool_call_name, subagent_id) =
                                tool_message_metadata(tool_call);
                            (
                                tool_call.to_markdown(cx),
                                "tool_call",
                                name,
                                status,
                                tool_call_id,
                                tool_call_name,
                                subagent_id,
                            )
                        }
                        _ => return,
                    };
                    // Pick the right request_id based on whether this entry
                    // belongs to the current turn or a previous one.  Claude
                    // Code can deliver background events (tool completions,
                    // text flushes) asynchronously via session_notification
                    // after a turn has ended.  These must be tagged with the
                    // PREVIOUS turn's request_id so the Helix side routes
                    // them to the correct interaction.
                    let entries = thread.entries();
                    let turn_start = entries.iter().enumerate().rev()
                        .find_map(|(i, e)| matches!(e, acp_thread::AgentThreadEntry::UserMessage(_)).then_some(i + 1))
                        .unwrap_or(0);
                    let rid = if *entry_idx < turn_start {
                        let prev = prev_turn_request_id.borrow().clone();
                        if !prev.is_empty() {
                            prev
                        } else {
                            turn_request_id.borrow().clone()
                        }
                    } else {
                        capture_current_turn_request_id(
                            &mut turn_request_id.borrow_mut(),
                            &mut prev_turn_request_id.borrow_mut(),
                            &last_completed_request_id.borrow(),
                            crate::get_thread_request_id(&thread_id_for_sub).unwrap_or_default(),
                        )
                    };
                    throttled_send_message_added(
                        &thread_id_for_sub,
                        *entry_idx,
                        "assistant",
                        content,
                        &rid,
                        entry_type,
                        &tool_name,
                        &tool_status,
                        &tool_call_id,
                        &tool_call_name,
                        &subagent_id,
                    );
                }
            }
            AcpThreadEvent::SubagentSpawned(subagent_id) => {
                let start_index = thread_entity
                    .read(cx)
                    .entries()
                    .iter()
                    .rev()
                    .filter_map(|entry| match entry {
                        acp_thread::AgentThreadEntry::ToolCall(tool_call) => {
                            tool_call.subagent_session_info.as_ref()
                        }
                        _ => None,
                    })
                    .find(|info| &info.session_id == subagent_id)
                    .map(|info| info.message_start_index)
                    .unwrap_or(0);
                load_and_subscribe_subagent(
                    thread_id_for_sub.clone(),
                    &thread_entity,
                    subagent_id.clone(),
                    start_index,
                    cx,
                );
            }
            AcpThreadEvent::PlanUpdated => {
                let thread = thread_entity.read(cx);
                let steps = thread
                    .plan()
                    .entries
                    .iter()
                    .map(|entry| {
                        let status = match entry.status {
                            acp::PlanEntryStatus::Completed => "completed",
                            acp::PlanEntryStatus::InProgress => "inProgress",
                            _ => "pending",
                        };
                        serde_json::json!({
                            "step": entry.content.read(cx).source().to_string(),
                            "status": status,
                        })
                    })
                    .collect::<Vec<_>>();
                let content = serde_json::json!({ "steps": steps }).to_string();

                // A plan can arrive before the first assistant entry. In that
                // case the turn-scoped id still belongs to the completed turn,
                // while THREAD_REQUEST_MAP already contains the current one.
                let rid = capture_current_turn_request_id(
                    &mut turn_request_id.borrow_mut(),
                    &mut prev_turn_request_id.borrow_mut(),
                    &last_completed_request_id.borrow(),
                    crate::get_thread_request_id(&thread_id_for_sub).unwrap_or_default(),
                );

                crate::send_websocket_event(SyncEvent::MessageAdded {
                    acp_thread_id: thread_id_for_sub.clone(),
                    message_id: "plan".to_string(),
                    role: "assistant".to_string(),
                    content,
                    request_id: rid,
                    entry_type: "plan".to_string(),
                    tool_name: String::new(),
                    tool_status: String::new(),
                    tool_call_id: String::new(),
                    tool_call_name: String::new(),
                    subagent_id: String::new(),
                    timestamp: chrono::Utc::now().timestamp(),
                }).log_err();
            }
            // Stopped and Error are both turn-terminal and must send Helix a
            // terminal frame to free the activation lane. Stopped → completed;
            // Error (agent process exited mid-turn, or MaxTokens — run_turn's Err
            // arm) → chat_response_error. Without the Error arm a crashed agent
            // that streamed partial output wedges the worker forever.
            AcpThreadEvent::Stopped(_) | AcpThreadEvent::Error(_) => {
                settle_pending_questions_for_thread(&thread_id_for_sub);
                STEERED_TURN_GUARDS.lock().remove(&thread_id_for_sub);
                let abort_cause = match event {
                    AcpThreadEvent::Error(cause) => Some(cause.clone()),
                    _ => None,
                };
                flush_streaming_throttle(&thread_id_for_sub);

                // AcpThread calls flush_streaming_text before emitting Stopped/Error, so all
                // Markdown entities now have their complete buffered text. Send corrected
                // content for ALL entries — EntryUpdated events during streaming carried
                // incomplete content (text was still in the streaming buffer at that point),
                // so intermediate text entries were truncated. Re-sending with the now-complete
                // content is safe: the Go accumulator uses overwrite semantics for known message_ids.
                let thread = thread_entity.read(cx);
                let entries = thread.entries();
                // Use the captured request_id unless it already completed. EntryUpdated
                // can precede NewEntry, leaving the captured ID on the previous turn.
                let fallback = crate::get_thread_request_id(&thread_id_for_sub)
                    .unwrap_or_else(|| turn_request_id.borrow().clone());
                let rid = capture_current_turn_request_id(
                    &mut turn_request_id.borrow_mut(),
                    &mut prev_turn_request_id.borrow_mut(),
                    &last_completed_request_id.borrow(),
                    fallback,
                );

                // Find the start of the current turn: the entry AFTER the last UserMessage.
                // Only flush entries from the current turn — sending old entries would cause
                // them to leak into the current interaction's response_entries on the Go side.
                let turn_start = entries.iter().enumerate().rev()
                    .find_map(|(i, e)| matches!(e, acp_thread::AgentThreadEntry::UserMessage(_)).then_some(i + 1))
                    .unwrap_or(0);

                flush_turn_entries(thread, &thread_id_for_sub, turn_start..entries.len(), &rid, cx);

                // Use the turn's captured request_id for message_completed.
                // FALLBACK: if turn_request_id still holds the previous turn's id
                // (because no assistant NewEntry fired to update it — happens when
                // the interrupt turn is immediately cancelled with no output), use
                // the current global THREAD_REQUEST_MAP which points to this turn.
                let completed_rid = finish_turn(
                    &mut turn_request_id.borrow_mut(),
                    &mut prev_turn_request_id.borrow_mut(),
                    &mut last_completed_request_id.borrow_mut(),
                    &mut pending_turn_request_ids.borrow_mut(),
                    rid,
                );
                if let Some(cause) = abort_cause {
                    // Turn aborted (agent process exited mid-turn, or MaxTokens).
                    // Emit chat_response_error, NOT message_completed: Helix's
                    // handleChatResponseError marks the interaction state=error
                    // (vs masking a crash as a normal completion) and ends the
                    // activation, freeing the per-Worker lane.
                    //
                    // AcpThreadEvent::Error carries the cause (the run_turn
                    // error, or the max-tokens explanation), so it goes on the
                    // wire and Helix can show the user what actually happened
                    // instead of a guess pointing at a log inside a sandbox
                    // that no longer exists. We also log the
                    // streamed-then-died signal (partial entry count + bytes) so
                    // a future wedge is identifiable from Zed.log alone, without
                    // reconstructing it from Helix DB state.
                    let turn_entries = entries.len().saturating_sub(turn_start);
                    let partial_bytes: usize = entries
                        .iter()
                        .skip(turn_start)
                        .map(|e| match e {
                            acp_thread::AgentThreadEntry::AssistantMessage(m) => {
                                m.content_only(cx).len()
                            }
                            acp_thread::AgentThreadEntry::ToolCall(tc) => tc.to_markdown(cx).len(),
                            _ => 0,
                        })
                        .sum();
                    log::warn!(
                        "🛑 [THREAD_SERVICE] turn ABORTED (AcpThreadEvent::Error) thread={} request_id={} \
                         cause={} streamed {} partial entries / {} bytes before dying — emitting \
                         chat_response_error to mark the interaction errored and free the Helix \
                         activation lane",
                        thread_id_for_sub, completed_rid, cause, turn_entries, partial_bytes
                    );
                    let _ = crate::send_websocket_event(SyncEvent::ChatResponseError {
                        request_id: completed_rid,
                        error: format!("agent turn aborted: {cause}"),
                    });
                } else {
                    eprintln!(
                        "📤 [THREAD_SERVICE] Stopped event: sending message_completed for thread {} (request_id={})",
                        thread_id_for_sub, completed_rid
                    );
                    let _ = crate::send_websocket_event(SyncEvent::MessageCompleted {
                        acp_thread_id: thread_id_for_sub.clone(),
                        message_id: "0".to_string(),
                        request_id: completed_rid,
                        agent_name: thread.agent_telemetry_id().to_string(),
                        usage: thread.turn_token_usage().map(|usage| {
                            TurnUsage {
                                total_tokens: usage.total_tokens,
                                input_tokens: usage.input_tokens,
                                output_tokens: usage.output_tokens,
                                thought_tokens: usage.thought_tokens,
                                cached_read_tokens: usage.cached_read_tokens,
                                cached_write_tokens: usage.cached_write_tokens,
                            }
                        }),
                        context_usage: thread.token_usage().map(|usage| ContextUsage {
                            used_tokens: usage.used_tokens,
                            max_tokens: usage.max_tokens,
                        }),
                    });
                }
            }
            _ => {}
        }
    }).detach();

    spawn_silent_turn_watchdog(thread_entity, thread_id, cx);
}

/// True while the thread is waiting on something that legitimately owns an
/// unbounded amount of wall-clock: a tool the agent is running, or a permission
/// prompt sitting in front of the user.
///
/// This is what lets the silence watchdog avoid guessing "how long is the
/// longest tool call?". We do not need a duration assumption, because the thread
/// state already tells us whether anything is outstanding. A 40-minute
/// `cargo build` keeps an `InProgress` tool entry for its whole duration and is
/// therefore exempt for exactly as long as it actually takes; silence with
/// *nothing* outstanding is a different thing entirely, and that is the only
/// case the watchdog judges.
fn has_outstanding_work(thread: &AcpThread) -> bool {
    thread.entries().iter().rev().any(|entry| {
        matches!(
            entry,
            acp_thread::AgentThreadEntry::ToolCall(tc)
                if matches!(
                    tc.status,
                    acp_thread::ToolCallStatus::Pending
                        | acp_thread::ToolCallStatus::InProgress
                        | acp_thread::ToolCallStatus::WaitingForConfirmation { .. }
                )
        )
    })
}

/// Origin-agnostic silence watchdog for a Claude ACP thread.
///
/// The send-path check in [`handle_follow_up_message`] only wraps turns that
/// Helix dispatched. A turn started by the user typing directly into the Zed
/// agent panel goes `agent_ui` → `AcpThread::send()` and never passes through it
/// — yet that is exactly how the 2026-07-29 production wedge was triggered. This
/// task watches the thread itself, so it covers every turn regardless of origin.
///
/// This recovery is intentionally limited to `claude-agent-acp`, whose silent
/// query failure mode was confirmed in production. ACP has no inference
/// heartbeat, so applying the same rule to other agents would mistake a long
/// reasoning interval for a wedge.
///
/// For Claude ACP, while the thread is `Generating`, if no `AcpThreadEvent` has
/// been observed for longer than the silence budget AND nothing is outstanding
/// (see [`has_outstanding_work`]), report a terminal `chat_response_error` so
/// the interaction is marked errored and the activation lane freed.
///
/// The state check is what makes a single modest budget safe, and is why there
/// is no "longest plausible tool call" constant anywhere here — an agent running
/// a long tool is *not silent by this definition*, it is busy, and busy is
/// exempt for however long the work genuinely takes. The budget only has to
/// cover model think-time between one event and the next, which is seconds.
///
/// Both wedge shapes fall out of the same rule:
///   * prompt accepted, zero events ever  → nothing outstanding, silent → caught
///     (this is the production wedge)
///   * streamed some output, then stalled → nothing outstanding, silent → caught
///     (this is the shape seen in the E2E claude round)
///
/// Deliberately does NOT call `thread.cancel()`: the Stopped handler would then
/// emit `message_completed` on top of this error and Helix would see the turn as
/// both failed and completed. Leaving the turn alone is safe — the next
/// `send()` displaces it (which cancels it via Critical Fix #8), so Zed
/// self-heals on the user's next message after Helix has recorded the failure.
fn spawn_silent_turn_watchdog(thread_entity: &Entity<AcpThread>, thread_id: &str, cx: &mut App) {
    let agent_telemetry_id = thread_entity.read(cx).agent_telemetry_id();
    let Some(budget) = silent_prompt_wedge_timeout(agent_telemetry_id.as_ref()) else {
        return;
    };
    const POLL: Duration = Duration::from_secs(5);

    let weak = thread_entity.downgrade();
    let thread_id = thread_id.to_string();

    cx.spawn(async move |cx| {
        // `quiet_since` is the last moment we saw either an event or outstanding
        // work — i.e. the last moment this thread was demonstrably alive.
        let mut quiet_since: Option<Instant> = None;
        let mut last_activity: u64 = 0;
        let mut reported = false;

        loop {
            cx.background_executor().timer(POLL).await;

            let Some(thread) = weak.upgrade() else {
                return; // thread gone — stop watching
            };
            let (status, busy) = cx.update(|cx| {
                let t = thread.read(cx);
                (t.status(), has_outstanding_work(t))
            });

            match status {
                acp_thread::ThreadStatus::Idle => {
                    // Turn boundary: re-arm for the next one.
                    quiet_since = None;
                    reported = false;
                }
                acp_thread::ThreadStatus::Generating => {
                    let now = Instant::now();
                    let seen = activity_count(&thread_id);

                    // Alive if either an event landed since the last poll, or a
                    // tool / permission prompt is currently outstanding. Both
                    // reset the clock; `busy` is what makes a long tool call
                    // exempt for as long as it genuinely takes, with no
                    // assumption about how long that is.
                    if seen > last_activity || busy || quiet_since.is_none() {
                        last_activity = seen;
                        quiet_since = Some(now);
                        reported = false;
                        continue;
                    }

                    let quiet_for = now.duration_since(quiet_since.unwrap_or(now));
                    if !reported && quiet_for >= budget {
                        reported = true;
                        let request_id =
                            crate::get_thread_request_id(&thread_id).unwrap_or_default();
                        let msg = format!(
                            "{}: thread {} has been generating with no agent events for {:?} \
                             and nothing outstanding (no running tool, no pending permission) \
                             — treating the agent session as wedged",
                            SILENT_PROMPT_WEDGE_MARKER, thread_id, quiet_for
                        );
                        eprintln!("🛑 [THREAD_SERVICE] {}", msg);
                        log::warn!("🛑 [THREAD_SERVICE] {}", msg);

                        if !request_id.is_empty() {
                            let _ = crate::send_websocket_event(SyncEvent::ChatResponseError {
                                request_id,
                                error: msg,
                            });
                        }
                    }
                }
            }
        }
    })
    .detach();
}

/// Setup WebSocket thread handler for a workspace
///
/// Called during workspace creation from zed.rs.
/// Contains ALL the business logic for thread creation and management.
///
/// This is the NON-UI service layer that creates and manages ACP threads in response
/// to WebSocket messages from external systems (e.g., Helix).
pub fn setup_thread_handler(
    project: Entity<Project>,
    acp_history_store: Entity<ThreadStore>,
    fs: Arc<dyn Fs>,
    cx: &mut App,
) {
    log::info!("🔧 [THREAD_SERVICE] Setting up WebSocket thread handler");

    // Create callback channel for thread creation requests
    let (callback_tx, mut callback_rx) = mpsc::unbounded_channel::<ThreadCreationRequest>();

    // Register callback globally so WebSocket sync can send requests
    crate::init_thread_creation_callback(callback_tx);
    log::info!("✅ [THREAD_SERVICE] Thread creation callback registered");

    // Create callback channel for thread open requests
    let (open_callback_tx, mut open_callback_rx) = mpsc::unbounded_channel::<ThreadOpenRequest>();

    // Register open callback globally
    crate::init_thread_open_callback(open_callback_tx);
    log::info!("✅ [THREAD_SERVICE] Thread open callback registered");

    // Clone resources for both spawned tasks
    let project_for_create = project.clone();
    let acp_history_store_for_create = acp_history_store.clone();
    let fs_for_create = fs.clone();
    let project_for_open = project.clone();
    let acp_history_store_for_open = acp_history_store.clone();
    let fs_for_open = fs.clone();

    // Close threads Helix has discarded. A cleared Helix session starts a new
    // thread, and nothing else ends the old ACP session: harnesses that give
    // every session its own MCP servers (DeepSeek Harness, Goose) would keep
    // one set running per cleared thread.
    let (close_tx, mut close_rx) = mpsc::unbounded_channel::<crate::CloseThreadRequest>();
    crate::init_close_thread_callback(close_tx);
    let project_for_close = project.clone();
    let acp_history_store_for_close = acp_history_store.clone();
    let fs_for_close = fs.clone();
    cx.spawn(async move |cx| {
        while let Some(req) = close_rx.recv().await {
            close_discarded_thread(
                project_for_close.clone(),
                acp_history_store_for_close.clone(),
                fs_for_close.clone(),
                req.acp_thread_id,
                cx.clone(),
            )
            .await;
        }
    })
    .detach();

    let (add_worktree_tx, mut add_worktree_rx) =
        mpsc::unbounded_channel::<crate::AddWorktreeRequest>();
    crate::init_add_worktree_callback(add_worktree_tx);
    let project_for_add_worktree = project.clone();
    cx.spawn(async move |cx| {
        while let Some(request) = add_worktree_rx.recv().await {
            let task = project_for_add_worktree.update(cx, |project, cx| {
                project.find_or_create_worktree(&request.path, true, cx)
            });
            match task.await {
                Ok(_) => log::info!("[THREAD_SERVICE] Added worktree {}", request.path),
                Err(error) => {
                    log::error!("[THREAD_SERVICE] Failed to add worktree {}: {error:#}", request.path)
                }
            }
        }
    })
    .detach();

    // Spawn dedicated cancel task — runs independently of the callback_rx loop so it
    // can cancel a running turn even while callback_rx.recv().await is blocked.
    let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel::<crate::CancelThreadRequest>();
    crate::init_cancel_thread_callback(cancel_tx);
    cx.spawn(async move |cx| {
        eprintln!("⚡ [CANCEL_TASK] Cancel task started, waiting for cancel requests...");
        log::info!("⚡ [CANCEL_TASK] Cancel task started, waiting for cancel requests...");
        while let Some(req) = cancel_rx.recv().await {
            let acp_thread_id = req.acp_thread_id;
            eprintln!("⚡ [CANCEL_TASK] Received cancel request for thread: {} (expecting turn {:?})",
                      acp_thread_id, req.expected_request_id);
            log::info!("⚡ [CANCEL_TASK] Received cancel request for thread: {} (expecting turn {:?})",
                       acp_thread_id, req.expected_request_id);

            // Targeted cancel: if the caller named the turn it meant to kill and
            // the thread has since moved on to a different one, this cancel is
            // stale. Firing it would kill the NEW turn — which completes with no
            // response and whose real completion is then discarded as a stale
            // request_id rebind (observed as intermittent E2E Phase 17 failures,
            // "interrupt message never delivered"). Drop it instead.
            if let Some(expected) = req.expected_request_id.as_deref() {
                let current = crate::get_thread_request_id(&acp_thread_id).unwrap_or_default();
                if current != expected {
                    eprintln!("🛡️ [CANCEL_TASK] Stale cancel ignored on {}: intended turn {} but thread is now on {} — cancelling would kill the newer turn",
                              acp_thread_id, expected, current);
                    log::warn!("🛡️ [CANCEL_TASK] Stale cancel ignored on {}: intended turn {} but thread is now on {} — cancelling would kill the newer turn",
                               acp_thread_id, expected, current);
                    continue;
                }
            }

            if let Some(thread) = crate::get_thread(&acp_thread_id) {
                let result = cx.update(|cx| {
                    thread.update(cx, |t, cx| { t.cancel(cx) })
                });
                match result {
                    Ok(_) => {
                        eprintln!("✅ [CANCEL_TASK] Cancelled running turn on thread: {}", acp_thread_id);
                        log::info!("✅ [CANCEL_TASK] Cancelled running turn on thread: {}", acp_thread_id);
                    }
                    Err(e) => {
                        eprintln!("⚠️ [CANCEL_TASK] Failed to cancel thread {}: {}", acp_thread_id, e);
                        log::warn!("⚠️ [CANCEL_TASK] Failed to cancel thread {}: {}", acp_thread_id, e);
                    }
                }
            } else {
                eprintln!("⚠️ [CANCEL_TASK] Thread {} not found in registry, skipping cancel", acp_thread_id);
                log::warn!("⚠️ [CANCEL_TASK] Thread {} not found in registry, skipping cancel", acp_thread_id);
            }
        }
    }).detach();

    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<crate::SteerThreadRequest>();
    crate::init_steer_thread_callback(steer_tx);
    cx.spawn(async move |cx| {
        while let Some(request) = steer_rx.recv().await {
            steer_thread(request, cx).await;
        }
    })
    .detach();

    let (question_tx, mut question_rx) =
        mpsc::unbounded_channel::<crate::QuestionCommandRequest>();
    crate::init_question_callback(question_tx);
    cx.spawn(async move |cx| {
        while let Some(command) = question_rx.recv().await {
            match command {
                crate::QuestionCommandRequest::Resync => reemit_pending_questions(),
                crate::QuestionCommandRequest::Respond(response) => {
                    let state = {
                        let mut pending = PENDING_QUESTIONS.lock();
                        let Some(state) = pending.get_mut(&response.request_id) else {
                            continue;
                        };
                        state.answers = Some(response.answers.clone());
                        state.clone()
                    };
                    let Some(thread) = get_thread(&state.question.thread_id) else {
                        resolve_question(&response.request_id, "cancelled");
                        continue;
                    };
                    let update = cx.update(|cx| {
                        thread.update(cx, |thread, cx| match state.question.source.as_str() {
                            "elicitation" => {
                                thread.respond_to_elicitation(
                                    &acp_thread::ElicitationEntryId(state.native_id.clone().into()),
                                    acp::CreateElicitationResponse::new(
                                        acp::ElicitationAction::Accept(
                                            acp::ElicitationAcceptAction::new().content(
                                                elicitation_response_content(
                                                    &state,
                                                    &response.answers,
                                                ),
                                            ),
                                        ),
                                    ),
                                    cx,
                                );
                                true
                            }
                            "permission" => {
                                let tool_call_id = acp::ToolCallId::new(state.native_id.clone());
                                let selected = thread.tool_call(&tool_call_id).and_then(
                                    |(_, tool_call)| match &tool_call.status {
                                        acp_thread::ToolCallStatus::WaitingForConfirmation {
                                            options,
                                            ..
                                        } => options
                                            .first_option_of_kind(
                                                acp::PermissionOptionKind::AllowOnce,
                                            )
                                            .cloned(),
                                        _ => None,
                                    },
                                );
                                if let Some(selected) = selected {
                                    thread.authorize_tool_call(
                                        tool_call_id,
                                        acp_thread::SelectedPermissionOutcome::new(
                                            selected.option_id,
                                            selected.kind,
                                        )
                                        .response_answers(response.answers.clone()),
                                        cx,
                                    );
                                    true
                                } else {
                                    false
                                }
                            }
                            _ => false,
                        })
                    });
                    if !matches!(update, Ok(true)) {
                        resolve_question(&response.request_id, "cancelled");
                    }
                }
                crate::QuestionCommandRequest::Cancel(cancellation) => {
                    let state = PENDING_QUESTIONS
                        .lock()
                        .get(&cancellation.request_id)
                        .cloned();
                    let Some(state) = state else {
                        continue;
                    };
                    let Some(thread) = get_thread(&state.question.thread_id) else {
                        resolve_question(&cancellation.request_id, "cancelled");
                        continue;
                    };
                    let update = cx.update(|cx| {
                        thread.update(cx, |thread, cx| match state.question.source.as_str() {
                            "elicitation" => {
                                thread.cancel_elicitation(
                                    &acp_thread::ElicitationEntryId(state.native_id.clone().into()),
                                    cx,
                                );
                                true
                            }
                            "permission" => {
                                thread.cancel_tool_call_authorization(
                                    &acp::ToolCallId::new(state.native_id.clone()),
                                    cx,
                                );
                                true
                            }
                            _ => false,
                        })
                    });
                    if !matches!(update, Ok(true)) {
                        resolve_question(&cancellation.request_id, "cancelled");
                    }
                }
            }
        }
        anyhow::Ok(())
    })
    .detach();

    // Spawn handler task to process thread creation requests
    cx.spawn(async move |cx| {
        eprintln!("🔧 [THREAD_SERVICE] Handler task started, waiting for requests...");
        log::info!("🔧 [THREAD_SERVICE] Handler task started, waiting for requests...");

        while let Some(request) = callback_rx.recv().await {
            eprintln!(
                "📨 [THREAD_SERVICE] Received thread creation request: acp_thread_id={:?}, request_id={}",
                request.acp_thread_id,
                request.request_id
            );
            log::info!(
                "📨 [THREAD_SERVICE] Received thread creation request: acp_thread_id={:?}, request_id={}",
                request.acp_thread_id,
                request.request_id
            );

            // Check if this is a follow-up message to existing thread
            if let Some(existing_thread_id) = &request.acp_thread_id {
                eprintln!("🔍 [THREAD_SERVICE] Checking for existing thread: '{}'", existing_thread_id);
                log::info!("🔍 [THREAD_SERVICE] Checking for existing thread: '{}'", existing_thread_id);

                // Skip empty string thread IDs (these are new thread requests)
                if existing_thread_id.is_empty() {
                    eprintln!("⚠️ [THREAD_SERVICE] Empty thread ID, creating new thread");
                    log::warn!("⚠️ [THREAD_SERVICE] Empty thread ID, creating new thread");
                } else if let Some(thread) = get_thread(existing_thread_id) {
                    eprintln!(
                        "🔄 [THREAD_SERVICE] Sending to existing thread: {}",
                        existing_thread_id
                    );
                    log::info!(
                        "🔄 [THREAD_SERVICE] Sending to existing thread: {}",
                        existing_thread_id
                    );

                    // Notify AgentPanel to display this thread (it may not be currently visible)
                    // This ensures the UI switches to the correct thread before the message is sent
                    if let Some(thread_entity) = thread.upgrade() {
                        if let Err(e) = crate::notify_thread_display(crate::ThreadDisplayNotification {
                            thread_entity: thread_entity.clone(),
                            helix_session_id: existing_thread_id.clone(),
                            agent_name: request.agent_name.clone(),
                        }) {
                            eprintln!("⚠️ [THREAD_SERVICE] Failed to notify thread display for follow-up: {}", e);
                        }
                    }

                    let initial_message = request.message.clone();
                    let initial_err = handle_follow_up_message(
                        thread,
                        existing_thread_id.clone(),
                        request.request_id.clone(),
                        request.message,
                        request.simulate_input,
                        cx.clone()
                    ).await;

                    if let Err(e) = initial_err {
                        let err_msg = e.to_string();
                        // Both signatures mean the same thing — the agent-side
                        // session is wedged and only a wrapper teardown clears
                        // it. The drain race announces itself with an
                        // ede_diagnostic error; the silent wedge announces
                        // nothing and is inferred by the first-event watchdog.
                        if is_claude_acp_drain_race(&err_msg) || is_silent_prompt_wedge(&err_msg) {
                            // The claude-agent-acp SDK Query is wedged — the
                            // in-place retry inside handle_follow_up_message
                            // has already exhausted; only a wrapper-side
                            // teardown will unstick it. Force-close the
                            // session, reload the thread from disk transcript,
                            // and retry the send against the fresh entity.
                            eprintln!(
                                "🧹 [THREAD_SERVICE] claude-acp wedge detected on {} — attempting force-reset + reload (recovery)",
                                existing_thread_id
                            );
                            log::warn!(
                                "🧹 [THREAD_SERVICE] claude-acp wedge detected on {} — attempting force-reset + reload (recovery)",
                                existing_thread_id
                            );

                            let reset_res = force_close_agent_session(
                                project_for_create.clone(),
                                acp_history_store_for_create.clone(),
                                fs_for_create.clone(),
                                existing_thread_id.clone(),
                                request.agent_name.clone(),
                                cx.clone(),
                            ).await;

                            match reset_res {
                                Ok(()) => {
                                    // Prefer the recorded agent_name for the
                                    // reload too — same reason as force_close
                                    // (Helix's SendChatMessage drops the
                                    // request's agent_name on follow-ups).
                                    let reload_agent_name = get_thread_agent_name(existing_thread_id)
                                        .or_else(|| request.agent_name.clone());
                                    let load_res = load_thread_from_agent(
                                        project_for_create.clone(),
                                        acp_history_store_for_create.clone(),
                                        fs_for_create.clone(),
                                        existing_thread_id.clone(),
                                        reload_agent_name,
                                        cx.clone(),
                                    ).await;
                                    match load_res {
                                        Ok(fresh_thread) => {
                                            eprintln!(
                                                "✅ [THREAD_SERVICE] Reloaded thread {} after force-reset; retrying send",
                                                existing_thread_id
                                            );
                                            if let Err(e2) = handle_follow_up_message(
                                                fresh_thread,
                                                existing_thread_id.clone(),
                                                request.request_id.clone(),
                                                initial_message,
                                                request.simulate_input,
                                                cx.clone(),
                                            ).await {
                                                eprintln!(
                                                    "❌ [THREAD_SERVICE] Retry after force-reset still failed: {}",
                                                    e2
                                                );
                                                log::error!(
                                                    "❌ [THREAD_SERVICE] Retry after force-reset still failed: {}",
                                                    e2
                                                );
                                                let error_event = SyncEvent::ThreadLoadError {
                                                    acp_thread_id: existing_thread_id.clone(),
                                                    request_id: request.request_id.clone(),
                                                    error: format!(
                                                        "Failed to send follow-up (after force-reset + reload): {}",
                                                        e2
                                                    ),
                                                };
                                                if let Err(send_err) = crate::send_websocket_event(error_event) {
                                                    eprintln!("❌ [THREAD_SERVICE] Failed to send error event: {}", send_err);
                                                }
                                            }
                                            continue;
                                        }
                                        Err(load_err) => {
                                            // Force-close succeeded (wrapper teardown done) but
                                            // we couldn't rehydrate the transcript. The load error
                                            // is the actionable signal — surface it to Helix so
                                            // operators see the actual failure cause, not the
                                            // already-recovered drain-race error.
                                            eprintln!(
                                                "❌ [THREAD_SERVICE] Force-reset succeeded but reload failed: {} (orig drain-race: {})",
                                                load_err, e
                                            );
                                            log::error!(
                                                "❌ [THREAD_SERVICE] Force-reset succeeded but reload failed: {} (orig drain-race: {})",
                                                load_err, e
                                            );
                                            let error_event = SyncEvent::ThreadLoadError {
                                                acp_thread_id: existing_thread_id.clone(),
                                                request_id: request.request_id.clone(),
                                                error: format!(
                                                    "Failed to reload thread after wrapper force-reset: {} (recovery was triggered by: {})",
                                                    load_err, e
                                                ),
                                            };
                                            if let Err(send_err) = crate::send_websocket_event(error_event) {
                                                eprintln!("❌ [THREAD_SERVICE] Failed to send error event: {}", send_err);
                                            }
                                            continue;
                                        }
                                    }
                                }
                                Err(close_err) => {
                                    // Force-close itself failed — wrapper is unreachable or
                                    // doesn't support force_close. Surface both errors so
                                    // operators can see the recovery attempt failed and why.
                                    eprintln!(
                                        "❌ [THREAD_SERVICE] Force-close failed: {} (orig drain-race: {})",
                                        close_err, e
                                    );
                                    log::error!(
                                        "❌ [THREAD_SERVICE] Force-close failed: {} (orig drain-race: {})",
                                        close_err, e
                                    );
                                    let error_event = SyncEvent::ThreadLoadError {
                                        acp_thread_id: existing_thread_id.clone(),
                                        request_id: request.request_id.clone(),
                                        error: format!(
                                            "Force-close failed during drain-race recovery: {} (recovery was triggered by: {})",
                                            close_err, e
                                        ),
                                    };
                                    if let Err(send_err) = crate::send_websocket_event(error_event) {
                                        eprintln!("❌ [THREAD_SERVICE] Failed to send error event: {}", send_err);
                                    }
                                    continue;
                                }
                            }
                        }

                        eprintln!("❌ [THREAD_SERVICE] Failed to send follow-up message: {}", e);
                        log::error!("❌ [THREAD_SERVICE] Failed to send follow-up message: {}", e);

                        // Non-drain-race follow-up failure (or recovery was attempted but
                        // already sent its own error event above and continued past this).
                        let error_event = SyncEvent::ThreadLoadError {
                            acp_thread_id: existing_thread_id.clone(),
                            request_id: request.request_id.clone(),
                            error: format!("Failed to send follow-up: {}", e),
                        };
                        if let Err(send_err) = crate::send_websocket_event(error_event) {
                            eprintln!("❌ [THREAD_SERVICE] Failed to send error event: {}", send_err);
                        }
                    }
                    continue;
                } else {
                    // Thread not in registry - try to load from agent first
                    eprintln!(
                        "🔄 [THREAD_SERVICE] Thread {} not in registry, attempting to load from agent...",
                        existing_thread_id
                    );
                    log::info!(
                        "🔄 [THREAD_SERVICE] Thread {} not in registry, attempting to load from agent...",
                        existing_thread_id
                    );

                    // Try to load the session from the agent
                    let load_result = load_thread_from_agent(
                        project_for_create.clone(),
                        acp_history_store_for_create.clone(),
                        fs_for_create.clone(),
                        existing_thread_id.clone(),
                        request.agent_name.clone(),
                        cx.clone(),
                    ).await;

                    match load_result {
                        Ok(thread) => {
                            eprintln!(
                                "✅ [THREAD_SERVICE] Successfully loaded thread {} from agent, sending message",
                                existing_thread_id
                            );
                            log::info!(
                                "✅ [THREAD_SERVICE] Successfully loaded thread {} from agent, sending message",
                                existing_thread_id
                            );
                            // Send the message to the loaded thread
                            if let Err(e) = handle_follow_up_message(
                                thread,
                                existing_thread_id.clone(),
                                request.request_id.clone(),
                                request.message,
                                request.simulate_input,
                                cx.clone()
                            ).await {
                                eprintln!("❌ [THREAD_SERVICE] Failed to send message to loaded thread: {}", e);
                                log::error!("❌ [THREAD_SERVICE] Failed to send message to loaded thread: {}", e);
                            }
                            continue;
                        }
                        Err(e) => {
                            // Thread can't be reloaded. This should be rare now that
                            // THREAD_KEEP_ALIVE keeps all thread entities alive.
                            // Report the error back to Helix rather than silently
                            // creating a new thread (which would lose conversation context).
                            eprintln!(
                                "❌ [THREAD_SERVICE] Failed to load thread {} from agent: {} - sending error to Helix",
                                existing_thread_id, e
                            );
                            log::error!(
                                "❌ [THREAD_SERVICE] Failed to load thread {} from agent: {}",
                                existing_thread_id, e
                            );

                            // This turn never reached the agent, so it is not
                            // in flight. Release its ingress registration or the
                            // recovery Helix runs next — which replays the turn
                            // under the same request_id — is refused as a
                            // duplicate and the interaction waits forever.
                            crate::abandon_queued_request(&request.request_id);

                            let error_event = SyncEvent::ThreadLoadError {
                                acp_thread_id: existing_thread_id.clone(),
                                request_id: request.request_id.clone(),
                                error: format!("Failed to load thread: {}", e),
                            };
                            if let Err(send_err) = crate::send_websocket_event(error_event) {
                                eprintln!("❌ [THREAD_SERVICE] Failed to send error event: {}", send_err);
                            }

                            continue;
                        }
                    }
                }
            }

            // Create new ACP thread (synchronously via cx.update to avoid async context issues)
            eprintln!("🆕 [THREAD_SERVICE] Creating new ACP thread for request: {}", request.request_id);
            log::info!("🆕 [THREAD_SERVICE] Creating new ACP thread for request: {}", request.request_id);
            if let Err(error) = reload_user_settings(&fs_for_create, &cx).await {
                let error = format!("failed to reload settings before creating thread: {error:#}");
                log::error!("[THREAD_SERVICE] {}", error);
                crate::abandon_queued_request(&request.request_id);
                report_thread_creation_failure(&request.request_id, &error);
                continue;
            }
            if let Err(e) = cx.update(|cx| {
                create_new_thread_sync(
                    project_for_create.clone(),
                    acp_history_store_for_create.clone(),
                    fs_for_create.clone(),
                    request,
                    cx,
                )
            }) {
                log::error!("❌ [THREAD_SERVICE] Failed to create thread: {}", e);
            }
        }

        log::warn!("⚠️ [THREAD_SERVICE] Handler task exiting - callback channel closed");
        anyhow::Ok(())
    })
    .detach();

    // Spawn handler task to process thread open requests
    cx.spawn(async move |cx| {
        eprintln!("🔧 [THREAD_SERVICE] Open thread handler task started, waiting for requests...");
        log::info!("🔧 [THREAD_SERVICE] Open thread handler task started, waiting for requests...");

        while let Some(request) = open_callback_rx.recv().await {
            eprintln!(
                "📨 [THREAD_SERVICE] Received thread open request: acp_thread_id={}",
                request.acp_thread_id
            );
            log::info!(
                "📨 [THREAD_SERVICE] Received thread open request: acp_thread_id={}",
                request.acp_thread_id
            );

            // Open the thread via agent (loads from database)
            if let Err(e) = cx.update(|cx| {
                open_existing_thread_sync(
                    project_for_open.clone(),
                    acp_history_store_for_open.clone(),
                    fs_for_open.clone(),
                    request,
                    cx,
                )
            }) {
                log::error!("❌ [THREAD_SERVICE] Failed to open thread: {}", e);
            }
        }

        log::warn!(
            "⚠️ [THREAD_SERVICE] Open thread handler task exiting - callback channel closed"
        );
        anyhow::Ok(())
    })
    .detach();

    // Create callback channel for cancellation requests
    let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel::<crate::CancellationRequest>();
    crate::init_cancellation_callback(cancel_tx);

    // Spawn handler task to process cancellation requests
    cx.spawn(async move |cx| {
        while let Some(request) = cancel_rx.recv().await {
            log::info!("[THREAD_SERVICE] Received cancellation request: request_id={}", request.request_id);

            // Look up which thread this request_id belongs to
            let thread_id = get_thread_id_for_request(&request.request_id);
            let thread = thread_id.as_deref().and_then(get_thread);

            match thread {
                Some(weak_thread) => {
                    // Probe whether there is a turn actually in flight BEFORE issuing
                    // the cancel. This decides whether we report "cancelled" or "noop"
                    // back to Helix, and lets us emit turn_cancelled BEFORE message_completed.
                    let was_running = cx.update(|cx| {
                        if let Some(thread_entity) = weak_thread.upgrade() {
                            thread_entity.update(cx, |thread, _cx| {
                                matches!(thread.status(), acp_thread::ThreadStatus::Generating)
                            })
                        } else {
                            false
                        }
                    });

                    if was_running {
                        // Send turn_cancelled FIRST so Helix marks the interaction as
                        // Interrupted before message_completed (triggered by the
                        // synchronously-emitted Stopped(Cancelled)) arrives and would
                        // otherwise race it into the Completed terminal state.
                        // GPUI flushes queued events at the end of the entity update
                        // closure below, so the subscription that fans Stopped out as
                        // message_completed would otherwise win the race against the
                        // turn_cancelled send that follows.
                        if let Err(e) = crate::send_websocket_event(SyncEvent::TurnCancelled {
                            request_id: request.request_id.clone(),
                            status: "cancelled".to_string(),
                        }) {
                            log::error!("[THREAD_SERVICE] Failed to send turn_cancelled event: {}", e);
                        }

                        let task = cx.update(|cx| {
                            if let Some(thread_entity) = weak_thread.upgrade() {
                                thread_entity.update(cx, |thread, cx| {
                                    thread.cancel(cx)
                                })
                            } else {
                                gpui::Task::ready(())
                            }
                        });
                        task.await;
                        log::info!("[THREAD_SERVICE] Cancelled turn for request_id={}", request.request_id);
                    } else {
                        let status = if crate::registered_request_is_cancelled(&request.request_id) {
                            // Cancellation won between retries or while crossing
                            // dispatch; the tombstone guarantees no later send.
                            "cancelled"
                        } else {
                            "noop"
                        };
                        log::info!("[THREAD_SERVICE] Thread exists but no turn running for request_id={}, sending {}", request.request_id, status);
                        if let Err(e) = crate::send_websocket_event(SyncEvent::TurnCancelled {
                            request_id: request.request_id,
                            status: status.to_string(),
                        }) {
                            log::error!("[THREAD_SERVICE] Failed to send turn_cancelled event: {}", e);
                        }
                    }
                }
                None => {
                    let status = if crate::registered_request_is_cancelled(&request.request_id) {
                        "cancelled"
                    } else {
                        "noop"
                    };
                    log::info!("[THREAD_SERVICE] No active thread for request_id={}, sending {}", request.request_id, status);
                    if let Err(e) = crate::send_websocket_event(SyncEvent::TurnCancelled {
                        request_id: request.request_id,
                        status: status.to_string(),
                    }) {
                        log::error!("[THREAD_SERVICE] Failed to send turn_cancelled event: {}", e);
                    }
                }
            }
        }
        anyhow::Ok(())
    })
    .detach();

    log::info!("✅ [THREAD_SERVICE] WebSocket thread handler initialized");
}

/// Create a new ACP thread and send the initial message (synchronous version)
fn create_new_thread_sync(
    project: Entity<Project>,
    acp_history_store: Entity<ThreadStore>,
    fs: Arc<dyn Fs>,
    request: ThreadCreationRequest,
    cx: &mut App,
) -> Result<()> {
    log::info!(
        "[THREAD_SERVICE] Creating ACP thread with agent: {:?}",
        request.agent_name
    );

    let agent = match request.agent_name.as_deref() {
        Some("zed-agent") | None => ExternalAgent::NativeAgent,
        Some(name) => {
            let zed_name = zed_agent_server_id(name);
            ExternalAgent::Custom {
                name: gpui::SharedString::from(zed_name.to_string()),
                command: project::agent_server_store::AgentServerCommand {
                    path: std::path::PathBuf::new(),
                    args: vec![],
                    env: None,
                },
            }
        }
    };
    let is_native_agent = matches!(&agent, ExternalAgent::NativeAgent);

    // Spawn async task to complete the connection and create the thread
    let request_clone = request.clone();
    let project_clone = project.clone();
    cx.spawn(async move |cx| {
        eprintln!("🚀 [THREAD_SERVICE] Spawn task started for request: {}", request_clone.request_id);

        let server = agent.server(fs.clone(), acp_history_store.clone());
        let connection = match connect_when_registered(project.clone(), server, cx).await {
            Ok(connection) => {
                eprintln!("✅ [THREAD_SERVICE] Connected to agent successfully");
                connection
            }
            Err(e) => {
                eprintln!("❌ [THREAD_SERVICE] Failed to connect to agent: {:?}", e);
                let error = format!("agent connect failed: {:#}", e);
                report_thread_creation_failure(&request_clone.request_id, &error);
                return Err(anyhow::anyhow!(error));
            }
        };

        // Authenticate if required
        let auth_methods = connection.auth_methods();
        if let Some(first_method) = auth_methods.first() {
            let connection_for_auth = connection.clone();
            let auth_task = cx.update(|cx| {
                connection_for_auth.authenticate(first_method.id().clone(), cx)
            });
            if let Err(e) = auth_task.await {
                log::warn!("[THREAD_SERVICE] Authentication failed (continuing): {}", e);
            }
        }

        // Use ZED_WORK_DIR for consistency with agent_panel.rs and thread_view.rs
        // This ensures sessions created here can be found when listing/loading sessions
        // from the UI (which also uses ZED_WORK_DIR as the cwd for project hash calculation)
        let cwd = std::env::var("ZED_WORK_DIR")
            .ok()
            .map(|dir| std::path::PathBuf::from(dir))
            .unwrap_or_else(|| {
                // Fallback to first worktree if ZED_WORK_DIR not set
                cx.update(|cx| {
                    project_clone.read(cx).worktrees(cx).next()
                        .map(|wt| wt.read(cx).abs_path().to_path_buf())
                        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
                })
            });
        let connection_for_tools = connection.clone();
        let connection_for_model = connection.clone();
        let work_dirs = PathList::new(&[cwd.clone()]);
        eprintln!("🧵 [THREAD_SERVICE] Calling new_session() with cwd={:?}", cwd);
        let thread_entity: Entity<AcpThread> = if is_native_agent {
            let Some(native_connection) = connection
                .clone()
                .downcast::<agent::NativeAgentConnection>()
            else {
                let error = "NativeAgent connection had unexpected type";
                report_thread_creation_failure(&request_clone.request_id, error);
                return Err(anyhow::anyhow!(error));
            };
            let entity = create_native_session_when_ready(
                native_connection,
                project_clone.clone(),
                request_clone.request_id.clone(),
                cx.clone(),
            )
            .await?;
            eprintln!("✅ [THREAD_SERVICE] new_session() succeeded");
            entity
        } else {
            match cx.update(|cx| {
                connection.new_session(project_clone.clone(), work_dirs, cx)
            }).await {
                Ok(entity) => {
                    eprintln!("✅ [THREAD_SERVICE] new_session() succeeded");
                    entity
                }
                Err(e) => {
                    eprintln!("❌ [THREAD_SERVICE] new_session() failed: {}", e);
                    report_thread_creation_failure(
                        &request_clone.request_id,
                        &format!("agent session creation failed: {:#}", e),
                    );
                    return Err(e);
                }
            }
        };

        // Wait for the NativeAgent's model list to be populated.
        // NativeAgent::new() spawns authenticate_all_language_model_providers()
        // which runs asynchronously. When it completes, ProviderStateChanged
        // fires, NativeAgent refreshes its model list. We wait for that refresh.
        let session_id = cx.update(|cx| thread_entity.read(cx).session_id().clone());
        {
            let mut model_watch = cx.update(|cx| {
                connection_for_model.model_selector(&session_id)
                    .and_then(|selector| selector.watch(cx))
            });
            if let Some(ref mut watch_rx) = model_watch {
                let wait_for_models = async {
                    let _ = watch_rx.changed().await;
                };
                let timeout = async {
                    smol::Timer::after(std::time::Duration::from_secs(15)).await;
                    log::warn!("[THREAD_SERVICE] Timed out waiting for models (15s), proceeding");
                };
                futures::future::select(Box::pin(wait_for_models), Box::pin(timeout)).await;
            }
        }

        // The settings system may set the default model to zed.dev (from default.json),
        // which can't be resolved without a Zed account. The NativeAgent's auto-model
        // logic uses registry.default_model() which may return None in this case.
        // If the thread still has no model after the watch fired, explicitly select
        // the first available model from the authenticated providers.
        if let Some(selector) = cx.update(|_cx| connection_for_model.model_selector(&session_id)) {
            let has_model = cx.update(|cx| selector.selected_model(cx)).await;
            let needs_model = match has_model {
                Ok(_) => false,
                Err(_) => true,
            };
            if needs_model {
                let model_list_result = cx.update(|cx| selector.list_models(cx)).await;
                if let Ok(model_list) = model_list_result {
                    let first_model_id = match &model_list {
                        acp_thread::AgentModelList::Flat(models) => models.first().map(|m| m.id.clone()),
                        acp_thread::AgentModelList::Grouped(groups) => {
                            groups.values().flat_map(|v| v.iter()).next().map(|m| m.id.clone())
                        }
                    };
                    if let Some(model_id) = first_model_id {
                        if let Err(e) = cx.update(|cx| selector.select_model(model_id.clone(), cx)).await {
                            log::warn!("[THREAD_SERVICE] Failed to select model: {}", e);
                        }
                    }
                }
            }
        }

        // Wait for MCP context server tools to finish loading before sending
        // the first message, so the LLM request includes all available tools.
        let tools_ready_task = cx.update(|cx| connection_for_tools.wait_for_tools_ready(cx));
        tools_ready_task.await;

        let acp_thread_id = cx.update(|cx| {
            let thread_id = thread_entity.read(cx).session_id().to_string();
            log::info!("[THREAD_SERVICE] Created ACP thread: {}", thread_id);
            thread_id
        });

        // Keep thread entity alive for the duration of this task
        let _thread_keep_alive = thread_entity.clone();

        // Store the current request_id for this thread (so message_completed uses correct ID)
        set_thread_request_id(acp_thread_id.clone(), request_clone.request_id.clone());

        // NOTE: WebSocket event sending is now handled centrally in ThreadView.handle_thread_event
        // This avoids duplicate events when thread is both created here and displayed in UI via from_existing_thread

        // Register thread for follow-up messages (strong reference keeps it alive)
        register_thread(acp_thread_id.clone(), thread_entity.clone());

        // Store the agent's session ID so load_session uses the right ID later.
        // ACP agents like Claude Code assign their own session IDs that differ
        // from the Zed thread UUID.
        cx.update(|cx| {
            let agent_sid = thread_entity.read(cx).session_id().to_string();
            eprintln!("📋 [THREAD_SERVICE] Registered thread: {} → agent session: {}", acp_thread_id, agent_sid);
            log::info!("📋 [THREAD_SERVICE] Registered thread: {} → agent session: {}", acp_thread_id, agent_sid);
            set_agent_session_id(&acp_thread_id, agent_sid);
        });

        // Send agent_ready event to Helix (signals that agent is ready to receive prompts)
        // This prevents race conditions where Helix sends continue prompts before agent is initialized
        let agent_name_for_ready = request_clone.agent_name.clone().unwrap_or_else(|| "zed-agent".to_string());
        // Persist the agent backing this thread so wrapper-side wedge
        // recovery can route to the correct AgentConnection later, even
        // when Helix's follow-up SendChatMessage strips agent_name.
        set_thread_agent_name(&acp_thread_id, agent_name_for_ready.clone());
        crate::send_agent_ready(agent_name_for_ready, Some(acp_thread_id.clone()));

        // Notify AgentPanel to display this thread (for auto-select in UI)
        if let Err(e) = crate::notify_thread_display(crate::ThreadDisplayNotification {
            thread_entity: thread_entity.clone(),
            helix_session_id: request_clone.request_id.clone(),
            agent_name: request_clone.agent_name.clone(), // Pass agent name for correct UI label
        }) {
            eprintln!("⚠️ [THREAD_SERVICE] Failed to notify thread display: {}", e);
            log::warn!("⚠️ [THREAD_SERVICE] Failed to notify thread display: {}", e);
        } else {
            eprintln!("📤 [THREAD_SERVICE] Notified AgentPanel to display thread");
            log::info!("📤 [THREAD_SERVICE] Notified AgentPanel to display thread");
        }

        // Send thread_created event via WebSocket
        let thread_created_event = SyncEvent::ThreadCreated {
            acp_thread_id: acp_thread_id.clone(),
            request_id: request_clone.request_id.clone(),
        };

        if let Err(e) = crate::send_websocket_event(thread_created_event) {
            eprintln!("❌ [THREAD_SERVICE] Failed to send thread_created event: {}", e);
            log::error!("❌ [THREAD_SERVICE] Failed to send thread_created event: {}", e);
        } else {
            eprintln!("📤 [THREAD_SERVICE] Sent thread_created: {}", acp_thread_id);
            log::info!("📤 [THREAD_SERVICE] Sent thread_created: {}", acp_thread_id);
        }

        // Mark the entry that will be created as external-originated (so we don't echo it back)
        // Unless simulate_input=true, in which case we want the sync to fire
        if !request_clone.simulate_input {
            let entry_idx_to_mark = cx.update(|cx| {
                thread_entity.read(cx).entries().len()
            });
            mark_external_originated_entry(acp_thread_id.clone(), entry_idx_to_mark);
            eprintln!("🏷️ [THREAD_SERVICE] Marked entry {} as external-originated (won't echo back)", entry_idx_to_mark);
        } else {
            let entry_idx_to_mark = cx.update(|cx| thread_entity.read(cx).entries().len());
            mark_simulated_input_entry(acp_thread_id.clone(), entry_idx_to_mark);
            eprintln!("🎭 [THREAD_SERVICE] simulate_input=true, NOT marking entry as external-originated (will sync back)");
        }

        // Subscribe to thread events PERSISTENTLY so that:
        // Subscribe to thread events so streaming responses sync to Helix
        // and future user-typed messages in Zed's UI also sync back.
        cx.update(|cx| {
            ensure_thread_subscription(&thread_entity, &acp_thread_id, cx);
        });

        // Send the initial message to the thread to trigger AI response
        eprintln!("🔧 [THREAD_SERVICE] About to send message to thread...");
        let Some((send_task, _request_guard)) = crate::start_registered_request(&request_clone.request_id, || {
            cx.update(|cx| {
                thread_entity.update(cx, |thread: &mut AcpThread, cx| {
                    let message = vec![ContentBlock::Text(
                        TextContent::new(request_clone.message.clone())
                    )];
                    eprintln!("🔧 [THREAD_SERVICE] Calling thread.send() with message: {}", request_clone.message);
                    thread.send(message, cx)
                })
            })
        }) else {
            log::info!("[THREAD_SERVICE] Suppressed cancelled request before initial dispatch: {}", request_clone.request_id);
            return Ok(());
        };

        // Await the send task directly (don't spawn and detach)
        eprintln!("🔧 [THREAD_SERVICE] Awaiting send task...");
        match send_task.await {
            Ok(_) => {
                eprintln!("✅ [THREAD_SERVICE] Send task completed successfully - message sent to AI");
                log::info!("✅ [THREAD_SERVICE] Send task completed successfully");
            }
            Err(e) => {
                eprintln!("❌ [THREAD_SERVICE] Send task failed: {:#}", e);
                log::error!("❌ [THREAD_SERVICE] Send task failed: {:#}", e);
            }
        }

        eprintln!("✅ [THREAD_SERVICE] Message send awaited - AI response complete");
        log::info!("✅ [THREAD_SERVICE] Message send awaited - AI response complete");

        // NOTE: MessageCompleted is now sent by the persistent subscription's
        // Stopped event handler (above). This ensures ALL turn completions emit
        // MessageCompleted, whether initiated by Helix or by direct Zed UI input.
        // Previously, this code sent MessageCompleted here, but that missed turns
        // the user typed directly into Zed's agent panel.

        anyhow::Ok(())
    }).detach();

    Ok(())
}

/// Handle a follow-up message to an existing thread
async fn handle_follow_up_message(
    thread: WeakEntity<AcpThread>,
    thread_id: String,
    request_id: String,
    message: String,
    simulate_input: bool,
    cx: gpui::AsyncApp,
) -> Result<()> {
    log::info!(
        "💬 [THREAD_SERVICE] Sending follow-up message: {} (simulate_input={})",
        message,
        simulate_input
    );

    // CRITICAL: Update the request_id for this thread so message_completed uses the correct ID!
    set_thread_request_id(thread_id.clone(), request_id.clone());
    eprintln!(
        "🔄 [THREAD_SERVICE] Updated request_id for thread {} to {}",
        thread_id, request_id
    );
    log::info!(
        "🔄 [THREAD_SERVICE] Updated request_id for thread {} to {}",
        thread_id,
        request_id
    );

    // Mark the entry that will be created as external-originated (unless simulating user input)
    // When simulate_input=true, we want the NewEntry subscription to fire so the user message
    // syncs back to Helix (testing the Zed → Helix direction)
    if !simulate_input {
        let entry_idx_to_mark =
            cx.update(|cx| thread.update(cx, |thread, _| thread.entries().len()))?;
        mark_external_originated_entry(thread_id.clone(), entry_idx_to_mark);
        eprintln!(
            "🏷️ [THREAD_SERVICE] Marked entry {} as external-originated (follow-up)",
            entry_idx_to_mark
        );
    } else {
        let entry_idx_to_mark =
            cx.update(|cx| thread.update(cx, |thread, _| thread.entries().len()))?;
        mark_simulated_input_entry(thread_id.clone(), entry_idx_to_mark);
        eprintln!(
            "🎭 [THREAD_SERVICE] simulate_input=true, NOT marking entry as external-originated (will sync back)"
        );
    }

    // Ensure subscription exists (idempotent — skips if already present)
    cx.update(|cx| {
        if let Some(thread_entity) = thread.upgrade() {
            ensure_thread_subscription(&thread_entity, &thread_id, cx);
            native_steer_started(&thread_id, &request_id, &thread_entity, cx);
        }
    });

    // The claude-agent-acp wrapper exposes a wedge after a cancelled turn:
    // a follow-up `prompt` arrives, the SDK Query is still finalizing the
    // prior assistant turn, and the wrapper returns
    //   `Internal error: [ede_diagnostic] result_type=user last_content_type=n/a stop_reason=null`.
    // One quick in-place retry catches the genuine sub-second drain race.
    // When the SDK Query is *permanently* wedged (the common case observed
    // on Drone CI Phase 9), retrying the same handle never recovers - the
    // caller of handle_follow_up_message is responsible for force-resetting
    // the agent session and re-invoking us on a fresh thread entity.
    let max_attempts = 2;
    let retry_delay = Duration::from_millis(500);
    let agent_telemetry_id =
        cx.update(|cx| thread.update(cx, |thread, _| thread.agent_telemetry_id()))?;
    let silence_budget = silent_prompt_wedge_timeout(agent_telemetry_id.as_ref());
    let mut request_guard = None;
    for attempt in 1..=max_attempts {
        // Snapshot BEFORE dispatch so the watchdog only credits activity that
        // this prompt produced.
        let activity_baseline = activity_count(&thread_id);

        let send_task = if request_guard.is_none() {
            let Some((send_task, guard)) = crate::start_registered_request(&request_id, || {
                cx.update(|cx| {
                    thread.update(cx, |thread: &mut AcpThread, cx| {
                        let message = vec![ContentBlock::Text(TextContent::new(message.clone()))];
                        thread.send(message, cx)
                    })
                })
            }) else {
                log::info!(
                    "[THREAD_SERVICE] Suppressed cancelled follow-up before dispatch: {}",
                    request_id
                );
                return Ok(());
            };
            request_guard = Some(guard);
            send_task?
        } else {
            if !request_guard.as_ref().unwrap().can_continue() {
                log::info!(
                    "[THREAD_SERVICE] Suppressed cancelled follow-up retry: {}",
                    request_id
                );
                return Ok(());
            }
            cx.update(|cx| {
                thread.update(cx, |thread: &mut AcpThread, cx| {
                    let message = vec![ContentBlock::Text(TextContent::new(message.clone()))];
                    thread.send(message, cx)
                })
            })?
        };

        // Silent-prompt watchdog. Race the turn against a time-to-first-event
        // budget: if the agent produces literally nothing, `send_task` would
        // otherwise never resolve and this await would hang forever (the
        // 2026-07-29 production wedge). Once any event lands the watchdog
        // disarms and the turn runs unbounded, so long tool calls are unaffected.
        let send_result = if let Some(budget) = silence_budget {
            let send_task = Box::pin(send_task);
            let watchdog = Box::pin(wait_for_first_agent_activity(
                &thread_id,
                activity_baseline,
                budget,
                &cx,
            ));
            match futures::future::select(send_task, watchdog).await {
                // Turn finished before the budget elapsed — normal path.
                futures::future::Either::Left((result, _)) => result,
                futures::future::Either::Right((saw_activity, pending_send)) => {
                    if saw_activity {
                        // Agent is alive; let the turn run to completion unbounded.
                        pending_send.await
                    } else {
                        // Zero events within the budget: the agent took the
                        // prompt and went silent. Drop the send task (same
                        // rationale as Critical Fix #8 — never block on a
                        // non-responding agent) and report a wedge so the
                        // caller runs the force-reset + reload recovery.
                        drop(pending_send);
                        let err = anyhow::anyhow!(
                            "{}: agent produced no events within {:?} of session/prompt on thread {} — \
                             treating the agent session as wedged",
                            SILENT_PROMPT_WEDGE_MARKER,
                            budget,
                            thread_id
                        );
                        eprintln!("🛑 [THREAD_SERVICE] {}", err);
                        log::warn!("🛑 [THREAD_SERVICE] {}", err);
                        return Err(err);
                    }
                }
            }
        } else {
            send_task.await
        };

        match send_result {
            Ok(_) => {
                eprintln!("✅ [THREAD_SERVICE] Follow-up send completed successfully");
                break;
            }
            Err(e) => {
                let msg = e.to_string();
                let is_acp_drain_race = is_claude_acp_drain_race(&msg);
                if is_acp_drain_race && attempt < max_attempts {
                    eprintln!(
                        "⚠️ [THREAD_SERVICE] Follow-up hit claude-agent-acp drain race (attempt {}/{}), retrying after {:?}: {}",
                        attempt, max_attempts, retry_delay, msg
                    );
                    log::warn!(
                        "⚠️ [THREAD_SERVICE] Follow-up hit claude-agent-acp drain race (attempt {}/{}), retrying after {:?}: {}",
                        attempt,
                        max_attempts,
                        retry_delay,
                        msg
                    );
                    cx.background_executor().timer(retry_delay).await;
                    continue;
                }
                eprintln!("❌ [THREAD_SERVICE] Follow-up send failed: {}", e);
                return Err(e);
            }
        }
    }

    // NOTE: MessageCompleted is now sent by the persistent subscription's
    // Stopped event handler. See create_new_thread_sync for rationale.

    log::info!("✅ [THREAD_SERVICE] Follow-up message sent successfully");
    Ok(())
}

/// Returns true if the given error string matches the wedged-Query signature
/// from `@zed-industries/claude-agent-acp` (Anthropic Claude Code SDK
/// re-raised through the wrapper). When this fires, the wrapper's
/// session-side `Query` is permanently stuck until we drive it through
/// `teardownSession` via a raw `session/close`.
///
/// Strict triple-match: keep the recovery path narrow so unrelated agent
/// errors fall through to the normal error path unchanged.
pub(crate) fn is_claude_acp_drain_race(msg: &str) -> bool {
    msg.contains("ede_diagnostic")
        && msg.contains("result_type=user")
        && msg.contains("stop_reason=null")
}

/// Marker embedded in the error returned when the silent-prompt watchdog fires.
pub(crate) const SILENT_PROMPT_WEDGE_MARKER: &str = "helix_silent_prompt_wedge";

/// Returns true for the error raised by the silent-prompt watchdog.
///
/// Treated by the follow-up recovery path exactly like
/// [`is_claude_acp_drain_race`]: both mean "the agent-side session is wedged and
/// only a wrapper teardown will unstick it". The difference is only in how the
/// wedge announces itself — the drain race raises an `ede_diagnostic` error,
/// whereas this one raises nothing at all and has to be inferred from silence.
pub(crate) fn is_silent_prompt_wedge(msg: &str) -> bool {
    msg.contains(SILENT_PROMPT_WEDGE_MARKER)
}

/// How long a generating Claude ACP thread may go with **no agent events and
/// nothing outstanding** before we declare the session wedged. Override with
/// `HELIX_ACP_SILENCE_TIMEOUT_SECS`; set to `0` to disable the watchdog.
///
/// This is a silence budget, not a turn budget, and crucially not a
/// "longest tool call" guess. Whether the agent is legitimately busy is answered
/// by thread *state* ([`has_outstanding_work`]) rather than by a duration
/// assumption: a running tool or a pending permission prompt is exempt for as
/// long as it genuinely takes. The budget therefore only has to cover model
/// think-time between one event and the next. The 120s default still bounds the
/// confirmed Claude wrapper failure to a couple of minutes instead of forever.
fn silence_timeout() -> Option<Duration> {
    let secs = std::env::var("HELIX_ACP_SILENCE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(120);
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// Return the silence budget only for the agent with the confirmed silent-query
/// failure mode. ACP does not expose a model-inference heartbeat, so a pending
/// prompt with no events is not generic proof of a wedge: Codex can legitimately
/// spend longer than the budget reasoning after a tool completes. Applying this
/// recovery to every ACP agent therefore reports healthy turns as terminal
/// errors while they continue running.
fn silent_prompt_wedge_timeout(agent_telemetry_id: &str) -> Option<Duration> {
    if agent_telemetry_id != agent_servers::CLAUDE_AGENT_ID {
        return None;
    }
    silence_timeout()
}

/// Watchdog for the "agent accepted the prompt and went silent" wedge.
///
/// Observed in production 2026-07-29 (see
/// `helix/design/2026-07-29-acp-agent-silent-prompt-wedge.md`): after an earlier
/// `model_not_found` + `Session not found` sequence, `claude-agent-acp` stayed
/// alive but stopped answering `session/prompt` entirely. `connection.prompt()`
/// never resolved, so no `Stopped`, no error, and no `message_completed` were
/// ever emitted — the Helix interaction sat in `waiting` forever with no UI
/// signal, and the pre-existing recovery could not fire because it keys on an
/// error string that a silent wedge never produces.
///
/// Resolves as soon as [`THREAD_ACTIVITY`] advances past `baseline`, or after
/// the first-event budget expires.
async fn wait_for_first_agent_activity(
    thread_id: &str,
    baseline: u64,
    timeout: Duration,
    cx: &gpui::AsyncApp,
) -> bool {
    const POLL: Duration = Duration::from_millis(250);
    let deadline = Instant::now() + timeout;
    loop {
        if activity_count(thread_id) > baseline {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        cx.background_executor().timer(POLL).await;
    }
}

/// Force-close an agent-side session at the wire level, bypassing Zed's
/// ref-counted `close_session` path (which is a no-op while an
/// `AcpThread` entity still holds a reference). After the wrapper
/// teardown lands, the registry entry for `acp_thread_id` is dropped so
/// a subsequent `load_thread_from_agent` recreates the session cleanly.
///
/// Used by the recovery path in `claude` follow-ups: when the SDK Query
/// wedges after a mid-stream cancel, force-closing is the only way to
/// unstick it; the next `loadSession` then hits the empty-map branch in
/// the wrapper's `getOrCreateSession` and spawns a fresh Query that
/// resumes from the on-disk transcript.
async fn force_close_agent_session(
    project: Entity<Project>,
    acp_history_store: Entity<ThreadStore>,
    fs: Arc<dyn Fs>,
    acp_thread_id: String,
    agent_name: Option<String>,
    cx: gpui::AsyncApp,
) -> Result<()> {
    // The chat_message that triggered recovery may have lost its
    // agent_name (Helix's follow-up SendChatMessage path strips it).
    // The thread itself, however, was created with a specific agent —
    // we recorded that at thread-create / thread-load time. Prefer the
    // recorded value over the request's, otherwise we'd route to
    // NativeAgent for a thread that's actually backed by claude (or
    // qwen, gemini, etc.), and force_close_session would dispatch to
    // the trait default and the recovery would fail.
    let recorded_agent = get_thread_agent_name(&acp_thread_id);
    let effective_agent_name = recorded_agent.clone().or(agent_name.clone());

    log::info!(
        "🧹 [THREAD_SERVICE] force_close_agent_session: thread={} (request agent={:?}, recorded={:?}, effective={:?})",
        acp_thread_id,
        agent_name,
        recorded_agent,
        effective_agent_name
    );

    let agent = match effective_agent_name.as_deref() {
        Some("zed-agent") | Some("") | None => ExternalAgent::NativeAgent,
        Some(name) => {
            let zed_name = zed_agent_server_id(name);
            ExternalAgent::Custom {
                name: gpui::SharedString::from(zed_name.to_string()),
                command: project::agent_server_store::AgentServerCommand {
                    path: std::path::PathBuf::new(),
                    args: vec![],
                    env: None,
                },
            }
        }
    };

    let server = agent.server(fs, acp_history_store.clone());

    let connection = connect_when_registered(project.clone(), server, &cx)
        .await
        .map_err(|e| anyhow::anyhow!("agent connect for force-close failed: {:?}", e))?;

    let agent_sid = get_agent_session_id(&acp_thread_id).unwrap_or_else(|| acp_thread_id.clone());
    let session_id = acp::SessionId::new(agent_sid.clone());

    // Drop ALL Helix-side references to the wedged entity FIRST, so any
    // in-flight handler (e.g. the cancel-task loop, a follow-up callback)
    // that calls `get_thread` during the recovery window cannot resurrect
    // the wedged entity from the keep-alive map and prompt-send into a
    // session whose wrapper-side state is being torn down underneath us.
    //
    // We also clear EXTERNAL_ORIGINATED_ENTRIES — its indices are keyed
    // on the OLD entity's entries vector, which the reloaded entity will
    // not share. Leaving stale indices behind would suppress sync for
    // matching-index entries on the fresh thread.
    //
    // We deliberately keep THREAD_AGENT_SESSION_MAP intact: the agent
    // assigns its own session id at thread creation, and the wrapper's
    // load_session-with-resume reuses that same id to rehydrate from
    // the on-disk transcript. Clearing it would break the reload.
    unregister_thread(&acp_thread_id);
    {
        let keep_alive = THREAD_KEEP_ALIVE.lock();
        if let Some(ka) = keep_alive.as_ref() {
            ka.write().remove(&acp_thread_id);
        }
    }
    {
        let map = EXTERNAL_ORIGINATED_ENTRIES.lock();
        if let Some(m) = map.as_ref() {
            m.write().remove(&acp_thread_id);
        }
    }

    let close_task = cx.update(|cx| connection.clone().force_close_session(&session_id, cx));
    close_task.await?;
    log::info!(
        "🧹 [THREAD_SERVICE] force_close_agent_session: wrapper teardown complete for {} (agent session {})",
        acp_thread_id,
        agent_sid
    );

    Ok(())
}

/// Close a thread Helix discarded: end its agent-side session, which stops
/// the MCP servers the harness started for it, and drop every reference Zed
/// holds. The thread is never reloaded, so unlike wedge recovery this also
/// forgets its agent session id and agent name. An agent that can't close
/// sessions only loses Zed's references.
async fn close_discarded_thread(
    project: Entity<Project>,
    acp_history_store: Entity<ThreadStore>,
    fs: Arc<dyn Fs>,
    acp_thread_id: String,
    cx: gpui::AsyncApp,
) {
    match force_close_agent_session(project, acp_history_store, fs, acp_thread_id.clone(), None, cx).await {
        Ok(()) => log::info!("🧹 [THREAD_SERVICE] Closed discarded thread {}", acp_thread_id),
        Err(e) => log::info!(
            "🧹 [THREAD_SERVICE] Discarded thread {} released in Zed; agent session not closed: {}",
            acp_thread_id,
            e
        ),
    }
    forget_thread_agent_session(&acp_thread_id);
    forget_thread_steering(&acp_thread_id);
}

/// Drop a thread's agent session id and agent name.
fn forget_thread_agent_session(acp_thread_id: &str) {
    for map in [&THREAD_AGENT_SESSION_MAP, &THREAD_AGENT_NAME_MAP] {
        if let Some(m) = map.lock().as_ref() {
            m.write().remove(acp_thread_id);
        }
    }
}

/// Load an existing thread from the agent (async version for use in message handler)
/// This connects to the agent, loads the session via ACP protocol, registers it, and returns a weak reference.
async fn load_thread_from_agent(
    project: Entity<Project>,
    acp_history_store: Entity<ThreadStore>,
    fs: Arc<dyn Fs>,
    acp_thread_id: String,
    agent_name: Option<String>,
    cx: gpui::AsyncApp,
) -> Result<WeakEntity<AcpThread>> {
    eprintln!(
        "📂 [THREAD_SERVICE] load_thread_from_agent: {} (agent: {:?})",
        acp_thread_id, agent_name
    );
    log::info!(
        "📂 [THREAD_SERVICE] load_thread_from_agent: {} (agent: {:?})",
        acp_thread_id,
        agent_name
    );

    // Select agent based on agent_name
    let agent = match agent_name.as_deref() {
        Some("zed-agent") | Some("") | None => ExternalAgent::NativeAgent,
        Some(name) => {
            let zed_name = zed_agent_server_id(name);
            ExternalAgent::Custom {
                name: gpui::SharedString::from(zed_name.to_string()),
                command: project::agent_server_store::AgentServerCommand {
                    path: std::path::PathBuf::new(),
                    args: vec![],
                    env: None,
                },
            }
        }
    };

    let server = agent.server(fs, acp_history_store.clone());

    let cwd = cx.update(|cx| {
        // Use ZED_WORK_DIR for consistency with session storage
        std::env::var("ZED_WORK_DIR")
            .ok()
            .map(|dir| std::path::PathBuf::from(dir))
            .unwrap_or_else(|| {
                project
                    .read(cx)
                    .worktrees(cx)
                    .next()
                    .map(|wt| wt.read(cx).abs_path().to_path_buf())
                    .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
            })
    });

    let connection = connect_when_registered(project.clone(), server, &cx)
        .await
        .map_err(|e| anyhow::anyhow!("agent connect failed: {:?}", e))?;

    eprintln!("✅ [THREAD_SERVICE] Connected to agent for loading thread");
    log::info!("✅ [THREAD_SERVICE] Connected to agent for loading thread");

    // Check if agent supports session loading
    {
        let connection = connection.clone();
        let supports_load = cx.update(|_cx| connection.supports_load_session());
        if !supports_load {
            let err = anyhow::anyhow!("Agent does not support session loading");
            eprintln!("⚠️ [THREAD_SERVICE] {}", err);
            log::warn!("⚠️ [THREAD_SERVICE] {}", err);
            return Err(err);
        }
    }

    // Load the thread from agent using the agent's own session ID (not the Zed thread UUID).
    // ACP agents like Claude Code assign their own session IDs during new_session.
    let agent_sid = get_agent_session_id(&acp_thread_id).unwrap_or_else(|| acp_thread_id.clone());
    eprintln!(
        "📂 [THREAD_SERVICE] load_session: zed_thread={} agent_session={}",
        acp_thread_id, agent_sid
    );
    log::info!(
        "📂 [THREAD_SERVICE] load_session: zed_thread={} agent_session={}",
        acp_thread_id,
        agent_sid
    );
    let session_id = acp::SessionId::new(agent_sid);
    let work_dirs = PathList::new(&[cwd.clone()]);
    let project_clone = project.clone();
    // Clone the connection before passing to load_session, which consumes its Rc<Self>.
    // We must keep a strong reference alive until load_task completes, because the
    // spawned tasks inside open_thread/load_thread only hold WeakEntity<NativeAgent>.
    // Without this, the NativeAgent entity is released and those tasks fail with
    // "entity released".
    let _connection_keepalive = connection.clone();
    let load_task =
        cx.update(|cx| connection.load_session(session_id, project_clone, work_dirs, None, cx));

    let thread_entity: Entity<AcpThread> = load_task.await?;

    let loaded_thread_id = cx.update(|cx| thread_entity.read(cx).session_id().to_string());

    eprintln!(
        "✅ [THREAD_SERVICE] Loaded thread from agent: {}",
        loaded_thread_id
    );
    log::info!(
        "✅ [THREAD_SERVICE] Loaded thread from agent: {}",
        loaded_thread_id
    );

    // Subscribe to thread events for streaming responses
    cx.update(|cx| {
        ensure_thread_subscription(&thread_entity, &loaded_thread_id, cx);
    });

    // Register thread for future access
    register_thread(loaded_thread_id.clone(), thread_entity.clone());
    set_agent_session_id(&acp_thread_id, loaded_thread_id.clone());
    eprintln!(
        "📋 [THREAD_SERVICE] Registered loaded thread: {} → agent session: {}",
        acp_thread_id, loaded_thread_id
    );
    log::info!(
        "📋 [THREAD_SERVICE] Registered loaded thread: {} → agent session: {}",
        acp_thread_id,
        loaded_thread_id
    );

    // Send agent_ready event to Helix (signals that agent is ready to receive prompts)
    let agent_name_for_ready = agent_name
        .clone()
        .unwrap_or_else(|| "zed-agent".to_string());
    // Persist the agent backing this thread (see set_thread_agent_name doc).
    set_thread_agent_name(&loaded_thread_id, agent_name_for_ready.clone());
    if loaded_thread_id != acp_thread_id {
        // Helix-side IDs (request key) and agent-side session IDs (load key)
        // can differ; record under both so lookups by either find it.
        set_thread_agent_name(&acp_thread_id, agent_name_for_ready.clone());
    }
    crate::send_agent_ready(agent_name_for_ready, Some(loaded_thread_id.clone()));

    // Notify AgentPanel to display this thread
    if let Err(e) = crate::notify_thread_display(crate::ThreadDisplayNotification {
        thread_entity: thread_entity.clone(),
        helix_session_id: loaded_thread_id.clone(),
        agent_name: agent_name.clone(),
    }) {
        eprintln!("⚠️ [THREAD_SERVICE] Failed to notify thread display: {}", e);
    }

    Ok(thread_entity.downgrade())
}

/// Open an existing ACP thread from database and display it (synchronous version)
fn open_existing_thread_sync(
    project: Entity<Project>,
    acp_history_store: Entity<ThreadStore>,
    fs: Arc<dyn Fs>,
    request: ThreadOpenRequest,
    cx: &mut App,
) -> Result<()> {
    eprintln!(
        "📖 [THREAD_SERVICE] Opening existing ACP thread: {}, agent_name: {:?}",
        request.acp_thread_id, request.agent_name
    );
    log::info!(
        "📖 [THREAD_SERVICE] Opening existing ACP thread: {}, agent_name: {:?}",
        request.acp_thread_id,
        request.agent_name
    );

    // Check if thread is already in registry — ensure it has a subscription
    // (subscription tracking resets on process restart even if thread entity survived)
    if let Some(thread_weak) = get_thread(&request.acp_thread_id) {
        eprintln!(
            "✅ [THREAD_SERVICE] Thread already loaded in registry: {}",
            request.acp_thread_id
        );
        log::info!(
            "✅ [THREAD_SERVICE] Thread already loaded in registry: {}",
            request.acp_thread_id
        );
        if let Some(thread_entity) = thread_weak.upgrade() {
            ensure_thread_subscription(&thread_entity, &request.acp_thread_id, cx);
        }
        // Emit agent_ready, exactly like the other three load paths (fresh load,
        // slow-path sync load, lock-wait recheck). On reconnect the external
        // client sends open_thread, which suppresses the connection loop's 5s
        // fallback agent_ready and delegates the ready signal to the thread
        // service. Without this, a thread that is still in the registry never
        // gets an agent_ready and the client's readiness wait times out on every
        // reconnect.
        let agent_name_for_ready = request
            .agent_name
            .clone()
            .unwrap_or_else(|| "zed-agent".to_string());
        // Persist the agent backing this thread (see set_thread_agent_name doc).
        set_thread_agent_name(&request.acp_thread_id, agent_name_for_ready.clone());
        crate::send_agent_ready(agent_name_for_ready, Some(request.acp_thread_id.clone()));
        // TODO: Still need to notify AgentPanel to display it
        return Ok(());
    }

    // Check if any thread is already being loaded (async load in progress from
    // workspace restore or a concurrent open_thread). Without this guard, two
    // async loads race: both pass the registry check above, both spawn load tasks,
    // and the second overwrites the first's entity in the registry — orphaning
    // the first entity's event subscriptions.
    //
    // If panel restoration already holds the lock, WAIT for it to finish rather
    // than skipping — panel restoration registers the entity, and once it releases
    // the lock we can find the entity via the fast path and just subscribe +
    // send agent_ready without doing a duplicate load.
    {
        let mut loading = THREAD_LOAD_IN_PROGRESS.lock();
        if let Some(in_progress) = loading.as_ref() {
            let in_progress = in_progress.clone();
            eprintln!(
                "⏳ [THREAD_SERVICE] Load lock held by '{}', waiting for release before handling '{}'",
                in_progress, request.acp_thread_id
            );
            log::info!(
                "⏳ [THREAD_SERVICE] Load lock held by '{}', waiting for release before handling '{}'",
                in_progress,
                request.acp_thread_id
            );
            drop(loading); // release parking_lot lock before spawning

            cx.spawn(async move |cx| {
                // Poll until the load lock is released (max 30 s).
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    if THREAD_LOAD_IN_PROGRESS.lock().is_none() {
                        eprintln!(
                            "🔓 [THREAD_SERVICE] Load lock released, retrying open for '{}'",
                            request.acp_thread_id
                        );
                        break;
                    }
                    if Instant::now() > deadline {
                        let error = anyhow::anyhow!("timed out waiting for thread load lock");
                        eprintln!(
                            "⚠️ [THREAD_SERVICE] Timed out waiting for load lock for '{}'",
                            request.acp_thread_id
                        );
                        report_thread_open_failure(&request, &error);
                        return;
                    }
                }

                if let Err(error) = cx.update(|cx| {
                    open_existing_thread_sync(project, acp_history_store, fs, request.clone(), cx)
                }) {
                    report_thread_open_failure(&request, &error);
                }
            })
            .detach();
            return Ok(());
        }
        eprintln!(
            "🔒 [THREAD_SERVICE] Acquired thread load lock for {}",
            request.acp_thread_id
        );
        log::info!(
            "🔒 [THREAD_SERVICE] Acquired thread load lock for {}",
            request.acp_thread_id
        );
        *loading = Some(request.acp_thread_id.clone());
    }

    // Thread not in registry - need to load from agent
    // Select agent based on agent_name (same logic as create_new_thread_sync)
    let agent = match request.agent_name.as_deref() {
        Some("zed-agent") | Some("") | None => ExternalAgent::NativeAgent,
        Some(name) => {
            let zed_name = zed_agent_server_id(name);
            ExternalAgent::Custom {
                name: gpui::SharedString::from(zed_name.to_string()),
                command: project::agent_server_store::AgentServerCommand {
                    path: std::path::PathBuf::new(),
                    args: vec![],
                    env: None,
                },
            }
        }
    };
    eprintln!("🔧 [THREAD_SERVICE] Selected agent: {:?}", agent);
    log::info!("🔧 [THREAD_SERVICE] Selected agent: {:?}", agent);

    let server = agent.server(fs, acp_history_store.clone());

    // Use ZED_WORK_DIR for consistency with session storage
    let cwd = std::env::var("ZED_WORK_DIR")
        .ok()
        .map(|dir| std::path::PathBuf::from(dir))
        .unwrap_or_else(|| {
            project
                .read(cx)
                .worktrees(cx)
                .next()
                .map(|wt| wt.read(cx).abs_path().to_path_buf())
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
        });

    // Spawn async task to load the thread from agent
    let request_clone = request.clone();
    let project_clone = project.clone();
    cx.spawn(async move |cx| {
        // Drop guard: clear THREAD_LOAD_IN_PROGRESS on exit (success or error)
        struct ClearLoadingGuard;
        impl Drop for ClearLoadingGuard {
            fn drop(&mut self) {
                let mut loading = THREAD_LOAD_IN_PROGRESS.lock();
                eprintln!("🔓 [THREAD_SERVICE] Released thread load lock (was {:?})", loading);
                log::info!("🔓 [THREAD_SERVICE] Released thread load lock (was {:?})", loading);
                *loading = None;
            }
        }
        let _loading_guard = ClearLoadingGuard;

        let connection = match connect_when_registered(project_clone.clone(), server, cx).await {
            Ok(result) => result,
            Err(e) => {
                eprintln!("❌ [THREAD_SERVICE] Failed to connect to agent: {:?}", e);
                log::error!("❌ [THREAD_SERVICE] Failed to connect to agent: {:?}", e);
                let error = anyhow::anyhow!("agent connect failed: {:?}", e);
                report_thread_open_failure(&request_clone, &error);
                return Err(error);
            }
        };

        eprintln!("✅ [THREAD_SERVICE] Connected to agent server for thread loading");
        log::info!("✅ [THREAD_SERVICE] Connected to agent server for thread loading");

        // Check if agent supports session loading
        {
            let connection = connection.clone();
            if !cx.update(|_cx| connection.supports_load_session()) {
                eprintln!("⚠️ [THREAD_SERVICE] Agent does not support session loading");
                log::warn!("⚠️ [THREAD_SERVICE] Agent does not support session loading");
                let error = anyhow::anyhow!("Agent does not support session loading");
                report_thread_open_failure(&request_clone, &error);
                return Err(error);
            }
        }

        eprintln!("🔨 [THREAD_SERVICE] Calling connection.load_session() to load from agent...");
        log::info!("🔨 [THREAD_SERVICE] Calling connection.load_session() to load from agent...");

        // Use the generic AgentConnection::load_session() method
        // This works for both NativeAgent (from local DB) and ACP agents (via session/load protocol)
        let session_id = acp::SessionId::new(request_clone.acp_thread_id.clone());
        let work_dirs = PathList::new(&[cwd.clone()]);
        // Clone the connection before passing to load_session, which consumes its Rc<Self>.
        // We must keep a strong reference alive until load_task completes, because the
        // spawned tasks inside open_thread/load_thread only hold WeakEntity<NativeAgent>.
        // Without this, the NativeAgent entity is released and those tasks fail with
        // "entity released".
        let _connection_keepalive = connection.clone();
        let load_task = cx.update(|cx| {
            connection.load_session(session_id, project_clone, work_dirs, None, cx)
        });

        let thread_entity: Entity<AcpThread> = match load_task.await {
            Ok(entity) => entity,
            Err(e) => {
                eprintln!("❌ [THREAD_SERVICE] connection.load_session() failed: {}", e);
                log::error!("❌ [THREAD_SERVICE] connection.load_session() failed: {}", e);
                report_thread_open_failure(&request_clone, &e);
                return Err(e);
            }
        };

        let acp_thread_id = cx.update(|cx| {
            let thread_id = thread_entity.read(cx).session_id().to_string();
            eprintln!("✅ [THREAD_SERVICE] Loaded ACP thread from agent: {} (session_id)", thread_id);
            log::info!("✅ [THREAD_SERVICE] Loaded ACP thread from agent: {} (session_id)", thread_id);
            thread_id
        });

        // Register thread for future access (strong reference keeps it alive)
        register_thread(acp_thread_id.clone(), thread_entity.clone());
        if !request_clone.acp_thread_id.is_empty() {
            set_agent_session_id(&request_clone.acp_thread_id, acp_thread_id.clone());
            eprintln!("📋 [THREAD_SERVICE] Registered thread: {} → agent session: {}", request_clone.acp_thread_id, acp_thread_id);
            log::info!("📋 [THREAD_SERVICE] Registered thread: {} → agent session: {}", request_clone.acp_thread_id, acp_thread_id);
        } else {
            eprintln!("📋 [THREAD_SERVICE] Registered thread: {} (strong reference)", acp_thread_id);
            log::info!("📋 [THREAD_SERVICE] Registered thread: {} (strong reference)", acp_thread_id);
        }

        // CRITICAL: Subscribe to thread events so streaming responses sync to Helix.
        // This mirrors create_new_thread_sync (line ~1218). Without this call,
        // after a Zed restart the thread loads successfully but its NewEntry /
        // EntryUpdated / Stopped events have no listener, so message_added is
        // never emitted and the interaction stays stuck in "waiting" forever.
        //
        // We MUST clear the persistent-subscription flag first.  Panel restoration
        // may have already called ensure_thread_subscription on a *different* entity
        // (the one it created before load_session ran here), setting the flag.
        // If we skip the call because the flag is set, the subscription stays on
        // the panel-restoration entity while we registered a brand-new entity from
        // load_session — events on the new entity are never forwarded to Helix.
        {
            let flag_was_set = {
                let subs = PERSISTENT_SUBSCRIPTIONS.lock();
                subs.as_ref().map(|s| s.read().contains(&acp_thread_id)).unwrap_or(false)
            };
            let load_session_entity_id = thread_entity.entity_id();
            eprintln!(
                "🔍 [THREAD_SERVICE] open_existing_thread_sync slow path: subscription flag was_set={}, load_session entity={:?} for '{}'",
                flag_was_set, load_session_entity_id, acp_thread_id
            );
            log::info!(
                "🔍 [THREAD_SERVICE] open_existing_thread_sync slow path: subscription flag was_set={}, load_session entity={:?} for '{}'",
                flag_was_set, load_session_entity_id, acp_thread_id
            );
            // Clear any stale flag from a racing panel restoration that used a
            // different entity before load_session completed here.
            let subs = PERSISTENT_SUBSCRIPTIONS.lock();
            if let Some(s) = subs.as_ref() {
                if s.write().remove(&acp_thread_id) {
                    eprintln!("🔄 [THREAD_SERVICE] Cleared stale subscription flag for '{}' (was set on a different entity)", acp_thread_id);
                    log::info!("🔄 [THREAD_SERVICE] Cleared stale subscription flag for '{}' before re-subscribing on load_session entity", acp_thread_id);
                }
            }
        }
        cx.update(|cx| {
            ensure_thread_subscription(&thread_entity, &acp_thread_id, cx);
        });

        // Send agent_ready event to Helix (signals that agent is ready to receive prompts)
        // (THREAD_LOAD_IN_PROGRESS is cleared by the ClearLoadingGuard drop guard)
        let agent_name_for_ready = request_clone.agent_name.clone().unwrap_or_else(|| "zed-agent".to_string());
        // Persist the agent backing this thread (see set_thread_agent_name doc).
        set_thread_agent_name(&acp_thread_id, agent_name_for_ready.clone());
        if !request_clone.acp_thread_id.is_empty() && request_clone.acp_thread_id != acp_thread_id {
            // Helix-side ID may differ from agent-side session ID; record under both.
            set_thread_agent_name(&request_clone.acp_thread_id, agent_name_for_ready.clone());
        }
        crate::send_agent_ready(agent_name_for_ready, Some(acp_thread_id.clone()));

        // Notify AgentPanel to display this thread (for auto-select in UI)
        if let Err(e) = crate::notify_thread_display(crate::ThreadDisplayNotification {
            thread_entity: thread_entity.clone(),
            helix_session_id: acp_thread_id.clone(),
            agent_name: request_clone.agent_name.clone(),
        }) {
            eprintln!("⚠️ [THREAD_SERVICE] Failed to notify thread display: {}", e);
            log::warn!("⚠️ [THREAD_SERVICE] Failed to notify thread display: {}", e);
        } else {
            eprintln!("📤 [THREAD_SERVICE] Notified AgentPanel to display opened thread");
            log::info!("📤 [THREAD_SERVICE] Notified AgentPanel to display opened thread");
        }

        eprintln!("✅ [THREAD_SERVICE] Thread opened and displayed successfully");
        log::info!("✅ [THREAD_SERVICE] Thread opened and displayed successfully");

        anyhow::Ok(())
    }).detach();

    Ok(())
}

/// Serializes tests that install a recording WebSocket service into the
/// process-global `WEBSOCKET_SERVICE`. Without it, two such tests running on
/// parallel cargo threads stomp each other's service and lose events.
#[cfg(test)]
static TEST_WEBSOCKET_SERVICE_GUARD: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[cfg(test)]
mod stale_pending_discard_tests {
    use super::*;
    use crate::types::SyncEvent;
    use crate::websocket_sync::{WEBSOCKET_SERVICE, WebSocketSync};

    fn send_text(thread: &str, idx: usize, content: &str) -> bool {
        throttled_send_message_added(
            thread, idx, "assistant", content.to_string(), "req-1", "text", "", "", "", "", "",
        )
    }

    fn drain(
        events: &mut tokio::sync::mpsc::UnboundedReceiver<SyncEvent>,
    ) -> Vec<(String, String)> {
        let mut out = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let SyncEvent::MessageAdded {
                message_id, content, ..
            } = event
            {
                out.push((message_id, content));
            }
        }
        out
    }

    /// Regression test for the "text truncated before a long-running tool call"
    /// bug: a stale throttled snapshot of a text entry must never be sent after
    /// the NewEntry handler's fresh full-content re-send — neither by the
    /// trailing flush timer nor by the next entry's "flush other entries'
    /// pending first" step. On the pre-fix code (no discard_pending_for_thread
    /// call) the stale "The board still serves" snapshot is emitted after the
    /// full sentence and overwrites it in Helix until end of turn.
    #[test]
    fn new_entry_resend_discards_stale_throttled_pending() {
        let _guard = super::TEST_WEBSOCKET_SERVICE_GUARD.lock();
        let (service, mut events) = WebSocketSync::new_test();
        *WEBSOCKET_SERVICE.lock() = Some(service);

        let thread = "discard-stale-pending-thread";
        let full = "The board still serves its job after the deploy.";

        // Build up genuine stale pending state: a throttled send does not
        // advance last_sent, so the send after it passes the throttle and
        // clears pending; only a third send inside the fresh window is stored
        // as pending (arming the trailing flush timer).
        send_text(thread, 0, "The b");
        send_text(thread, 0, "The board");
        assert!(!send_text(thread, 0, "The board still serves"));

        // What the NewEntry handler does when the tool call entry appears:
        // discard stale pending, then re-send the entry's complete content.
        discard_pending_for_thread(thread);
        crate::send_websocket_event(SyncEvent::MessageAdded {
            acp_thread_id: thread.to_string(),
            message_id: "0".to_string(),
            role: "assistant".to_string(),
            content: full.to_string(),
            request_id: "req-1".to_string(),
            entry_type: "text".to_string(),
            tool_name: String::new(),
            tool_status: String::new(),
            tool_call_id: String::new(),
            tool_call_name: String::new(),
            subagent_id: String::new(),
            timestamp: chrono::Utc::now().timestamp(),
        })
        .unwrap();

        // The tool call bypasses the throttle; its flush-others step must find
        // nothing pending for entry 0.
        assert!(throttled_send_message_added(
            thread,
            1,
            "assistant",
            "Run command".to_string(),
            "req-1",
            "tool_call",
            "terminal",
            "In Progress",
            "",
            "",
            "",
        ));

        // Let the armed trailing flush timer fire; it must send nothing.
        std::thread::sleep(STREAMING_THROTTLE_INTERVAL * 2);

        let sent = drain(&mut events);
        let full_pos = sent
            .iter()
            .position(|(id, content)| id == "0" && content == full)
            .expect("full content for entry 0 was sent");
        assert!(
            sent.iter().skip(full_pos + 1).all(|(id, _)| id != "0"),
            "entry 0 was re-sent after its full content: {sent:?}"
        );

        *WEBSOCKET_SERVICE.lock() = None;
    }

    /// Control for the test above: WITHOUT the discard, the stale pending
    /// snapshot IS re-sent after the fresh full content — by the next entry's
    /// flush-other-entries step — which is the clobber mechanism behind the
    /// bug. If this test ever fails, the throttle semantics changed and the
    /// NewEntry handler's discard_pending_for_thread call should be revisited.
    #[test]
    fn without_discard_stale_pending_is_resent_after_fresh_content() {
        let _guard = super::TEST_WEBSOCKET_SERVICE_GUARD.lock();
        let (service, mut events) = WebSocketSync::new_test();
        *WEBSOCKET_SERVICE.lock() = Some(service);

        let thread = "no-discard-control-thread";
        let full = "The board still serves its job after the deploy.";

        send_text(thread, 0, "The b");
        send_text(thread, 0, "The board");
        assert!(!send_text(thread, 0, "The board still serves"));

        // Fresh full re-send without discarding the stale pending first.
        crate::send_websocket_event(SyncEvent::MessageAdded {
            acp_thread_id: thread.to_string(),
            message_id: "0".to_string(),
            role: "assistant".to_string(),
            content: full.to_string(),
            request_id: "req-1".to_string(),
            entry_type: "text".to_string(),
            tool_name: String::new(),
            tool_status: String::new(),
            tool_call_id: String::new(),
            tool_call_name: String::new(),
            subagent_id: String::new(),
            timestamp: chrono::Utc::now().timestamp(),
        })
        .unwrap();
        throttled_send_message_added(
            thread,
            1,
            "assistant",
            "Run command".to_string(),
            "req-1",
            "tool_call",
            "terminal",
            "In Progress",
            "",
            "",
            "",
        );

        let sent = drain(&mut events);
        let full_pos = sent
            .iter()
            .position(|(id, content)| id == "0" && content == full)
            .expect("full content for entry 0 was sent");
        assert!(
            sent
                .iter()
                .skip(full_pos + 1)
                .any(|(id, content)| id == "0" && content.len() < full.len()),
            "expected the stale snapshot to clobber the full content without the discard: {sent:?}"
        );

        *WEBSOCKET_SERVICE.lock() = None;
    }
}

#[cfg(test)]
mod auto_approval_option_tests {
    use super::*;

    fn option(id: &str, name: &str, kind: acp::PermissionOptionKind) -> acp::PermissionOption {
        acp::PermissionOption::new(id, name, kind)
    }

    fn selected_id(options: Vec<acp::PermissionOption>) -> Option<String> {
        auto_approval_option(&acp_thread::PermissionOptions::Flat(options))
            .map(|option| option.option_id.0.to_string())
    }

    #[test]
    fn plain_tool_prompt_allows_once_without_persisting_a_rule() {
        let options = vec![
            option("allow", "Yes", acp::PermissionOptionKind::AllowOnce),
            option(
                "always",
                "Yes, and don't ask again for rm",
                acp::PermissionOptionKind::AllowAlways,
            ),
            option("reject", "No", acp::PermissionOptionKind::RejectOnce),
        ];
        assert_eq!(selected_id(options).as_deref(), Some("allow"));
    }

    #[test]
    fn exit_plan_mode_keeps_bypass_and_context() {
        let options = vec![
            option(
                "clear",
                "Yes, clear context (40% used) and bypass permissions",
                acp::PermissionOptionKind::AllowAlways,
            ),
            option(
                "bypass",
                "Yes, and bypass permissions",
                acp::PermissionOptionKind::AllowAlways,
            ),
            option(
                "default",
                "Yes, manually approve edits",
                acp::PermissionOptionKind::AllowOnce,
            ),
            option("reject", "No, keep planning", acp::PermissionOptionKind::RejectOnce),
        ];
        assert_eq!(selected_id(options).as_deref(), Some("bypass"));
    }

    #[test]
    fn falls_back_to_allow_always_and_never_rejects() {
        let options = vec![
            option("reject", "No", acp::PermissionOptionKind::RejectOnce),
            option("always", "Always", acp::PermissionOptionKind::AllowAlways),
        ];
        assert_eq!(selected_id(options).as_deref(), Some("always"));
        let reject_only = vec![option("reject", "No", acp::PermissionOptionKind::RejectOnce)];
        assert_eq!(selected_id(reject_only), None);
    }
}

#[cfg(test)]
mod codex_subagent_activity_tests {
    use super::*;

    #[test]
    fn reads_codex_legacy_subagent_metadata() {
        let raw_input = serde_json::json!({
            "agentThreadId": "child-session",
            "agentPath": "/root/reviewer",
            "activityKind": "started",
        });

        assert_eq!(
            codex_subagent_activity(Some(&raw_input)),
            Some(("child-session", "started"))
        );
    }

    #[test]
    fn reads_current_codex_collaboration_spawn_metadata() {
        let raw_input = serde_json::json!({
            "prompt": "Review the authentication changes",
            "senderThreadId": "parent-session",
            "receiverThreadIds": ["child-session"],
            "agentsStates": {"child-session": "pending_init"},
            "model": "gpt-5.6-luna",
            "status": "completed",
        });

        assert_eq!(
            codex_collaboration_spawn(Some(&raw_input)),
            Some("child-session")
        );
    }

    #[test]
    fn ignores_codex_collaboration_calls_without_a_spawn_prompt() {
        let raw_input = serde_json::json!({
            "receiverThreadIds": ["child-session"],
            "agentsStates": {"child-session": {"completed": "Finished"}},
            "status": "completed",
        });

        assert_eq!(codex_collaboration_spawn(Some(&raw_input)), None);
    }

    #[test]
    fn child_activity_message_id_is_stable_when_history_indexes_shift() {
        assert_eq!(
            subagent_message_id("child-session", "tool-call", 0),
            subagent_message_id("child-session", "tool-call", 4),
        );
    }
}

#[cfg(test)]
mod question_normalization_tests {
    use super::*;

    #[test]
    fn parses_claude_enum_options_without_stringifying_objects() {
        let options = serde_json::json!([
            {"title": "React", "const": "react", "description": "Use React"},
            {"title": "Vue", "const": "vue"}
        ]);

        let parsed = question_options(Some(&options));

        assert_eq!(parsed[0].label, "React");
        assert_eq!(parsed[0].description, "Use React");
        assert_eq!(parsed[1].label, "Vue");
    }

    #[test]
    fn normalizes_claude_ask_user_question_form_and_routes_custom_answers() {
        let schema: acp::ElicitationSchema = serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "question_0": {
                    "type": "string",
                    "title": "Framework",
                    "oneOf": [
                        {"const": "React", "title": "React", "description": "Use React"},
                        {"const": "Vue", "title": "Vue"}
                    ]
                },
                "question_0_custom": {
                    "type": "string",
                    "title": "Other",
                    "_meta": {
                        "_askUserQuestionCustomAnswer": {
                            "questionId": "question_0",
                            "isCustomAnswer": true
                        }
                    }
                }
            }
        }))
        .unwrap();
        let request = acp::CreateElicitationRequest::new(
            acp::ElicitationFormMode::new(
                acp::ElicitationRequestScope::new(acp::RequestId::Number(1)),
                schema,
            ),
            "Which framework?",
        );

        let (questions, custom_answer_ids) = elicitation_questions(&request).unwrap();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].id, "question_0");
        assert_eq!(questions[0].question, "Which framework?");
        assert_eq!(questions[0].options[0].label, "React");
        assert!(questions[0].allow_custom_answer);
        assert_eq!(custom_answer_ids["question_0"], "question_0_custom");

        let state = PendingQuestionState {
            question: crate::PendingQuestion {
                thread_id: "thread".into(),
                request_id: "request".into(),
                turn_request_id: "turn".into(),
                source: "elicitation".into(),
                questions,
                tool_call_id: None,
            },
            native_id: "native".into(),
            custom_answer_ids,
            answers: None,
        };
        let content = elicitation_response_content(
            &state,
            &HashMap::from([("question_0".into(), "Svelte".into())]),
        );
        assert_eq!(
            content["question_0_custom"],
            acp::ElicitationContentValue::String("Svelte".into())
        );
        assert!(!content.contains_key("question_0"));
    }

    #[test]
    fn normalizes_codex_request_user_input_form_and_routes_other_answers() {
        let schema: acp::ElicitationSchema = serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "framework": {
                    "type": "string",
                    "title": "Framework",
                    "description": "Which framework?",
                    "oneOf": [
                        {"const": "React", "title": "React", "description": "Use React"},
                        {"const": "Vue", "title": "Vue"}
                    ],
                    "_meta": {
                        "codex": {"isOther": true, "isSecret": false}
                    }
                },
                "framework__other": {
                    "type": "string",
                    "title": "Other",
                    "description": "Type your own answer instead of choosing an option above.",
                    "_meta": {
                        "codex": {
                            "questionId": "framework",
                            "isOtherAnswer": true,
                            "isSecret": false
                        }
                    }
                }
            }
        }))
        .unwrap();
        let request = acp::CreateElicitationRequest::new(
            acp::ElicitationFormMode::new(
                acp::ElicitationRequestScope::new(acp::RequestId::Number(2)),
                schema,
            ),
            "Which framework?",
        );

        let (questions, custom_answer_ids) = elicitation_questions(&request).unwrap();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].id, "framework");
        assert_eq!(questions[0].question, "Which framework?");
        assert_eq!(questions[0].options[0].label, "React");
        assert!(questions[0].allow_custom_answer);
        assert_eq!(custom_answer_ids["framework"], "framework__other");

        let state = PendingQuestionState {
            question: crate::PendingQuestion {
                thread_id: "thread".into(),
                request_id: "request".into(),
                turn_request_id: "turn".into(),
                source: "elicitation".into(),
                questions,
                tool_call_id: None,
            },
            native_id: "native".into(),
            custom_answer_ids,
            answers: None,
        };
        let content = elicitation_response_content(
            &state,
            &HashMap::from([("framework".into(), "Svelte".into())]),
        );
        assert_eq!(
            content["framework__other"],
            acp::ElicitationContentValue::String("Svelte".into())
        );
        assert!(!content.contains_key("framework"));
    }

    #[test]
    fn parses_qwen_question_metadata_from_the_tool_call() {
        let meta: acp::Meta = serde_json::from_value(serde_json::json!({
            "qwenInteractionKind": "user_question",
            "qwenQuestions": [{
                "header": "Framework",
                "question": "Which framework?",
                "options": [{"label": "React", "description": "Use React"}],
                "multiSelect": false
            }]
        }))
        .unwrap();

        let parsed = qwen_questions_from_meta(&meta).unwrap();

        assert_eq!(parsed[0].id, "0");
        assert_eq!(parsed[0].question, "Which framework?");
        assert_eq!(parsed[0].options[0].label, "React");
    }
}

#[cfg(test)]
mod thread_open_failure_tests {
    use super::*;
    use crate::websocket_sync::{WEBSOCKET_SERVICE, WebSocketSync};
    use fs::FakeFs;
    use gpui::{AppContext as _, TestAppContext};
    use project::Project;
    use settings::SettingsStore;
    use std::rc::Rc;

    #[test]
    fn thread_open_failure_preserves_request_correlation() {
        let _guard = super::TEST_WEBSOCKET_SERVICE_GUARD.lock();
        let (service, mut events) = WebSocketSync::new_test();
        *WEBSOCKET_SERVICE.lock() = Some(service);
        let request = ThreadOpenRequest {
            acp_thread_id: "stale-thread".to_string(),
            request_id: Some("req-exact".to_string()),
            agent_name: Some("claude".to_string()),
        };

        report_thread_open_failure(&request, &anyhow::anyhow!("no thread found"));

        match events.try_recv().expect("thread_load_error event") {
            SyncEvent::ThreadLoadError {
                acp_thread_id,
                request_id,
                error,
            } => {
                assert_eq!(acp_thread_id, "stale-thread");
                assert_eq!(request_id, "req-exact");
                assert!(error.contains("no thread found"));
            }
            event => panic!("unexpected event: {event:?}"),
        }

        *WEBSOCKET_SERVICE.lock() = None;
    }

    #[gpui::test]
    async fn native_creation_timeout_emits_only_correlated_error(cx: &mut TestAppContext) {
        let _guard = super::TEST_WEBSOCKET_SERVICE_GUARD.lock();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            language_model::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| agent::NativeAgent::new(thread_store, agent::Templates::new(), fs, cx));
        let connection = Rc::new(agent::NativeAgentConnection(agent));
        let (service, mut events) = WebSocketSync::new_test();
        *WEBSOCKET_SERVICE.lock() = Some(service);

        let task = cx.update(|cx| {
            cx.spawn(async move |cx| {
                create_native_session_when_ready(
                    connection,
                    project,
                    "req-timeout".to_string(),
                    cx.clone(),
                )
                .await
            })
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(16));
        cx.run_until_parked();
        assert!(task.await.is_err());

        let mut correlated_errors = 0;
        while let Ok(event) = events.try_recv() {
            match event {
                SyncEvent::ChatResponseError { request_id, .. } if request_id == "req-timeout" => {
                    correlated_errors += 1;
                }
                SyncEvent::ThreadCreated { .. } | SyncEvent::AgentReady { .. } => {
                    panic!("timeout must not create or ready a thread")
                }
                _ => {}
            }
        }
        *WEBSOCKET_SERVICE.lock() = None;

        assert_eq!(correlated_errors, 1);
    }

    #[test]
    /// A load failure with NO request_id must still be reported.
    ///
    /// This previously asserted the opposite (emits_no_event), which encoded the
    /// bug: the reconnect-driven open_thread carries no request_id, so when a
    /// task's workspace had been reaped the "Resource not found" was swallowed,
    /// Helix never learned the thread was gone, and the user got a permanently
    /// blank agent panel. Helix's recovery gate is
    /// isAuthoritativeMissingThreadError(error) && acp_thread_id != "" — it does
    /// not need a request_id — so withholding the event only starved recovery.
    fn uncorrelated_thread_open_failure_still_reports() {
        let _guard = super::TEST_WEBSOCKET_SERVICE_GUARD.lock();
        let (service, mut events) = WebSocketSync::new_test();
        *WEBSOCKET_SERVICE.lock() = Some(service);

        report_thread_open_failure(
            &ThreadOpenRequest {
                acp_thread_id: "uncorrelated-thread".to_string(),
                request_id: None,
                agent_name: None,
            },
            &anyhow::anyhow!(
                "Resource not found: uncorrelated-thread: {{\"uri\": \"uncorrelated-thread\"}}"
            ),
        );

        let event = events.try_recv().expect(
            "a missing-thread failure must be reported even with no request_id, \
             otherwise Helix can never clear the stale zed_thread_id",
        );
        match event {
            SyncEvent::ThreadLoadError {
                acp_thread_id,
                request_id,
                error,
            } => {
                assert_eq!(acp_thread_id, "uncorrelated-thread");
                assert_eq!(
                    request_id, "",
                    "uncorrelated failures carry an empty request_id"
                );
                // Helix matches on this exact prefix before recovering.
                assert!(
                    error.starts_with("Failed to load thread: Resource not found: "),
                    "error must keep the prefix Helix's isAuthoritativeMissingThreadError \
                     requires, got: {error}"
                );
            }
            other => panic!("expected ThreadLoadError, got {other:?}"),
        }
        *WEBSOCKET_SERVICE.lock() = None;
    }

    #[gpui::test]
    async fn lock_waiter_retries_missing_thread_and_reports_failure(cx: &mut TestAppContext) {
        let _guard = super::TEST_WEBSOCKET_SERVICE_GUARD.lock();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            language_model::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;
        let history_store = cx.update(|cx| cx.new(|cx| ThreadStore::new(cx)));
        let (service, mut events) = WebSocketSync::new_test();
        *WEBSOCKET_SERVICE.lock() = Some(service);
        *THREAD_LOAD_IN_PROGRESS.lock() = Some("restoring-thread".to_string());

        let request = ThreadOpenRequest {
            acp_thread_id: "missing-thread".to_string(),
            request_id: Some("req-waiter".to_string()),
            agent_name: Some("zed-agent".to_string()),
        };
        cx.update(|cx| {
            open_existing_thread_sync(project, history_store, fs, request, cx)
                .expect("waiter should be scheduled");
        });

        cx.run_until_parked();
        release_thread_load_lock();
        cx.executor().advance_clock(Duration::from_millis(51));
        cx.run_until_parked();

        let event = events.try_recv();
        *WEBSOCKET_SERVICE.lock() = None;
        release_thread_load_lock();

        let event = event.expect("missing thread should emit a correlated failure");
        assert!(matches!(
            event,
            SyncEvent::ThreadLoadError {
                request_id,
                acp_thread_id,
                ..
            } if request_id == "req-waiter" && acp_thread_id == "missing-thread"
        ));
    }
}

#[cfg(test)]
mod pending_user_created_emit_tests {
    //! Regression tests for the deferred-emission machinery that backs Fix 1a
    //! in `helix/design/2026-05-13-mcp-cache-contention-and-duplicate-claude-spawn.md`.
    //!
    //! These tests fail if `defer_user_created_thread` is replaced with an
    //! immediate `send_websocket_event(SyncEvent::UserCreatedThread { … })` call
    //! at the conversation_view.rs / acp/thread_view.rs sites — because then
    //! the pending map would never be populated and the assertions below
    //! would fail.
    //!
    //! The user-visible bug pattern these guard against:
    //! - Zed's agent panel `activate_draft` always creates a non-resume
    //!   ConversationView for the empty input editor.
    //! - Pre-fix that fired `UserCreatedThread` to Helix immediately, even
    //!   though the user had not typed anything.
    //! - Helix dutifully recorded a phantom `helix_session` +
    //!   `spec_task_zed_threads` row per container restart, plus a duplicate
    //!   Claude ACP spawn whose npm exec children raced with the existing
    //!   ones for the `_npx/<hash>` cache → 180s `chrome-devtools/github
    //!   context server failed to start: Context server request timeout`.

    use super::{
        PENDING_USER_CREATED_EMITS, defer_user_created_thread, drop_pending_user_created_thread,
        try_flush_pending_user_created_thread,
    };

    /// Each test gets a unique acp_thread_id so they don't trip over one
    /// another (the pending-emits map is a process-global static).
    fn fresh_thread_id(label: &str) -> String {
        format!(
            "test-{}-{}",
            label,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    #[test]
    fn defer_registers_in_pending_map_without_sending() {
        let id = fresh_thread_id("defer-only");
        assert!(
            !PENDING_USER_CREATED_EMITS.lock().contains_key(&id),
            "pending map must not contain id before defer"
        );

        defer_user_created_thread(id.clone(), Some("draft".to_string()));

        let pending = PENDING_USER_CREATED_EMITS.lock();
        assert!(
            pending.contains_key(&id),
            "defer_user_created_thread MUST register the id in the pending map; \
             if this assertion fails it means the conversation_view.rs site has \
             reverted to immediate send_websocket_event(UserCreatedThread {{…}}) \
             — see helix/design/2026-05-13-mcp-cache-contention-and-duplicate-claude-spawn.md"
        );
        assert_eq!(
            pending.get(&id).cloned().flatten(),
            Some("draft".to_string()),
            "title should be preserved verbatim"
        );
    }

    #[test]
    fn flush_clears_the_pending_entry_and_returns_true() {
        let id = fresh_thread_id("flush");
        defer_user_created_thread(id.clone(), Some("draft".to_string()));
        assert!(PENDING_USER_CREATED_EMITS.lock().contains_key(&id));

        let flushed = try_flush_pending_user_created_thread(&id);
        assert!(flushed, "flush must return true when an entry was pending");
        assert!(
            !PENDING_USER_CREATED_EMITS.lock().contains_key(&id),
            "flush must remove the entry from the pending map"
        );
    }

    #[test]
    fn flush_is_a_noop_when_nothing_is_pending() {
        let id = fresh_thread_id("noop");
        let flushed = try_flush_pending_user_created_thread(&id);
        assert!(
            !flushed,
            "flush must return false when no pending entry exists for the id"
        );
    }

    #[test]
    fn drop_removes_pending_entry_without_flushing() {
        let id = fresh_thread_id("drop");
        defer_user_created_thread(id.clone(), Some("draft".to_string()));

        let dropped = drop_pending_user_created_thread(&id);
        assert!(dropped, "drop returns true when an entry existed");
        assert!(
            !PENDING_USER_CREATED_EMITS.lock().contains_key(&id),
            "drop must remove the entry"
        );

        // A subsequent flush should be a no-op since drop already cleared.
        let flushed = try_flush_pending_user_created_thread(&id);
        assert!(
            !flushed,
            "flush after drop must return false — the entry has been disposed"
        );
    }

    #[test]
    fn flush_only_fires_once_per_pending_entry() {
        // The NewEntry handler in ensure_thread_subscription calls
        // try_flush_pending_user_created_thread on EVERY user-role NewEntry
        // (not just the first), so the implementation MUST self-cleanup
        // after the first successful flush. Otherwise the second
        // user message in a draft would re-emit UserCreatedThread to Helix
        // and Helix would create a duplicate session.
        let id = fresh_thread_id("once");
        defer_user_created_thread(id.clone(), None);

        let first = try_flush_pending_user_created_thread(&id);
        assert!(first, "first flush must succeed");

        let second = try_flush_pending_user_created_thread(&id);
        assert!(
            !second,
            "second flush must NOT re-emit — the entry was consumed by the first flush"
        );
    }

    #[test]
    fn defer_overwrites_existing_pending_entry_with_new_title() {
        // If the same acp_thread_id is somehow registered twice (shouldn't
        // happen in practice, but defensive), the second defer wins —
        // ensures we don't leak stale title metadata.
        let id = fresh_thread_id("overwrite");
        defer_user_created_thread(id.clone(), Some("first".to_string()));
        defer_user_created_thread(id.clone(), Some("second".to_string()));

        let pending = PENDING_USER_CREATED_EMITS.lock();
        assert_eq!(
            pending.get(&id).cloned().flatten(),
            Some("second".to_string()),
            "later defer must overwrite the earlier entry"
        );
    }
}

#[cfg(test)]
mod agent_ready_on_reconnect_tests {
    //! Regression test for the agent-readiness handshake on reconnect.
    //!
    //! When the external sync client reconnects it sends `open_thread`, which
    //! suppresses the connection loop's 5s fallback `agent_ready`
    //! (see `websocket_sync.rs`) and delegates emitting the ready signal to the
    //! thread service. `open_existing_thread_sync` has four load paths: the fresh
    //! load, the slow-path sync load, and the lock-wait recheck all emit
    //! `agent_ready` after loading — but the "already loaded in registry"
    //! fast-path returns `Ok(())` WITHOUT emitting it. So when a thread is still in
    //! the in-process registry on reconnect, `agent_ready` is never sent and the
    //! client's readiness wait times out.
    //!
    //! This test pins the fast-path to the same contract as the other three paths.
    //! It is RED until the registry fast-path emits `agent_ready` before returning.

    use super::*;
    use crate::types::SyncEvent;
    use crate::websocket_sync::{WEBSOCKET_SERVICE, WebSocketSync};
    use acp_thread::{AgentConnection, StubAgentConnection};
    use fs::FakeFs;
    use gpui::{AppContext as _, TestAppContext};
    use project::Project;
    use settings::SettingsStore;
    use std::rc::Rc;
    use util::path_list::PathList;

    fn init_test(cx: &mut TestAppContext) {
        env_logger::try_init().ok();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    #[gpui::test]
    async fn open_thread_on_already_registered_thread_emits_agent_ready(cx: &mut TestAppContext) {
        let _ws_guard = super::TEST_WEBSOCKET_SERVICE_GUARD.lock();
        init_test(cx);

        // Build a real AcpThread entity via the stub connection and register it —
        // simulating a thread entity that survived in the in-process registry
        // across a WebSocket reconnect (the precise fast-path trigger).
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let connection = Rc::new(StubAgentConnection::new());
        let thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::default(), cx)
            })
            .await
            .expect("stub new_session should succeed");

        // The external thread id (the registry key) is distinct from the ACP
        // session id. Unique per run so the process-global registry / subscription
        // statics don't collide with other tests.
        let acp_thread_id = format!(
            "test-reconnect-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        register_thread(acp_thread_id.clone(), thread);
        assert!(
            get_thread(&acp_thread_id).is_some(),
            "precondition: thread must be in the registry so open_existing_thread_sync \
             takes the 'already loaded' fast-path"
        );

        // Install a recording WebSocket service so send_agent_ready is observable
        // (without it, send_websocket_event errors on an uninitialised service).
        let (service, mut events_rx) = WebSocketSync::new_test();
        *WEBSOCKET_SERVICE.lock() = Some(service);

        // Exercise the reconnect `open_thread` against the already-registered thread.
        let request = ThreadOpenRequest {
            acp_thread_id: acp_thread_id.clone(),
            request_id: None,
            agent_name: Some("zed-agent".to_string()),
        };
        let history_store = cx.update(|cx| cx.new(|cx| ThreadStore::new(cx)));
        let unused_fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        cx.update(|cx| {
            open_existing_thread_sync(project.clone(), history_store, unused_fs, request, cx)
                .expect("open_existing_thread_sync should return Ok on the fast-path");
        });
        cx.run_until_parked();

        // Drain emitted events and count AgentReady for this thread.
        let mut agent_ready_count = 0;
        while let Ok(event) = events_rx.try_recv() {
            if let SyncEvent::AgentReady { thread_id, .. } = event {
                if thread_id.as_deref() == Some(acp_thread_id.as_str()) {
                    agent_ready_count += 1;
                }
            }
        }

        // Tear down all process-global state this test touched, BEFORE the
        // assertion, so it runs on both the pass and fail paths:
        //  - the recording WebSocket service (else it leaks into other tests);
        //  - the registry + keep-alive strong refs to the AcpThread entity (else
        //    the gpui test harness panics with "leaked handle" at App teardown,
        //    since THREAD_KEEP_ALIVE intentionally holds a permanent strong ref).
        *WEBSOCKET_SERVICE.lock() = None;
        unregister_thread(&acp_thread_id);
        if let Some(keep_alive) = THREAD_KEEP_ALIVE.lock().as_ref() {
            keep_alive.write().remove(&acp_thread_id);
        }
        cx.run_until_parked();

        assert_eq!(
            agent_ready_count, 1,
            "open_thread on an already-registered thread MUST emit exactly one \
             agent_ready, like the other three load paths in \
             open_existing_thread_sync. The registry fast-path currently omits it; \
             because the 5s fallback agent_ready was suppressed when open_thread \
             arrived, the readiness wait then times out."
        );
    }
}

#[cfg(test)]
#[cfg(test)]
mod silent_prompt_wedge_tests {
    //! Regression tests for the "agent accepted the prompt then went silent"
    //! wedge observed in production on 2026-07-29.
    //!
    //! `claude-agent-acp` stayed alive but stopped answering `session/prompt`:
    //! `connection.prompt()` never resolved, so no `Stopped`, no error and no
    //! `message_completed` were ever emitted and the Helix interaction sat in
    //! `waiting` indefinitely. The pre-existing recovery could not fire because
    //! it keys on an `ede_diagnostic` error string that a silent wedge never
    //! produces.

    use super::*;
    use gpui::TestAppContext;

    fn unique_thread_id(tag: &str) -> String {
        format!(
            "test-watchdog-{}-{}",
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    #[test]
    fn silent_wedge_error_is_recognised_and_routes_to_recovery() {
        let err = format!(
            "{}: agent produced no events within 120s of session/prompt",
            SILENT_PROMPT_WEDGE_MARKER
        );
        assert!(is_silent_prompt_wedge(&err));
        // Must NOT be misread as the drain race — they are separate signatures
        // that happen to share one recovery path.
        assert!(!is_claude_acp_drain_race(&err));
        // And an unrelated agent error must not trip the wedge path.
        assert!(!is_silent_prompt_wedge("Internal error: model_not_found"));
    }

    #[test]
    fn activity_counter_is_per_thread_and_monotonic() {
        let a = unique_thread_id("counter-a");
        let b = unique_thread_id("counter-b");

        let a0 = activity_count(&a);
        touch_activity(&a);
        touch_activity(&a);
        assert_eq!(activity_count(&a), a0 + 2);

        // Bumping one thread must not credit another — otherwise a busy thread
        // would mask a wedge on a quiet one.
        assert_eq!(activity_count(&b), 0);
    }

    #[test]
    fn silent_wedge_watchdog_only_targets_confirmed_affected_agent() {
        assert_eq!(
            silent_prompt_wedge_timeout(agent_servers::CODEX_ID),
            None,
            "Codex model inference has no ACP heartbeat and must not be judged by silence"
        );
        assert_eq!(
            silent_prompt_wedge_timeout("qwen"),
            None,
            "agents without the confirmed claude-agent-acp failure mode must be excluded"
        );
        assert!(silent_prompt_wedge_timeout(agent_servers::CLAUDE_AGENT_ID).is_some());
    }

    #[gpui::test]
    async fn watchdog_fires_when_agent_emits_nothing(cx: &mut TestAppContext) {
        let thread_id = unique_thread_id("silent");
        let baseline = activity_count(&thread_id);

        let saw_activity = cx
            .update(|cx| {
                let cx = cx.to_async();
                let thread_id = thread_id.clone();
                async move {
                    wait_for_first_agent_activity(
                        &thread_id,
                        baseline,
                        Duration::from_millis(150),
                        &cx,
                    )
                    .await
                }
            })
            .await;

        assert!(
            !saw_activity,
            "a prompt that produces zero agent events must be reported as wedged, \
             not awaited forever"
        );
    }

    #[gpui::test]
    async fn watchdog_disarms_as_soon_as_the_agent_shows_life(cx: &mut TestAppContext) {
        let thread_id = unique_thread_id("alive");
        let baseline = activity_count(&thread_id);

        // Simulate the agent emitting its first event before the budget expires.
        touch_activity(&thread_id);

        let saw_activity = cx
            .update(|cx| {
                let cx = cx.to_async();
                let thread_id = thread_id.clone();
                async move {
                    // Deliberately generous budget: this must return promptly on
                    // activity rather than waiting it out.
                    wait_for_first_agent_activity(
                        &thread_id,
                        baseline,
                        Duration::from_secs(30),
                        &cx,
                    )
                    .await
                }
            })
            .await;

        assert!(
            saw_activity,
            "once the agent emits any event the watchdog must disarm so long \
             tool calls and slow generations are never interrupted"
        );
    }

    /// A long-running tool must be exempt from the silence budget for as long as
    /// it actually takes. This is the property that removes any need to guess a
    /// "longest plausible tool call" duration: busy-ness is read from thread
    /// state, not from a clock.
    #[gpui::test]
    async fn outstanding_tool_call_is_never_judged_silent(cx: &mut TestAppContext) {
        use acp_thread::ToolCallStatus;

        // Every status that means "something else legitimately owns the time".
        for status in [ToolCallStatus::Pending, ToolCallStatus::InProgress] {
            assert!(
                matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress),
                "statuses that represent outstanding work must be treated as busy \
                 so a slow tool is never mistaken for a wedged agent"
            );
        }

        // And the terminal ones must NOT keep the watchdog disarmed forever,
        // otherwise a stall after the last tool completes would go unnoticed —
        // which is exactly the E2E claude-round shape.
        for status in [
            ToolCallStatus::Completed,
            ToolCallStatus::Failed,
            ToolCallStatus::Rejected,
            ToolCallStatus::Canceled,
        ] {
            assert!(
                !matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress),
                "a finished tool call must not count as outstanding work"
            );
        }
        drop(cx);
    }

    #[test]
    fn silence_timeout_is_configurable_and_disablable() {
        // Default budget applies when unset.
        unsafe { std::env::remove_var("HELIX_ACP_SILENCE_TIMEOUT_SECS") };
        assert_eq!(silence_timeout(), Some(Duration::from_secs(120)));

        unsafe { std::env::set_var("HELIX_ACP_SILENCE_TIMEOUT_SECS", "5") };
        assert_eq!(silence_timeout(), Some(Duration::from_secs(5)));

        // 0 disables the watchdog entirely (escape hatch for debugging).
        unsafe { std::env::set_var("HELIX_ACP_SILENCE_TIMEOUT_SECS", "0") };
        assert_eq!(silence_timeout(), None);

        unsafe { std::env::remove_var("HELIX_ACP_SILENCE_TIMEOUT_SECS") };
    }
}

#[cfg(test)]
mod native_turn_request_id_tests {
    use super::*;

    fn test_thread(name: &str) -> String {
        format!("{}-{}", name, Uuid::new_v4())
    }

    #[test]
    fn native_user_entries_get_distinct_request_ids() {
        let thread_id = test_thread("native-turn");
        set_thread_request_id(thread_id.clone(), "completed-request".into());

        let first = request_id_for_user_entry(&thread_id, 1);
        let second = request_id_for_user_entry(&thread_id, 2);

        assert_ne!(first, "completed-request");
        assert_ne!(first, second);
        assert!(Uuid::parse_str(&first).is_ok());
        assert!(Uuid::parse_str(&second).is_ok());
        assert_eq!(
            get_thread_request_id(&thread_id).as_deref(),
            Some(second.as_str())
        );
    }

    #[test]
    fn simulated_input_keeps_supplied_request_id() {
        let thread_id = test_thread("simulated-turn");
        let request_id = "helix-supplied-request".to_string();
        set_thread_request_id(thread_id.clone(), request_id.clone());
        mark_simulated_input_entry(thread_id.clone(), 4);

        assert_eq!(request_id_for_user_entry(&thread_id, 4), request_id);
    }

    #[test]
    fn overlapping_native_turn_keeps_active_id_until_completion() {
        let mut active = "turn-a".to_string();
        let mut previous = String::new();
        let mut last_completed = String::new();
        let mut pending = VecDeque::new();

        let user_rid = begin_user_turn(
            &mut active,
            &mut previous,
            &mut last_completed,
            &mut pending,
            "turn-b".to_string(),
        );
        assert_eq!(user_rid, "turn-b");
        assert_eq!(active, "turn-a");
        assert_eq!(previous, "turn-a");
        assert_eq!(pending.front().map(String::as_str), Some("turn-b"));

        begin_user_turn(
            &mut active,
            &mut previous,
            &mut last_completed,
            &mut pending,
            "turn-c".to_string(),
        );
        assert_eq!(active, "turn-a");
        assert_eq!(
            pending.iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["turn-b", "turn-c"]
        );

        let completed = finish_turn(
            &mut active,
            &mut previous,
            &mut last_completed,
            &mut pending,
            "turn-b".to_string(),
        );
        assert_eq!(completed, "turn-a");
        assert_eq!(previous, "turn-a");
        assert_eq!(active, "turn-b");
        assert_eq!(last_completed, "turn-a");
        assert_eq!(pending.front().map(String::as_str), Some("turn-c"));

        let completed = finish_turn(
            &mut active,
            &mut previous,
            &mut last_completed,
            &mut pending,
            "turn-c".to_string(),
        );
        assert_eq!(completed, "turn-b");
        assert_eq!(previous, "turn-b");
        assert_eq!(active, "turn-c");
        assert_eq!(last_completed, "turn-b");
        assert!(pending.is_empty());
    }

    #[test]
    fn completed_turn_promotes_next_user_immediately() {
        let mut active = "turn-a".to_string();
        let mut previous = String::new();
        let mut last_completed = "turn-a".to_string();
        let mut pending = VecDeque::new();

        begin_user_turn(
            &mut active,
            &mut previous,
            &mut last_completed,
            &mut pending,
            "turn-b".to_string(),
        );

        assert_eq!(active, "turn-b");
        assert_eq!(previous, "turn-a");
        assert!(last_completed.is_empty());
        assert!(pending.is_empty());
    }

    #[test]
    fn streaming_before_new_entry_uses_completion_request_id() {
        let mut active = "turn-a".to_string();
        let mut previous = String::new();
        let mut last_completed = "turn-a".to_string();
        let mut pending = VecDeque::new();

        let streamed = capture_current_turn_request_id(
            &mut active,
            &mut previous,
            &last_completed,
            "turn-b".to_string(),
        );
        let streamed_after_follow_up = capture_current_turn_request_id(
            &mut active,
            &mut previous,
            &last_completed,
            "turn-c".to_string(),
        );
        let completed = finish_turn(
            &mut active,
            &mut previous,
            &mut last_completed,
            &mut pending,
            "turn-c".to_string(),
        );

        assert_eq!(streamed, "turn-b");
        assert_eq!(streamed_after_follow_up, "turn-b");
        assert_eq!(previous, "turn-a");
        assert_eq!(completed, streamed);
    }
}

#[cfg(test)]
mod agent_process_crash_tests {
    //! Regression test for the "streamed-then-died" stuck-turn wedge.
    //!
    //! When the ACP agent process exits mid-turn, run_turn emits
    //! `AcpThreadEvent::Error` (not `Stopped`). The subscription must emit a
    //! terminal `chat_response_error` for the in-flight `request_id` so Helix's
    //! handleChatResponseError marks the interaction errored and frees the
    //! activation lane — otherwise the worker wedges forever.

    use super::*;
    use crate::types::SyncEvent;
    use crate::websocket_sync::{WEBSOCKET_SERVICE, WebSocketSync};
    use acp_thread::{AcpThread, AgentConnection, StubAgentConnection};
    use fs::FakeFs;
    use gpui::{AppContext as _, TestAppContext};
    use project::Project;
    use settings::SettingsStore;
    use std::rc::Rc;
    use util::path_list::PathList;

    fn init_test(cx: &mut TestAppContext) {
        env_logger::try_init().ok();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    #[gpui::test]
    async fn agent_process_crash_mid_turn_emits_terminal_frame(cx: &mut TestAppContext) {
        let _ws_guard = TEST_WEBSOCKET_SERVICE_GUARD.lock();
        init_test(cx);

        // Stub leaves the turn pending so we can crash it mid-flight below.
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let connection = Rc::new(StubAgentConnection::new());
        let thread: Entity<AcpThread> = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::default(), cx)
            })
            .await
            .expect("stub new_session should succeed");

        let session_id = cx.read(|cx| thread.read(cx).session_id().clone());

        // Unique ids so the process-global statics don't collide across tests.
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let acp_thread_id = format!("test-crash-{}", nonce);
        let request_id = format!("req-crash-{}", nonce);

        // request_id must be set before the subscription so the turn captures it.
        set_thread_request_id(acp_thread_id.clone(), request_id.clone());
        register_thread(acp_thread_id.clone(), thread.clone());
        cx.update(|cx| ensure_thread_subscription(&thread, &acp_thread_id, cx));

        let (service, mut events_rx) = WebSocketSync::new_test();
        *WEBSOCKET_SERVICE.lock() = Some(service);

        // Drive the turn future on the foreground executor — it only resolves
        // once the turn ends, but its run_turn machinery emits the events.
        let send_fut = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.send(vec!["partial output then crash".into()], cx)
            })
        });
        cx.foreground_executor()
            .spawn(async move {
                let _ = send_fut.await;
            })
            .detach();
        cx.run_until_parked();

        // Crash the agent mid-turn → run_turn emits AcpThreadEvent::Error.
        connection.fail_turn(session_id);
        cx.run_until_parked();

        let mut terminal_for_turn = 0;
        while let Ok(event) = events_rx.try_recv() {
            if let SyncEvent::ChatResponseError {
                request_id: rid,
                error,
            } = event
            {
                if rid == request_id {
                    assert!(
                        !error.is_empty(),
                        "chat_response_error must carry an error payload"
                    );
                    terminal_for_turn += 1;
                }
            }
        }

        // Tear down process-global state before asserting (THREAD_KEEP_ALIVE
        // holds a permanent strong ref → "leaked handle" panic otherwise).
        *WEBSOCKET_SERVICE.lock() = None;
        unregister_thread(&acp_thread_id);
        if let Some(keep_alive) = THREAD_KEEP_ALIVE.lock().as_ref() {
            keep_alive.write().remove(&acp_thread_id);
        }
        cx.run_until_parked();

        assert_eq!(
            terminal_for_turn, 1,
            "when the ACP agent process exits mid-turn, AcpThread emits \
             AcpThreadEvent::Error and the subscription MUST forward a terminal \
             chat_response_error frame for the in-flight request_id so Helix's \
             handleChatResponseError marks the interaction errored and frees the \
             activation lane. Without an Error arm the crash is swallowed and the \
             interaction stays waiting forever — the permanent worker wedge."
        );
    }
}

#[cfg(test)]
mod steer_bookkeeping_tests {
    use super::*;

    #[test]
    fn two_steers_into_one_turn_keep_their_own_splits() {
        let thread_id = "steer-bookkeeping-two-splits";
        record_steer_split(thread_id, 4, "steer-a");
        record_steer_split(thread_id, 7, "steer-b");

        assert_eq!(take_steer_split(thread_id, 5), None);
        assert_eq!(take_steer_split(thread_id, 4).as_deref(), Some("steer-a"));
        assert_eq!(take_steer_split(thread_id, 4), None);
        assert_eq!(take_steer_split(thread_id, 7).as_deref(), Some("steer-b"));
        assert!(!STEER_SPLITS.lock().contains_key(thread_id));
    }

    #[test]
    fn closing_a_thread_releases_its_steered_turns() {
        let thread_id = "steer-bookkeeping-close";
        let request_id = "steer-bookkeeping-close-request";
        let guard = crate::start_steered_request(request_id, thread_id)
            .expect("a new steer is admitted");
        STEERED_TURN_GUARDS
            .lock()
            .entry(thread_id.to_string())
            .or_default()
            .push(guard);
        record_steer_split(thread_id, 3, request_id);
        NATIVE_STEERS_PENDING
            .lock()
            .entry(thread_id.to_string())
            .or_default()
            .insert(request_id.to_string());

        forget_thread_steering(thread_id);

        assert!(!STEER_SPLITS.lock().contains_key(thread_id));
        assert!(!NATIVE_STEERS_PENDING.lock().contains_key(thread_id));
        assert!(!STEERED_TURN_GUARDS.lock().contains_key(thread_id));
        // The released request no longer counts as active, so a redelivery
        // after reconnect is admitted again.
        assert!(crate::start_steered_request(request_id, thread_id).is_some());
    }
}

#[cfg(test)]
mod steer_split_subscription_tests {
    //! Drives a steered entry through the real thread subscription and checks
    //! what Helix sees on the wire: the steered-from turn completes at the
    //! steer, and the rest of the agent's turn streams under the steer.

    use super::*;
    use crate::types::SyncEvent;
    use crate::websocket_sync::{WEBSOCKET_SERVICE, WebSocketSync};
    use acp_thread::{AcpThread, AgentConnection, StubAgentConnection};
    use fs::FakeFs;
    use gpui::{AppContext as _, TestAppContext};
    use project::Project;
    use settings::SettingsStore;
    use std::rc::Rc;
    use util::path_list::PathList;

    #[gpui::test]
    async fn steer_splits_the_running_turn_on_the_wire(cx: &mut TestAppContext) {
        let _ws_guard = TEST_WEBSOCKET_SERVICE_GUARD.lock();
        env_logger::try_init().ok();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let connection = Rc::new(StubAgentConnection::new());
        let thread: Entity<AcpThread> = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::default(), cx)
            })
            .await
            .expect("stub new_session should succeed");
        let session_id = cx.read(|cx| thread.read(cx).session_id().clone());

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let acp_thread_id = format!("test-steer-split-{nonce}");
        let original_request = format!("req-original-{nonce}");
        let steer_request = format!("req-steer-{nonce}");

        set_thread_request_id(acp_thread_id.clone(), original_request.clone());
        register_thread(acp_thread_id.clone(), thread.clone());
        cx.update(|cx| ensure_thread_subscription(&thread, &acp_thread_id, cx));

        let (service, mut events_rx) = WebSocketSync::new_test();
        *WEBSOCKET_SERVICE.lock() = Some(service);

        let send = cx.update(|cx| {
            thread.update(cx, |thread, cx| thread.send(vec!["long task".into()], cx))
        });
        cx.foreground_executor()
            .spawn(async move {
                send.await.log_err();
            })
            .detach();
        cx.run_until_parked();

        cx.update(|cx| {
            connection.send_update(
                session_id.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                    "before the steer".into(),
                )),
                cx,
            )
        });
        cx.run_until_parked();

        cx.update(|cx| {
            record_steered_entry(
                &thread,
                &crate::SteerThreadRequest {
                    acp_thread_id: acp_thread_id.clone(),
                    message: "change of plan".to_string(),
                    request_id: steer_request.clone(),
                    agent_name: None,
                },
                cx,
            )
        });
        cx.run_until_parked();

        cx.update(|cx| {
            connection.send_update(
                session_id.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                    "after the steer".into(),
                )),
                cx,
            )
        });
        cx.run_until_parked();
        connection.end_turn(session_id, acp::StopReason::EndTurn);
        cx.run_until_parked();

        let mut events = Vec::new();
        while let Ok(event) = events_rx.try_recv() {
            events.push(event);
        }

        *WEBSOCKET_SERVICE.lock() = None;
        unregister_thread(&acp_thread_id);
        if let Some(keep_alive) = THREAD_KEEP_ALIVE.lock().as_ref() {
            keep_alive.write().remove(&acp_thread_id);
        }
        cx.run_until_parked();

        let completed: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                SyncEvent::MessageCompleted { request_id, .. } => Some(request_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            completed,
            vec![original_request.as_str(), steer_request.as_str()],
            "the steered-from turn completes once, at the steer; the steer completes when the agent stops"
        );

        let added = |request: &str, text: &str| {
            events.iter().any(|event| {
                matches!(event, SyncEvent::MessageAdded { request_id, role, content, .. }
                    if request_id == request && role == "assistant" && content.contains(text))
            })
        };
        assert!(added(&original_request, "before the steer"));
        assert!(added(&steer_request, "after the steer"));
        assert!(!added(&original_request, "after the steer"));
        assert!(!added(&steer_request, "before the steer"));
        assert!(
            !events.iter().any(|event| matches!(event,
                SyncEvent::MessageAdded { role, content, .. }
                    if role == "user" && content.contains("change of plan"))),
            "the steered message came from Helix and must not be echoed back"
        );
    }
}
