//! Akagi without a window: everything the application does except draw.
//!
//! A desktop shell (`desktop/`) starts this process, shows the game in a
//! Chromium view of its own, and tells this side where that view's DevTools
//! endpoint is. From there the core is the application: it captures the game
//! over CDP, tracks it, asks the bot, plays the answer, and keeps the monitor
//! snapshot the shell's interface draws.
//!
//! A platform without a web client (HoloMahjong) is captured instead through
//! the account's local `CONNECT` proxy, which the shell asks for with
//! `open_proxy`; an external redirector sends the native client's traffic to
//! it. That platform is observed only: nothing is played.
//!
//! # Protocol
//!
//! JSON lines, one message a line. The shell writes requests to the core's
//! stdin, the core answers on its stdout, and nothing else is ever written
//! there — logs go to the session's files and to stderr.
//!
//! ```text
//! shell → core   {"id": 7, "method": "get_monitor", "params": {}}
//! core → shell   {"id": 7, "result": {…}}        or   {"id": 7, "error": "…"}
//! core → shell   {"event": "monitor-updated", "payload": {…}}
//! ```
//!
//! | Method                 | Params                   | Result            |
//! |------------------------|--------------------------|-------------------|
//! | `get_monitor`          | —                        | `MonitorSnapshot` |
//! | `get_hand_events`      | `{round}`                | `[MonitorEvent]`  |
//! | `get_history`          | —                        | `[GameRecord]`    |
//! | `set_monitor_trail`    | `{enabled}`              | `MonitorConfig`   |
//! | `set_monitor_lean`     | `{enabled}`              | `MonitorConfig`   |
//! | `set_monitor_confirm`  | `{enabled}`              | `MonitorConfig`   |
//! | `set_monitor_auto_win` | `{enabled}`              | `MonitorConfig`   |
//! | `set_monitor_continue` | `{enabled}`              | `MonitorConfig`   |
//! | `set_user_pointer`     | `{window, active, x?, y?}` | `bool`            |
//! | `set_monitor_autoplay` | `{enabled}`              | `null`            |
//! | `open_game`            | `{port, target}`         | `null`            |
//! | `open_proxy`           | —                        | `{listen}`        |
//!
//! `open_game` is for web platforms: capture moves to the shell's new game
//! view. `open_proxy` is for HoloMahjong only: it checks that `[capture]
//! listen` is a loopback address with a fixed port, binds it and starts
//! capture there, and answers the address it listens on
//! (`{"listen": "127.0.0.1:<port>"}`). A port it cannot bind is an error, as
//! well as an `error` capture status and notice; while it runs the status is
//! `running { descriptor: "proxy 127.0.0.1:<port>" }`. Either request stops
//! whatever capture ran before.
//!
//! | Event             | Payload                                              |
//! |-------------------|------------------------------------------------------|
//! | `ready`           | `{brand, platform, monitor, version}` — the first line written |
//! | `monitor-updated` | `MonitorSnapshot`                                    |
//! | `pointer`         | `{x, y, down}` — autoplay's pointer, while the trail is on |
//! | `shutdown-complete` | `{ok, error}` — terminal, flushed only after owned service cleanup |
//!
//! `MonitorSnapshot.forecast` is the optional pointer prediction's own status:
//! `{owner, state, ...}`. `state` is disabled, unsupported, waiting, running,
//! ready or unavailable. Running/ready carry `{context, through, position}`;
//! unsupported/unavailable carry `reason`. Private session references never
//! enter this DTO. This field changes neither decision source nor primary
//! health. It uses the existing snapshot revision and `monitor-updated` stream;
//! `set_monitor_lean` remains the single setting for this feature.
//!
//! # Lifetime
//!
//! The core lives as long as its stdin is open. The shell holds the other end
//! and never has to remember to stop anything: when it goes, for whatever
//! reason, the core stops capture, flushes `shutdown-complete`, and exits. A
//! core owns no model process: an engine is shared by every account and run
//! by the launcher's engine host (`engine::host`).

use crate::capture::cdp::EmbeddedPage;
use crate::capture::embedded::{self, EmbeddedGame};
use crate::capture::proxy;
use crate::capture::supervisor::{self, Source};
use crate::config::{self, AppConfig, MonitorConfig, Platform};
use crate::monitor::MonitorSnapshot;
use crate::state::AppState;
use crate::{autoplay, bot, event_bus, game_state, history, logger, monitor, schema, util};
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::{error, info, warn};

