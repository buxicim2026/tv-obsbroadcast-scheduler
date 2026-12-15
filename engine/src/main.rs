//! `tv-obsbroadcast-scheduler` —— Rust engine binary.
//!
//! Two long-running tasks:
//!   1. axum HTTP / WebSocket server on 127.0.0.1:8789
//!   2. The scheduler tick loop, which requires an OBS WebSocket connection
//!
//! Connecting to OBS is wrapped in `resilient_connector` so a transient
//! disconnect (OBS restart, server-side bounce) auto-recovers with backoff.

// Windows: link as a GUI (windowless) binary so launching it from the OBS Lua
// script (`start "" /B ...`) never pops a console window. Without this the
// engine is a console-subsystem exe and every OBS start flashes a black cmd
// window that lingers when it crashes or writes to stdout.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use parking_lot::RwLock;
use tracing::{info, warn};

use tvbs_engine::config::Config;
use tvbs_engine::embedded;
use tvbs_engine::server;
use tvbs_engine::{obs_ws, scheduler as sched, set_config_path, AppState};

/// Directory the engine binary lives in (used for portable-mode config / logs).
pub fn exe_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("locate current executable")?;
    Ok(exe
        .parent()
        .ok_or_else(|| anyhow::anyhow!("executable has no parent directory"))?
        .to_path_buf())
}

pub fn resolve_config_path(cli_path: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = cli_path {
        return Ok(p);
    }
    let dir = exe_dir()?;
    let portable = dir.join("config.json");
    let probe = dir.join(".tvobs-write-probe");
    let writable = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .map(|_| {
            let _ = std::fs::remove_file(&probe);
            true
        })
        .unwrap_or(false);
    if writable {
        return Ok(portable);
    }
    if let Some(mut user_dir) = dirs::config_dir() {
        user_dir.push("tv-obsbroadcast-scheduler");
        return Ok(user_dir.join("config.json"));
    }
    Ok(portable)
}

#[derive(Parser, Debug)]
#[command(
    name = "tv-obsbroadcast-scheduler",
    version,
    about = "TV-style broadcast scheduler engine for OBS Studio"
)]
struct Cli {
    #[arg(long, short = 'c', global = true)]
    config: Option<PathBuf>,
    #[arg(long, global = true)]
    host: Option<String>,
    #[arg(long, short = 'p', global = true)]
    port: Option<u16>,
    #[arg(long)]
    open: bool,
    #[arg(long)]
    headless: bool,
    /// Audio mode override (kept for parity with stream-live-translate).
    #[arg(long, global = true)]
    audio_mode: Option<String>,
}

