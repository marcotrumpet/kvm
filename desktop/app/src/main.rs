//! KVM for Windows and Linux (X11): a tray app that shares mouse, keyboard and
//! clipboard with a paired Mac. The core runs on a tokio runtime; the main thread runs the
//! OS's UI loop and input hooks (kvm-platform).

#![cfg_attr(windows, windows_subsystem = "windows")] // no console window

mod app;
mod clipboard;
mod config;

use std::sync::{Arc, Mutex};

use anyhow::Result;
use kvm_core::Node;
use kvm_platform::{dialog, system_proxy, ui, updater};

/// Updates: the same GitHub releases and signing key as the Mac app (see macos/release.sh).
const FEED_URL: &str = if cfg!(windows) {
    "https://github.com/marcotrumpet/kvm/releases/latest/download/appcast-windows.xml"
} else {
    "https://github.com/marcotrumpet/kvm/releases/latest/download/appcast-linux.xml"
};
const UPDATE_PUBLIC_KEY: &str = "uTJI1jCYearLasko0mLDJI9aF2fec64AWr13pneHktA=";
const VERSION: &str = match option_env!("KVM_VERSION") {
    Some(v) => v,
    None => "0.0.0-dev",
};

fn main() {
    if let Err(err) = run() {
        tracing::error!("{err:#}");
        dialog::tell("KVM", &format!("KVM couldn't start: {err:#}"));
    }
}

fn run() -> Result<()> {
    let log_dir = config::log_dir();
    std::fs::create_dir_all(&log_dir)?;
    let log = std::fs::OpenOptions::new().create(true).append(true).open(log_dir.join("kvm.log"))?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,iroh=warn".into()),
        )
        .with_ansi(false)
        .with_writer(Mutex::new(log))
        .init();

    // Relay traffic through the system's web proxy, if there is one (see core's Node::bind).
    if std::env::var_os("HTTPS_PROXY").is_none() && std::env::var_os("HTTP_PROXY").is_none()
        && let Some(proxy) = system_proxy()
    {
        tracing::info!("using the system proxy {proxy}");
        // SAFETY: still single-threaded (no runtime yet).
        unsafe { std::env::set_var("HTTPS_PROXY", proxy) };
    }

    kvm_core::set_download_dir(config::downloads_dir());
    kvm_core::set_clipboard_dir(config::clipboard_dir());

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let config_dir = config::config_dir();
    let node = runtime.block_on(Node::bind(&config_dir, config::computer_name()))?;
    tracing::info!("KVM {VERSION} started, id {}", node.id());

    let app = app::App::new(runtime.handle().clone(), node.clone(), config_dir);
    app.start();
    if updater::start(FEED_URL, UPDATE_PUBLIC_KEY, VERSION, quit_for_update) {
        tracing::info!("checking for updates");
    }
    #[cfg(unix)]
    runtime.spawn(quit_when_told());
    let result = ui::run(app.clone() as Arc<dyn kvm_platform::Delegate>, app.hotkey());
    app.shutdown();
    runtime.block_on(node.close());
    result
}

/// Logging out or `kill` ends the app like Quit does: the displays, the KVM Microphone and
/// held keys are put back.
#[cfg(unix)]
async fn quit_when_told() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int), Ok(mut hup)) =
        (signal(SignalKind::terminate()), signal(SignalKind::interrupt()), signal(SignalKind::hangup()))
    else {
        return;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
        _ = hup.recv() => {}
    }
    tracing::info!("told to quit");
    ui::quit();
}

/// WinSparkle has an update ready to install: quit, so it can replace this executable.
extern "C" fn quit_for_update() {
    ui::quit();
}