#[derive(Parser, Debug)]
#[command(
    name = "akagi-core",
    about = "Washizu's core, for a desktop shell to run"
)]
struct Cli {
    /// The folder everything is kept in: `config.toml`, and the bots, logs and
    /// history beside it. Created if it does not exist.
    #[arg(long)]
    home: PathBuf,
    /// The installed engine packages, `<data>/engines`. Without it no bot
    /// name selects an engine.
    #[arg(long, requires = "account")]
    engines: Option<PathBuf>,
    /// The account this core serves, as the launcher identifies it. An engine
    /// may key its own per-account policy by it.
    #[arg(long, requires = "engines")]
    account: Option<String>,
}

/// One request from the shell.
#[derive(Debug, Deserialize)]
struct Request {
    id: u64,
    method: String,
    #[serde(default)]
    params: Value,
}

/// What the shell needs before it can open its window.
#[derive(Debug, Serialize)]
struct Ready {
    /// The name the window goes by.
    brand: String,
    platform: Platform,
    monitor: MonitorConfig,
    version: &'static str,
}

/// Whether the shell is drawing autoplay's pointer: its marks go out only then.
static TRAIL: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Deserialize)]
struct UserPointer {
    window: String,
    active: bool,
    /// Where the user's mouse rests on the game view, in the game page's CSS
    /// pixels, when it comes to rest there.
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct Hand {
    round: u64,
}

#[derive(Debug, Deserialize)]
struct Enabled {
    enabled: bool,
}

/// Where the shell's game view can be reached.
#[derive(Debug, Deserialize)]
struct Game {
    /// The local port the shell's Chromium serves DevTools on.
    port: u16,
    /// The game view's target id there; the shell's own pages share the port.
    target: String,
}

/// How long capture is given to let go of a page before a new one is opened.
const CAPTURE_STOP: Duration = Duration::from_secs(6);
/// How long capture is given to stop once the shell has gone.
const LAST_WORDS: Duration = Duration::from_secs(2);

/// Run the core until the shell closes its stdin. Returns only on a failure to
/// start; a normal end leaves through `std::process::exit`.
pub fn run() -> anyhow::Result<()> {
    let args = Cli::parse();
    let home = std::path::absolute(&args.home)?;
    std::fs::create_dir_all(&home)?;
    util::set_home(home.clone());

    let config_path = home.join("config.toml");
    let cfg = config::load_config(&config_path);
    let targets = [logger::LogTarget::new("bot", "akagi::bot")];
    let session = Arc::new(logger::init(
        &util::resolve_dir(&cfg.logging.dir),
        &cfg.logging.level,
        &cfg.logging.all_level,
        &targets,
    )?);
    info!("Config loaded: {cfg:?}");
    info!("Log session at {}", session.dir().display());

    let engines = match (args.engines, args.account) {
        (Some(root), Some(account)) => Some(crate::engine::Context {
            packages: crate::engine::Packages::new(std::path::absolute(root)?),
            account,
        }),
        _ => None,
    };
    if let Some(engines) = &engines {
        info!(
            "Engine packages at {}; account {}",
            engines.packages.root().display(),
            engines.account
        );
    }

    let history_root = util::resolve_dir(Path::new("./history"));
    let history_store = Arc::new(history::HistoryStore::new(history_root.clone())?);
    info!("History store at {}", history_root.display());

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(cfg, config_path, session, history_store, engines));
    Ok(())
}

