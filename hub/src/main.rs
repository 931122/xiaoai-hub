mod asr;
mod config;
mod discovery;
mod events;
#[cfg(feature = "ota")]
mod firmware;
mod http_server;
mod llm;
mod logging;
#[cfg(feature = "ota")]
mod ota;
mod protocol;
mod router;
mod tools;

use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
#[cfg(feature = "ota")]
use clap::{Parser, Subcommand};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::asr::AudioPipeline;
use crate::config::{detect_host_capabilities, spawn_config_watcher, AppConfig};
use crate::discovery::{parse_device_kv, DiscoveryManager, SPEAKER_CTRL_PORT};
use crate::events::EventLog;
use crate::http_server::{
    build_router, spawn_speaker_watchdog, sync_runtime_with_config, sync_speakers_with_config,
    HttpState,
};
use crate::llm::LlmEngine;
use crate::logging::init_logging;
#[cfg(feature = "ota")]
use crate::ota::OtaManager;
use crate::protocol::{parse_bridge_packet, BridgeEventTag, SpeakerClient};
use crate::router::VoiceRouter;
use crate::tools::ha::HaClient;
use crate::tools::mcp::McpManager;
use crate::tools::music::MusicManager;
use crate::tools::weather::WeatherService;
use crate::tools::web_search::WebSearchService;
use crate::tools::ToolContext;