// The engine is IO-bound and tiny: two worker threads are plenty and keep
// the resident footprint (thread stacks) small next to OBS itself.
#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    init_tracing();

    let cli = Cli::parse();
    let cfg_path = resolve_config_path(cli.config.clone())?;
    set_config_path(cfg_path.clone());

    info!(
        "tv-obsbroadcast-scheduler engine starting; config = {}",
        cfg_path.display()
    );

    // Load (or initialize) config.
    let mut config = Config::load_or_init(&cfg_path).context("load config")?;
    // Autoplay must never resume by itself. The saved flag is the operator's
    // last choice, not a request to start playing again after an OBS or engine
    // restart — the channel waits in standby until it is armed from the panel.
    if config.scheduler.enabled {
        info!("scheduler was armed in the saved config — disarming for this launch (autoplay starts on demand)");
        config.scheduler.enabled = false;
        if let Err(e) = config.save_atomic(&cfg_path) {
            warn!(error = %e, "failed to persist the disarmed scheduler state");
        }
    }
    let config = Arc::new(RwLock::new(config));

    let host = cli.host.clone().unwrap_or_else(|| "127.0.0.1".to_string());
    let port = cli.port.unwrap_or(8789);

    // Shared application state — populated further by subsequent todos.
    let state = AppState::new(config.clone());

    // Start the obs-websocket connector (resilient; runs in background) and
    // the scheduler tick loop (also runs forever once an OBS client is up).
    {
        let cfg_obs = state.config.read().obs_ws.clone();
        let target_input = state.config.read().target_input.clone();
        let state_for_tasks = state.clone();
        tokio::spawn(async move {
            // The connector keeps trying with backoff; we just wait on its
            // side-channel and start the scheduler when a client is up.
            let handle = obs_ws::ClientHandle::new();
            // Expose it to HTTP handlers (admin needs to query OBS inputs).
            *state_for_tasks.obs_client.lock() = Some(handle.clone());
            tokio::spawn(obs_ws::resilient_connector(
                cfg_obs.clone(),
                handle.clone(),
                state_for_tasks.clone(),
            ));

            // Wait for the first successful connect.
            loop {
                if handle.current().is_some() {
                    // One-shot check as soon as we're on the air: does the
                    // configured target source actually exist in OBS? Run it
                    // in its own task. Awaiting it inline meant a slow (or
                    // never-answered) GetInputList kept the scheduler below
                    // from ever starting while the UI already said "connected".
                    {
                        let check_client = handle.current();
                        let check_state = state_for_tasks.clone();
                        let check_target = target_input.clone();
                        tokio::spawn(async move {
                            let Some(client) = check_client else { return };
                            match client.get_input_list().await {
                                Ok(list) => {
                                    let hit = list.iter().any(|i| i.input_name == check_target);
                                    if !hit {
                                        let names: Vec<String> =
                                            list.iter().map(|i| i.input_name.clone()).collect();
                                        let msg = format!(
                                            "受控媒体源「{}」在 OBS 里不存在，播出时不会有画面。\
                                             请在设置页重新选择（OBS 现有来源：{}）",
                                            check_target,
                                            if names.is_empty() {
                                                "（一个都没有）".to_string()
                                            } else {
                                                names.join("、")
                                            }
                                        );
                                        warn!("{msg}");
                                        check_state.status.write().last_error = Some(msg);
                                    }
                                }
                                Err(e) => warn!("could not list OBS inputs at startup: {e:#}"),
                            }
                        });
                    }
                    // Pass the handle (not a client) so a later reconnect is
                    // picked up instead of sticking with a dead socket.
                    let scheduler = sched::Scheduler::new(handle.clone(), target_input.clone());
                    // `run` is defined as `self: Arc<Self>`, so it must be
                    // called through an Arc.
                    Arc::new(scheduler).run(state_for_tasks.clone()).await;
                    // Unreachable in practice: `run` never returns.
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        });
    }

    // Keep true time: the schedule and the station clock run off the NTP
    // offset, so a wrong PC clock can't move them. Syncs once right away.
    tokio::spawn(tvbs_engine::ntp::run(state.clone()));

    // Housekeeping for the browser-upload cache (`media/`): merge duplicate
    // copies left by older versions and remove files no playlist or preset
    // references any more. Runs in the background so it never delays startup.
    {
        let cleanup_cfg = state.config.clone();
        tokio::task::spawn_blocking(move || {
            let stats = server::schedule_api::maintain_media_blocking(&cleanup_cfg);
            if stats.removed_files > 0 || stats.repointed_refs > 0 {
                info!(
                    "media cleanup: removed {} unused file(s), freed {:.1} MB, merged {} duplicate reference(s)",
                    stats.removed_files,
                    stats.freed_bytes as f64 / (1024.0 * 1024.0),
                    stats.repointed_refs
                );
            }
        });
    }

    // Watch the bridge files the OBS Lua script writes. Doing settings over a
    // file instead of HTTP is what keeps OBS from flashing console windows: the
    // script never has to shell out to curl, and it can read status.json to see
    // that an engine is already running.
    tokio::spawn(tvbs_engine::bridge::run(state.clone(), port));

    // Serve admin + overlay (admin/ and overlay/ are embedded at compile time).
    let dist = embedded::dist();
    let router = server::build_router(state.clone(), dist).into_make_service();
    let addr = format!("{}:{}", host, port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("bind HTTP listener on {}", addr))?;
    info!("HTTP server listening on http://{}", addr);

    let result = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("HTTP server crashed");

    if let Err(e) = result {
        warn!("server exit error: {:#}", e);
    }
    info!("engine exiting cleanly");
    Ok(())
}

fn init_tracing() {
    use tracing_subscriber::{fmt, prelude::*, EnvFilter};
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,tvbs_engine=debug"));
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_target(false).with_ansi(false))
        .init();
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            warn!("ctrl-c handler failed: {:#}", e);
        }
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    info!("shutdown signal received");
}