async fn serve(
    cfg: AppConfig,
    config_path: PathBuf,
    session: Arc<logger::Session>,
    history_store: Arc<history::HistoryStore>,
    engines: Option<crate::engine::Context>,
) {
    // The executable's own folder is where a package puts the Python runtime.
    let runtime = bot::PythonRuntime::locate(None).ok();
    match &runtime {
        Some(rt) => info!(
            "bot runtime: python={} uv={} mode={:?}",
            rt.python().display(),
            rt.uv().display(),
            rt.mode()
        ),
        None => warn!(
            "no python3+uv runtime found (neither bundled nor on PATH); bots that need one cannot start"
        ),
    }

    TRAIL.store(cfg.monitor.pointer_trail, Ordering::Relaxed);
    let ready = Ready {
        brand: monitor::brand(&cfg, engines.as_ref().map(|e| &e.packages)),
        platform: cfg.platform.kind,
        monitor: cfg.monitor.clone(),
        version: env!("CARGO_PKG_VERSION"),
    };
    let bot_enabled = cfg.bot.enabled;
    let autoplay_enabled = cfg.autoplay.enabled;
    let history_platform =
        history::recorder::shared_platform(schema::Platform::from(cfg.platform.kind));

    let mjai_bus = event_bus::mjai_bus();
    // What the tracker has applied is what the bot is asked about.
    let post_tracker_bus = event_bus::post_tracker_bus();
    let state = AppState::new(
        cfg,
        config_path,
        session,
        history_store.clone(),
        mjai_bus.clone(),
        event_bus::bot_response_bus(),
        event_bus::bot_status_bus(),
        event_bus::capture_status_bus(),
        event_bus::notify_bus(),
        game_state::tracker::new_handle(),
    );
    state.monitor.set_brand(ready.brand.clone());
    state.monitor.set_autoplay(autoplay_enabled);

    mirror_statuses(&state);
    tokio::spawn(game_state::tracker::drive_loop_with_monitor(
        state.game_tracker.clone(),
        mjai_bus.subscribe(),
        Some(post_tracker_bus.clone()),
        Some(state.monitor.clone()),
    ));
    let history_bus = event_bus::history_bus();
    mirror_history(history_bus.subscribe(), state.monitor.clone());
    tokio::spawn(history::recorder::drive_loop(
        history_store,
        history_bus,
        history_platform,
        mjai_bus.subscribe(),
    ));
    tokio::spawn(record_events(
        mjai_bus.subscribe(),
        state.log_session.inspector(),
    ));
    if bot_enabled {
        let syncs_in_flight = Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new()));
        if let Some(engines) = &engines {
            tokio::spawn(crate::engine::host::mirror_status(
                engines.clone(),
                state.config.clone(),
                state.monitor.clone(),
            ));
        }
        let manager = bot::run_bot_manager(
            state.config.clone(),
            post_tracker_bus,
            state.bot_response_bus.clone(),
            state.bot_status_bus.clone(),
            state.notify_bus.clone(),
            state.log_session.inspector(),
            runtime,
            syncs_in_flight,
            Some(state.monitor.clone()),
            state.autoplay_context.clone(),
            engines,
        );
        tokio::spawn(async move {
            if let Err(e) = manager.await {
                error!("Bot manager failed: {e:#}");
            }
        });
    }
    start_autoplay(&state, autoplay_enabled);

    // One writer owns stdout, so a reply and an event never share a line.
    let (out, lines) = mpsc::unbounded_channel::<String>();
    let (finish, last_line) = oneshot::channel();
    let writer = tokio::spawn(write_lines(lines, last_line));
    send(&out, &json!({ "event": "ready", "payload": ready }));
    tokio::spawn(forward_monitor(state.monitor.subscribe(), out.clone()));
    tokio::spawn(forward_pointer(out.clone()));

    let mut requests = BufReader::new(tokio::io::stdin()).lines();
    loop {
        match requests.next_line().await {
            Ok(Some(line)) if line.trim().is_empty() => {}
            Ok(Some(line)) => match serde_json::from_str::<Request>(&line) {
                Ok(request) => {
                    let state = state.clone();
                    let out = out.clone();
                    tokio::spawn(async move {
                        let reply = match answer(&state, &request.method, request.params).await {
                            Ok(result) => json!({ "id": request.id, "result": result }),
                            Err(error) => json!({ "id": request.id, "error": error }),
                        };
                        send(&out, &reply);
                    });
                }
                Err(e) => warn!("shell: a line that is not a request: {e}"),
            },
            Ok(None) => break,
            Err(e) => {
                warn!("shell: reading requests failed: {e}");
                break;
            }
        }
    }

    info!("the shell has gone; stopping");
    supervisor::stop_and_wait(&state, LAST_WORDS).await;
    // The terminal line is flushed by the same stdout owner as every reply.
    // A core crash or a missing acknowledgement must not release an account.
    let _ = finish.send(
        json!({ "event": "shutdown-complete", "payload": { "ok": true, "error": Value::Null } }),
    );
    let _ = tokio::time::timeout(Duration::from_millis(500), writer).await;
    std::process::exit(0);
}