#[cfg(feature = "ota")]
#[derive(Debug, Parser)]
#[command(name = "xiaoai-hub", about = "Lightweight Rust voice/IR/HA/NAS hub for XiaoAI C bridge")]
struct Cli {
    #[arg(short, long, default_value = "config.yaml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[cfg(feature = "ota")]
#[derive(Debug, Subcommand)]
enum Commands {
    /// Built-in Xiaomi firmware extract / SSH password / OTA download / repack tools
    Fw(firmware::FwArgs),
}

#[cfg(not(feature = "ota"))]
fn parse_lite_config_arg() -> PathBuf {
    let mut args = std::env::args().skip(1);
    let mut config = PathBuf::from("config.yaml");
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "--config" => {
                if let Some(p) = args.next() {
                    config = PathBuf::from(p);
                }
            }
            "-h" | "--help" => {
                println!(
                    "xiaoai-hub (speaker-lite build)\n\nUsage: xiaoai-hub [-c|--config <CONFIG>]"
                );
                std::process::exit(0);
            }
            other => {
                if let Some(p) = other.strip_prefix("--config=") {
                    config = PathBuf::from(p);
                }
            }
        }
    }
    config
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[cfg(feature = "ota")]
    let raw_config = {
        let cli = Cli::parse();
        if let Some(Commands::Fw(fw_args)) = cli.command {
            return firmware::run_cli(fw_args).await;
        }
        cli.config
    };
    #[cfg(not(feature = "ota"))]
    let raw_config = parse_lite_config_arg();

    let config_path = std::fs::canonicalize(&raw_config).unwrap_or(raw_config);
    let mut initial_cfg = AppConfig::load(&config_path)?;
    let caps = detect_host_capabilities();
    if caps.host_mode == "speaker" && initial_cfg.logging.path.trim().is_empty() {
        initial_cfg.logging.path = "/tmp/xiaoai-hub.log".to_string();
    }
    init_logging(&initial_cfg.logging);
    info!(
        host_mode = %caps.host_mode,
        build_profile = %caps.build_profile,
        ota = caps.ota,
        local_music = caps.local_music,
        "starting xiaoai-hub"
    );
    let shared_cfg = Arc::new(RwLock::new(initial_cfg.clone()));
    let suppress_reload_until_ms = Arc::new(AtomicU64::new(0));

    let http_client = reqwest::Client::builder()
        .pool_max_idle_per_host(8)
        .timeout(Duration::from_secs(30))
        .build()
        .context("failed to build shared reqwest client")?;

    let speaker_client = SpeakerClient::new();
    let music = Arc::new(MusicManager::new(http_client.clone(), speaker_client.clone()));
    music.refresh_local_index(&initial_cfg).await;
    music.netease_auto_login(&initial_cfg.music.netease).await;
    music.spawn_auto_next_watcher(shared_cfg.clone());

    let mcp = Arc::new(McpManager::new(http_client.clone()));
    mcp.sync_from_config(&initial_cfg).await;

    let events = Arc::new(EventLog::new());
    #[cfg(feature = "ota")]
    let ota = Arc::new(OtaManager::new(http_client.clone(), &config_path));
    let discovery = Arc::new(DiscoveryManager::new());
    let asr = Arc::new(AudioPipeline::new(http_client.clone()));
    let ha = Arc::new(HaClient::new(http_client.clone()));
    let weather = Arc::new(WeatherService::new(http_client.clone()));
    let web_search = Arc::new(WebSearchService::new(http_client.clone()));

    let tool_ctx = Arc::new(ToolContext {
        config: shared_cfg.clone(),
        config_path: config_path.clone(),
        suppress_reload_until_ms: suppress_reload_until_ms.clone(),
        speaker_client: speaker_client.clone(),
        music: music.clone(),
        ha: ha.clone(),
        mcp: mcp.clone(),
        weather,
        web_search,
    });
    let llm = Arc::new(LlmEngine::new(http_client, tool_ctx));
    let voice_router = Arc::new(VoiceRouter::new(
        shared_cfg.clone(),
        speaker_client.clone(),
        music.clone(),
        asr,
        llm.clone(),
        events.clone(),
    ));

    // Hot-reload config.yaml when edited externally (skips writes made by Web UI).
    let music_for_reload = music.clone();
    let mcp_for_reload = mcp.clone();
    let llm_for_reload = llm.clone();
    let cfg_for_reload = shared_cfg.clone();
    let client_for_reload = speaker_client.clone();
    let rt_handle = tokio::runtime::Handle::current();
    let _watcher = spawn_config_watcher(
        config_path.clone(),
        shared_cfg.clone(),
        suppress_reload_until_ms.clone(),
        Arc::new(move || {
            let music = music_for_reload.clone();
            let mcp = mcp_for_reload.clone();
            let llm = llm_for_reload.clone();
            let shared = cfg_for_reload.clone();
            let client = client_for_reload.clone();
            rt_handle.spawn(async move {
                let c = shared.read().await.clone();
                llm.reset_all_sessions().await;
                sync_runtime_with_config(&c, &music, &mcp, &client).await;
            });
        }),
    )
    .ok();

    sync_speakers_with_config(&initial_cfg, &speaker_client).await;
    {
        let disc = discovery.clone();
        let cfg = shared_cfg.clone();
        let cpath = config_path.clone();
        let sup = suppress_reload_until_ms.clone();
        let client = speaker_client.clone();
        let evs = events.clone();
        tokio::spawn(async move {
            let _ = disc.scan_lan(&cfg, &cpath, &sup, &client, &evs).await;
        });
    }
    spawn_speaker_watchdog(
        shared_cfg.clone(),
        config_path.clone(),
        suppress_reload_until_ms.clone(),
        speaker_client.clone(),
        discovery.clone(),
        events.clone(),
    );

    let http_bind = initial_cfg.server.http_bind.clone();
    let http_state = HttpState {
        config: shared_cfg.clone(),
        config_path: config_path.clone(),
        suppress_reload_until_ms: suppress_reload_until_ms.clone(),
        speaker_client: speaker_client.clone(),
        music: music.clone(),
        mcp,
        ha,
        llm,
        events: events.clone(),
        #[cfg(feature = "ota")]
        ota,
        discovery: discovery.clone(),
    };
    let app = build_router(http_state);
    let tcp_listener = TcpListener::bind(&http_bind)
        .await
        .with_context(|| format!("failed to bind HTTP {http_bind}"))?;
    info!(bind = %http_bind, "Web console & HTTP media server listening");
    tokio::spawn(async move {
        if let Err(err) = axum::serve(tcp_listener, app).await {
            warn!("HTTP server exited: {err:#}");
        }
    });

    let udp_bind = initial_cfg.server.udp_bind.clone();
    let udp_sock = UdpSocket::bind(&udp_bind)
        .await
        .with_context(|| format!("failed to bind UDP {udp_bind}"))?;
    info!(bind = %udp_bind, "UDP bridge event ingress listening");

    let mut buf = vec![0u8; 65535];
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("shutting down xiaoai-hub; clearing native hijack rules on speakers");
                let cfg = shared_cfg.read().await.clone();
                for sp in &cfg.speakers {
                    let _ = speaker_client
                        .sync_hijack_rules(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, &[])
                        .await;
                }
                break;
            }
            recv = udp_sock.recv_from(&mut buf) => {
                let Ok((n, peer)) = recv else { continue };
                let src_ip = peer.ip().to_string();
                if let Some(ev) = parse_bridge_packet(&buf[..n], src_ip.clone()) {
                    if ev.tag == BridgeEventTag::Announce {
                        if let Some(dev) =
                            parse_device_kv(&ev.payload_text(), &src_ip, SPEAKER_CTRL_PORT)
                        {
                            discovery
                                .ingest_device(
                                    dev,
                                    &shared_cfg,
                                    &config_path,
                                    &suppress_reload_until_ms,
                                    &speaker_client,
                                    &events,
                                )
                                .await;
                        }
                    } else {
                        voice_router.handle_event(ev).await;
                    }
                }
            }
        }
    }

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
