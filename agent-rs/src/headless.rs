// Linux entry point: no tray, no browser. Runs as a service (systemd) next to Docker and streams
// redroid containers. Settings come from config.json (LDR_CONFIG_DIR, default /etc/ldremote), with
// RELAY_URL / AGENT_KEY / AGENT_NAME from the environment taking precedence, or from the settings
// page on 127.0.0.1 (its URL is printed at startup; reach it through an SSH tunnel).
use std::sync::Arc;
use std::time::Duration;

use crate::config::{Config, Shared};
use crate::{hub, ldplayer, relay, scrcpy, settings, util};

pub fn run() {
    let _log_guard = crate::init_logging();
    crate::install_panic_hook();
    let _ = rustls::crypto::ring::default_provider().install_default();
    tracing::info!("LD Remote {} starting (headless, redroid backend)", env!("CARGO_PKG_VERSION"));

    let mut cfg = Config::load();
    for (var, field) in [("RELAY_URL", &mut cfg.relay_url), ("AGENT_KEY", &mut cfg.api_key), ("AGENT_NAME", &mut cfg.name)] {
        if let Ok(v) = std::env::var(var) {
            if !v.trim().is_empty() {
                *field = v.trim().to_string();
            }
        }
    }
    let shared = Shared::new(cfg);

    match settings::start(shared.clone()) {
        Ok(s) => {
            // The path is a secret: keep it out of the log file, show it on the console only.
            eprintln!("settings page: {}", s.url);
            let _ = std::fs::create_dir_all(util::local_dir());
            let _ = std::fs::write(util::local_dir().join("settings.url"), &s.url);
            std::mem::forget(s);
        }
        Err(e) => tracing::warn!("settings page: {e}"),
    }
    if !shared.config().is_complete() {
        tracing::warn!("no relay URL / API key yet: set RELAY_URL and AGENT_KEY, or open the settings page");
    }

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().expect("tokio runtime");
    let hub = {
        let shared = shared.clone();
        rt.block_on(async move {
            let jar = scrcpy::extract_server(&util::local_dir()).expect("extract scrcpy-server");
            let ld = Arc::new(ldplayer::LdEnv::new(&shared.config().ldplayer_dir));
            hub::Hub::new(shared, ld, jar)
        })
    };
    rt.spawn(relay::run(shared.clone(), hub.clone()));

    rt.block_on(async {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    });
    tracing::info!("stopping");
    hub.shutdown();
    // Give stream actors a moment to stop scrcpy sessions (kills adb shells).
    rt.shutdown_timeout(Duration::from_millis(800));
}