/// Answer one request. An `Err` is a message the shell's interface shows as is.
async fn answer(state: &AppState, method: &str, params: Value) -> Result<Value, String> {
    match method {
        "get_monitor" => reply(state.monitor.snapshot()),
        // Every game on record, oldest first. A game's own events stay on disk.
        "get_history" => reply(state.history.read_all().map_err(|e| format!("{e:#}"))?),
        "get_hand_events" => {
            let Hand { round } = parse(params)?;
            state
                .monitor
                .hand_events(round)
                .map_or_else(|| Err(format!("this game has no hand {round}")), reply)
        }
        "set_monitor_trail" => {
            let Enabled { enabled } = parse(params)?;
            let config = state
                .save_config(|c| c.monitor.pointer_trail = enabled)
                .await?;
            TRAIL.store(enabled, Ordering::Relaxed);
            reply(config.monitor)
        }
        // The shell watches the system cursor; autoplay holds its presses
        // while the user's own mouse moves over the game, and goes on from
        // where it came to rest.
        "set_user_pointer" => {
            let UserPointer {
                window,
                active,
                x,
                y,
            } = parse(params)?;
            if x.is_some() != y.is_some() {
                return Err("Pointer position requires both coordinates".into());
            }
            let at = x.zip(y);
            if at.is_some_and(|(x, y)| !x.is_finite() || !y.is_finite()) {
                return Err("Invalid pointer position".into());
            }
            reply(
                autoplay::cdp_input::set_user_pointer(&window, active, at)
                    .map_err(|error| error.to_string())?,
            )
        }
        "set_monitor_lean" => {
            let Enabled { enabled } = parse(params)?;
            let config = state
                .save_config(|c| c.monitor.pointer_lean = enabled)
                .await?;
            reply(config.monitor)
        }
        "set_monitor_confirm" => {
            let Enabled { enabled } = parse(params)?;
            let config = state
                .save_config(|c| c.monitor.quick_confirm = enabled)
                .await?;
            reply(config.monitor)
        }
        "set_monitor_auto_win" => {
            let Enabled { enabled } = parse(params)?;
            let config = state.save_config(|c| c.monitor.auto_win = enabled).await?;
            reply(config.monitor)
        }
        "set_monitor_continue" => {
            let Enabled { enabled } = parse(params)?;
            let config = state
                .save_config(|c| c.monitor.auto_continue = enabled)
                .await?;
            reply(config.monitor)
        }
        "set_monitor_autoplay" => {
            let Enabled { enabled } = parse(params)?;
            state.save_config(|c| c.autoplay.enabled = enabled).await?;
            state.monitor.set_autoplay(enabled);
            start_autoplay(state, enabled);
            Ok(Value::Null)
        }
        "open_game" => {
            open_game(state, parse(params)?).await?;
            Ok(Value::Null)
        }
        "open_proxy" => open_proxy(state).await,
        other => Err(format!("unknown method: {other}")),
    }
}

fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, String> {
    serde_json::from_value(params).map_err(|e| format!("invalid params: {e}"))
}

fn reply<T: Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|e| e.to_string())
}

/// Capture from the game view the shell has just made, and send that view to
/// the game. Asked again — the shell made a new view — capture moves over.
async fn open_game(state: &AppState, game: Game) -> Result<(), String> {
    let config = state.config.read().await.clone();
    let url = embedded::game_url(config.platform.kind, &config.capture.url)?;
    let endpoint = embedded::discover_endpoint(game.port)
        .await
        .map_err(|e| format!("{e:#}"))?;

    stop_capture(state).await?;
    let game = EmbeddedGame {
        endpoint,
        page: EmbeddedPage {
            url: url.to_string(),
            target: Some(game.target),
        },
    };
    supervisor::start(state.clone(), Source::Embedded(game))
        .await
        .map_err(|e| e.to_string())
}

