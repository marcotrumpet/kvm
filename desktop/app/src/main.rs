//! KVM for Windows and Linux (X11): a tray app that shares mouse, keyboard and
//! clipboard with the paired computers. The core runs on a tokio runtime; the main thread runs the
//! OS's UI loop and input hooks (kvm-platform).

#![cfg_attr(windows, windows_subsystem = "windows")] // no console window

mod app;
mod clipboard;
mod config;
mod menu;
#[cfg(target_os = "linux")]
mod settings;

use std::sync::{Arc, Mutex};

use anyhow::Result;
use kvm_core::Node;
use kvm_platform::{dialog, system_proxy, ui, updater};

/// Updates: the same GitHub releases and signing key as the Mac app (see macos/release.sh).
/// KVM_UPDATE_FEED and KVM_UPDATE_KEY, when building, are for testing updates.
const FEED_URL: &str = if let Some(url) = option_env!("KVM_UPDATE_FEED") {
    url
} else if cfg!(windows) {
    "https://github.com/marcotrumpet/kvm/releases/latest/download/appcast-windows.xml"
} else {
    "https://github.com/marcotrumpet/kvm/releases/latest/download/appcast-linux.xml"
};
const UPDATE_PUBLIC_KEY: &str = match option_env!("KVM_UPDATE_KEY") {
    Some(key) => key,
    None => "uTJI1jCYearLasko0mLDJI9aF2fec64AWr13pneHktA=",
};
const VERSION: &str = match option_env!("KVM_VERSION") {
    Some(v) => v,
    None => "0.0.0-dev",
};

/// Says in the executable which version it is, for the Linux app's updater.
#[cfg(target_os = "linux")]
static VERSION_MARK: [u8; updater::VERSION_MARK.len() + VERSION.len() + 1] = {
    let (mark, version) = (updater::VERSION_MARK.as_bytes(), VERSION.as_bytes());
    let mut all = [b';'; updater::VERSION_MARK.len() + VERSION.len() + 1];
    let mut i = 0;
    while i < mark.len() + version.len() {
        all[i] = if i < mark.len() { mark[i] } else { version[i - mark.len()] };
        i += 1;
    }
    all
};

fn main() {
    if let Err(err) = run() {
        tracing::error!("{err:#}");
        #[cfg(target_os = "linux")]
        if updater::unproven() {
            std::process::exit(1); // an update that doesn't work: it is undone
        }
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
    #[cfg(target_os = "linux")]
    {
        std::hint::black_box(&VERSION_MARK);
        if std::env::args_os().nth(1).is_some_and(|a| a == settings::ARGUMENT) {
            settings::show();
            return Ok(());
        }
        if updater::watch() {
            return Ok(());
        }
    }

    #[cfg(target_os = "linux")]
    let mut own_env: Vec<&str> = Vec::new();
    // Relay traffic through the system's web proxy, if there is one (see core's Node::bind).
    if std::env::var_os("HTTPS_PROXY").is_none() && std::env::var_os("HTTP_PROXY").is_none()
        && let Some(proxy) = system_proxy()
    {
        tracing::info!("using the system proxy {proxy}");
        // SAFETY: still single-threaded (no runtime yet).
        unsafe { std::env::set_var("HTTPS_PROXY", proxy) };
        #[cfg(target_os = "linux")]
        own_env.push("HTTPS_PROXY");
    }

    kvm_core::set_clipboard_dir(config::clipboard_dir());

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let config_dir = config::config_dir();
    kvm_core::set_download_dir(config::Config::load(&config_dir).received_dir());
    let node = runtime.block_on(Node::bind(&config_dir, config::computer_name()))?;
    tracing::info!("KVM {VERSION} started, id {}", node.id());

    let app = app::App::new(runtime.handle().clone(), node.clone(), config_dir);
    app.start();
    #[cfg(target_os = "linux")]
    {
        let app = app.clone();
        updater::set_automatic(app.auto_update());
        updater::wait_while(move || app.in_use());
    }
    if updater::start(FEED_URL, UPDATE_PUBLIC_KEY, VERSION, quit_for_update) {
        tracing::info!("checking for updates");
        app.refresh(); // the menu has them now
    }
    #[cfg(unix)]
    runtime.spawn(quit_when_told());
    let result = ui::run(app.clone() as Arc<dyn kvm_platform::Delegate>);
    app.shutdown();
    runtime.block_on(node.close());
    #[cfg(target_os = "linux")]
    if result.is_ok() {
        updater::relaunch(&own_env);
        updater::proven(); // ended in good order
    }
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
    #[cfg(target_os = "linux")]
    updater::dont_relaunch();
    ui::quit();
}

/// WinSparkle has an update ready to install: quit, so it can replace this executable.
extern "C" fn quit_for_update() {
    ui::quit();
}