/// Capture from the native client whose traffic is redirected to this
/// account's local proxy. Asked again, the proxy starts afresh.
async fn open_proxy(state: &AppState) -> Result<Value, String> {
    let config = state.config.read().await.clone();
    if config.platform.kind != Platform::HoloMahjong {
        return Err("这个平台使用内置网页客户端，不经本地代理采集。".into());
    }
    let listen = proxy::listen_addr(&config.capture.listen)?;
    stop_capture(state).await?;
    supervisor::start(state.clone(), Source::Proxy { listen })
        .await
        .map_err(|e| format!("{e:#}"))?;
    Ok(json!({ "listen": listen.to_string() }))
}

/// Stop the capture that runs, so that another can start.
async fn stop_capture(state: &AppState) -> Result<(), String> {
    supervisor::stop_and_wait(state, CAPTURE_STOP).await;
    if matches!(
        state.capture_control.lock().await.status,
        schema::CaptureStatus::Running { .. }
    ) {
        return Err("采集仍在停止，请稍后重试。".into());
    }
    Ok(())
}

/// Start the autoplay manager the first time autoplay is switched on in this
/// process. It then runs for the life of the process and reads
/// `autoplay.enabled` afresh for every bot response, so switching it off needs
/// nothing more than the config change.
fn start_autoplay(state: &AppState, enabled: bool) {
    let started = state.autoplay_manager_started.clone();
    if !enabled || started.swap(true, Ordering::SeqCst) {
        return;
    }
    let manager = autoplay::run_autoplay_manager(
        state.config.clone(),
        state.autoplay_context.clone(),
        state.game_tracker.clone(),
        state.mjai_bus.clone(),
        state.bot_response_bus.clone(),
        state.notify_bus.clone(),
        // The default delay script sits beside the configuration file.
        state
            .config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default(),
        state.monitor.clone(),
    );
    tokio::spawn(async move {
        if let Err(e) = manager.await {
            error!("Autoplay manager failed: {e:#}");
            started.store(false, Ordering::SeqCst);
        }
    });
}

/// Keep the monitor in step with the bot's and capture's status, with what the
/// core has to say and with the player's own ranks, and the capture control's
/// copy of its status with it.
fn mirror_statuses(state: &AppState) {
    mirror_forecast(
        crate::bot::forecast::subscribe_status(),
        state.monitor.clone(),
    );

    let mut bots = state.bot_status_bus.subscribe();
    let monitor = state.monitor.clone();
    tokio::spawn(async move {
        loop {
            match bots.recv().await {
                Ok(status) => monitor.set_bot(status),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });

    let mut captures = state.capture_status_bus.subscribe();
    let (monitor, control) = (state.monitor.clone(), state.capture_control.clone());
    tokio::spawn(async move {
        loop {
            match captures.recv().await {
                Ok(status) => {
                    monitor.set_capture(status.clone());
                    control.lock().await.status = status;
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });

    let mut notices = state.notify_bus.subscribe();
    let monitor = state.monitor.clone();
    tokio::spawn(async move {
        loop {
            match notices.recv().await {
                Ok(notice) => monitor.notification(&notice),
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    monitor.gap(format!("Missed {n} status notices."))
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });

    let mut accounts = state.account_bus.subscribe();
    let monitor = state.monitor.clone();
    tokio::spawn(async move {
        loop {
            match accounts.recv().await {
                Ok(levels) => monitor.set_account(levels),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

/// A record notification is sent only after append succeeds. A lagged reader
/// likewise invalidates its cached list and reads the complete persisted history.
fn mirror_history(
    mut records: broadcast::Receiver<schema::HistoryEvent>,
    monitor: monitor::MonitorHandle,
) {
    tokio::spawn(async move {
        loop {
            match records.recv().await {
                Ok(
                    schema::HistoryEvent::Recorded { .. } | schema::HistoryEvent::Deleted { .. },
                )
                | Err(broadcast::error::RecvError::Lagged(_)) => {
                    monitor.history_changed();
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

/// Subscribe before the bot manager starts. Seed synchronously, then copy only
/// the producer's latest value; never hold a watch borrow across an await.
fn mirror_forecast(
    mut statuses: tokio::sync::watch::Receiver<crate::bot::forecast::ForecastStatus>,
    monitor: crate::monitor::MonitorHandle,
) {
    let initial = statuses.borrow_and_update().clone();
    monitor.set_forecast(initial);
    tokio::spawn(async move {
        while statuses.changed().await.is_ok() {
            let status = statuses.borrow_and_update().clone();
            monitor.set_forecast(status);
        }
    });
}

/// Mirror every event the bridge emits into the session's inspector timeline,
/// so frames, events and the bot's reactions read as one record.
async fn record_events(
    mut events: broadcast::Receiver<event_bus::CapturedEvent>,
    inspector: crate::inspector::InspectorWriter,
) {
    loop {
        match events.recv().await {
            Ok(event) => inspector.record(schema::InspectorEntry::MjaiEvent {
                ts_ms: chrono::Local::now().timestamp_millis(),
                event: event.event,
            }),
            // The timeline is a view; the session's own files hold every event.
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Send the shell every state the monitor reaches. A watch channel: a burst of
/// changes costs one line, and the latest state is never the one dropped.
async fn forward_monitor(
    mut snapshots: tokio::sync::watch::Receiver<MonitorSnapshot>,
    out: mpsc::UnboundedSender<String>,
) {
    while snapshots.changed().await.is_ok() {
        let snapshot = snapshots.borrow_and_update().clone();
        send(
            &out,
            &json!({ "event": "monitor-updated", "payload": snapshot }),
        );
    }
}

/// Send the shell where autoplay's pointer goes, while it draws it. Some
/// seventy marks a second while the pointer moves, none while it rests; a
/// lagging reader loses the oldest, which a fading trail can spare.
async fn forward_pointer(out: mpsc::UnboundedSender<String>) {
    let mut marks = autoplay::cdp_input::pointer_marks();
    loop {
        match marks.recv().await {
            Ok(mark) if TRAIL.load(Ordering::Relaxed) => {
                send(&out, &json!({ "event": "pointer", "payload": mark }));
            }
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

fn send(out: &mpsc::UnboundedSender<String>, message: &Value) {
    // The writer only goes away with the process.
    let _ = out.send(message.to_string());
}

async fn write_lines(
    mut lines: mpsc::UnboundedReceiver<String>,
    mut finish: oneshot::Receiver<Value>,
) {
    let mut stdout = tokio::io::stdout();
    loop {
        let (mut line, last) = tokio::select! {
            biased;
            final_line = &mut finish => match final_line { Ok(value) => (value.to_string(), true), Err(_) => return },
            line = lines.recv() => match line { Some(line) => (line, false), None => return },
        };
        line.push('\n');
        let written = stdout.write_all(line.as_bytes()).await;
        if written.is_err() || stdout.flush().await.is_err() {
            // Nobody is reading: the shell has gone, and its stdin goes next.
            return;
        }
        if last {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn forecast_is_seeded_then_forwarded_on_the_existing_snapshot_stream() {
        use crate::bot::forecast::{ForecastPhase, ForecastStatus};
        let monitor = crate::monitor::MonitorHandle::default();
        let initial = ForecastStatus {
            owner: 12,
            phase: ForecastPhase::Waiting,
        };
        let (statuses, updates) = tokio::sync::watch::channel(initial.clone());
        mirror_forecast(updates, monitor.clone());
        // Startup exposes the current worker state before any task is polled.
        assert_eq!(monitor.snapshot().forecast, initial);
        let (out, mut lines) = mpsc::unbounded_channel();
        tokio::spawn(forward_monitor(monitor.subscribe(), out));
        let context = monitor.snapshot().context;
        for phase in [
            ForecastPhase::Running {
                context,
                through: 17,
                position: 4,
            },
            ForecastPhase::Ready {
                context,
                through: 17,
                position: 4,
            },
            ForecastPhase::Unavailable {
                reason: "forecast timed out".into(),
            },
            ForecastPhase::Unsupported {
                reason: "protocol lacks forecast".into(),
            },
            ForecastPhase::Disabled,
            ForecastPhase::Idle,
        ] {
            let status = ForecastStatus { owner: 12, phase };
            statuses.send_replace(status.clone());
            let line = tokio::time::timeout(std::time::Duration::from_secs(1), lines.recv())
                .await
                .unwrap()
                .unwrap();
            let message: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(message["event"], "monitor-updated");
            assert_eq!(
                message["payload"],
                serde_json::to_value(monitor.snapshot()).unwrap()
            );
            assert_eq!(
                message["payload"]["forecast"],
                serde_json::to_value(status).unwrap()
            );
            assert!(!line.contains("session"));
        }
    }

    #[test]
    fn a_request_needs_no_params() {
        let request: Request = serde_json::from_str(r#"{"id":3,"method":"get_monitor"}"#).unwrap();
        assert_eq!((request.id, request.method.as_str()), (3, "get_monitor"));
        assert!(request.params.is_null());
    }

    #[test]
    fn the_users_mouse_may_say_where_it_came_to_rest() {
        assert!(parse::<UserPointer>(json!({ "active": true })).is_err());
        let busy: UserPointer = parse(json!({ "window": "1234", "active": true })).unwrap();
        assert!(busy.active && busy.x.is_none() && busy.y.is_none());
        let rested: UserPointer =
            parse(json!({ "window": "1234", "active": false, "x": 600.5, "y": 350.0 })).unwrap();
        assert_eq!(
            (rested.active, rested.x, rested.y),
            (false, Some(600.5), Some(350.0))
        );
    }

    #[test]
    fn params_that_do_not_fit_are_refused_by_name() {
        let error = parse::<Game>(json!({ "port": "x" })).unwrap_err();
        assert!(error.starts_with("invalid params:"), "{error}");
        let game: Game = parse(json!({ "port": 9222, "target": "T" })).unwrap();
        assert_eq!((game.port, game.target.as_str()), (9222, "T"));
    }

    #[tokio::test]
    async fn committed_history_reaches_the_monitor_without_an_account_or_game_update() {
        let root = tempfile::tempdir().unwrap();
        let store = history::HistoryStore::new(root.path().to_path_buf()).unwrap();
        let monitor = monitor::MonitorHandle::default();
        let account: schema::AccountLevels = serde_json::from_value(json!({
            "platform": "majsoul", "level": { "id": 10501, "score": 1838 },
            "level3": null, "at": "2026-10-28T22:11:40Z"
        }))
        .unwrap();
        monitor.set_account(account.clone());
        let context = monitor.snapshot().context;
        let (history, records) = broadcast::channel(8);
        mirror_history(records, monitor.clone());
        let (out, mut lines) = mpsc::unbounded_channel();
        tokio::spawn(forward_monitor(monitor.subscribe(), out));
        let now = chrono::Utc::now();
        let record = schema::GameRecord {
            id: "committed".into(),
            started_at: now,
            ended_at: now,
            platform: schema::Platform::Majsoul,
            num_players: 4,
            kyoku_mode: schema::KyokuMode::EastOnly,
            names: vec!["A".into(), "B".into(), "C".into(), "D".into()],
            our_seat: Some(0),
            final_scores: vec![30000, 25000, 25000, 20000],
            final_ranks: vec![1, 2, 3, 4],
            our_rank: Some(1),
            our_delta: Some(5000),
            stats: Default::default(),
            match_info: None,
            our_rank_points: Some(120),
            our_level: None,
            yaku: Default::default(),
            yaku_wins: Some(0),
            stats_complete: true,
            stats_version: 1,
            log_path: "games/committed.mjai.jsonl".into(),
        };
        store.append(&record, &vec![]).unwrap();
        history
            .send(schema::HistoryEvent::Recorded {
                record: Box::new(record),
            })
            .unwrap();
        let line = tokio::time::timeout(Duration::from_secs(1), lines.recv())
            .await
            .unwrap()
            .unwrap();
        let message: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(message["event"], "monitor-updated");
        assert_eq!(message["payload"]["history_revision"], 1);
        assert_eq!(
            message["payload"]["account"],
            serde_json::to_value(account).unwrap()
        );
        assert_eq!(monitor.snapshot().context, context);
        assert_eq!(store.read_all().unwrap().len(), 1);
    }

    #[test]
    fn the_ready_line_names_the_window_and_its_options() {
        let ready = Ready {
            brand: "Washizu".into(),
            platform: Platform::Majsoul,
            monitor: MonitorConfig {
                quick_confirm: true,
                ..MonitorConfig::default()
            },
            version: "1.2.3",
        };
        assert_eq!(
            serde_json::to_value(ready).unwrap(),
            json!({
                "brand": "Washizu",
                "platform": "Majsoul",
                "monitor": {
                    "pointer_trail": false, "pointer_lean": false,
                    "quick_confirm": true, "auto_win": false, "auto_continue": false,
                },
                "version": "1.2.3",
            })
        );
    }

    /// A core for `platform` whose `[capture] listen` is `listen`.
    fn proxy_state(platform: Platform, listen: &str) -> (AppState, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut cfg = AppConfig::default();
        cfg.platform.kind = platform;
        cfg.capture.listen = listen.into();
        let state = AppState::new(
            cfg,
            tmp.path().join("config.toml"),
            crate::capture::test_session(),
            Arc::new(history::HistoryStore::new(tmp.path().join("history")).unwrap()),
            event_bus::mjai_bus(),
            event_bus::bot_response_bus(),
            event_bus::bot_status_bus(),
            event_bus::capture_status_bus(),
            event_bus::notify_bus(),
            game_state::tracker::new_handle(),
        );
        (state, tmp)
    }

    async fn status(state: &AppState) -> schema::CaptureStatus {
        state.capture_control.lock().await.status.clone()
    }

    /// A loopback port nothing listens on.
    fn free_port() -> std::net::SocketAddr {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    #[tokio::test]
    async fn open_proxy_listens_on_the_accounts_port_until_capture_stops() {
        use tokio::io::AsyncReadExt;
        let listen = free_port();
        let (state, _tmp) = proxy_state(Platform::HoloMahjong, &listen.to_string());
        let reply = answer(&state, "open_proxy", Value::Null).await.unwrap();
        assert_eq!(reply, json!({ "listen": listen.to_string() }));
        assert_eq!(
            status(&state).await,
            schema::CaptureStatus::Running {
                descriptor: format!("proxy {listen}")
            }
        );

        // A connection still waiting to send its CONNECT is closed by the stop.
        let mut game = tokio::net::TcpStream::connect(listen).await.unwrap();
        supervisor::stop_and_wait(&state, CAPTURE_STOP).await;
        assert_eq!(status(&state).await, schema::CaptureStatus::Stopped);
        let mut buf = [0u8; 8];
        let read = tokio::time::timeout(Duration::from_secs(5), game.read(&mut buf))
            .await
            .expect("the connection is closed");
        assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
        assert!(
            tokio::net::TcpStream::connect(listen).await.is_err(),
            "nothing listens after the stop"
        );

        // Asked again, it starts afresh on the same port.
        answer(&state, "open_proxy", Value::Null).await.unwrap();
        assert!(matches!(
            status(&state).await,
            schema::CaptureStatus::Running { .. }
        ));
        supervisor::stop_and_wait(&state, CAPTURE_STOP).await;
    }

    #[tokio::test]
    async fn a_busy_port_is_an_error_and_an_error_status() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let listen = taken.local_addr().unwrap();
        let (state, _tmp) = proxy_state(Platform::HoloMahjong, &listen.to_string());
        let mut notices = state.notify_bus.subscribe();
        let error = answer(&state, "open_proxy", Value::Null).await.unwrap_err();
        assert!(error.contains(&listen.to_string()), "{error}");
        match status(&state).await {
            schema::CaptureStatus::Error { descriptor, error } => {
                assert_eq!(descriptor, Some(format!("proxy {listen}")));
                assert!(!error.is_empty());
            }
            other => panic!("not an error status: {other:?}"),
        }
        assert_eq!(
            notices.try_recv().unwrap().id.as_deref(),
            Some("capture-error")
        );
        assert!(state.capture_control.lock().await.stop.is_none());
    }

    #[tokio::test]
    async fn open_proxy_takes_only_a_loopback_port_and_only_for_holomahjong() {
        for listen in ["", "0.0.0.0:23410", "192.0.2.10:23410", "127.0.0.1:0", "x"] {
            let (state, _tmp) = proxy_state(Platform::HoloMahjong, listen);
            assert!(
                answer(&state, "open_proxy", Value::Null).await.is_err(),
                "{listen:?}"
            );
            assert_eq!(status(&state).await, schema::CaptureStatus::Stopped);
        }
        let listen = free_port().to_string();
        for platform in [
            Platform::Majsoul,
            Platform::MajsoulJp,
            Platform::MajsoulEn,
            Platform::Tenhou,
            Platform::RiichiCity,
        ] {
            let (state, _tmp) = proxy_state(platform, &listen);
            assert!(answer(&state, "open_proxy", Value::Null).await.is_err());
            assert_eq!(status(&state).await, schema::CaptureStatus::Stopped);
        }
    }
}
