//! Updates itself from the release feed (the Mac app's kind of appcast): a daily check, the
//! archive checked against the signing key, the executable replaced once nobody is using
//! this computer, and the app started again in its place.
//!
//! An update that doesn't start is undone: the version before it, kept next to it as
//! `kvm.previous`, watches the new one, which removes a marker file once it runs. If it
//! ends or hangs before that, the previous version is put back and started.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;

use super::dialog;

const DAILY: Duration = Duration::from_secs(24 * 3600);
/// After a check that failed: no network yet, for one.
const RETRY: Duration = Duration::from_secs(3600);
/// Nobody has used this computer for this long: time to restart.
const IDLE: Duration = Duration::from_secs(30);
/// Running this long, a new version works.
const PROVEN: Duration = Duration::from_secs(10);
/// A new version that hasn't got there by now (closing the old one included) hangs.
const GIVE_UP: Duration = Duration::from_secs(90);
const MAX_ARCHIVE: usize = 200 * 1024 * 1024;
/// In every executable, followed by its version and a semicolon (see the app's main.rs).
/// The signature covers the archive but not the feed: without this, an old release could be
/// passed off as a new one.
pub const VERSION_MARK: &str = "KVM-APP-VERSION=";
/// The argument that makes the executable the watcher.
const WATCH: &str = "--watch-update";
const WEBSITE: &str = "https://github.com/marcotrumpet/kvm/releases/latest";

struct Setup {
    feed: String,
    key: String,
    version: String,
    on_quit: extern "C" fn(),
    files: Files,
}

/// The executable and what an update puts next to it.
#[derive(Clone)]
struct Files {
    exe: PathBuf,
    staged: PathBuf,
    previous: PathBuf,
    /// There while a new version hasn't shown that it works.
    unproven: PathBuf,
    /// Holds the version that didn't start, which isn't tried again by itself.
    failed: PathBuf,
}

impl Files {
    fn next_to(exe: PathBuf) -> Files {
        let at = |name: &str| exe.with_file_name(name);
        Files {
            staged: at(".kvm.new"),
            previous: at("kvm.previous"),
            unproven: at(".kvm.unproven"),
            failed: at(".kvm.failed-update"),
            exe,
        }
    }

    fn here() -> Option<Files> {
        std::env::current_exe().ok().map(Files::next_to)
    }
}

static SETUP: OnceLock<Setup> = OnceLock::new();
static AUTOMATIC: AtomicBool = AtomicBool::new(true);
/// Whether someone is using this computer through the app, or it another.
static IN_USE: OnceLock<Box<dyn Fn() -> bool + Send + Sync>> = OnceLock::new();
/// One check or update at a time.
static ONE: Mutex<()> = Mutex::new(());
/// The user doesn't want to wait until nobody is using this computer.
static NOW: AtomicBool = AtomicBool::new(false);
/// The executable was replaced: start it instead of ending.
static RELAUNCH: AtomicBool = AtomicBool::new(false);

/// Before [`start`]: when not to restart.
pub fn wait_while(in_use: impl Fn() -> bool + Send + Sync + 'static) {
    let _ = IN_USE.set(Box::new(in_use));
}

/// Install new versions without asking, or only say when there is one.
pub fn set_automatic(on: bool) {
    AUTOMATIC.store(on, Ordering::Release);
}

pub fn start(feed_url: &str, public_key: &str, version: &str, on_quit: extern "C" fn()) -> bool {
    let Some(files) = Files::here() else { return false };
    if unproven() {
        let (files, version) = (files.clone(), version.to_string());
        std::thread::spawn(move || {
            std::thread::sleep(PROVEN);
            tracing::info!("updated to {version}");
            let _ = std::fs::remove_file(&files.failed);
            proven();
            dialog::note("KVM", &format!("KVM was updated to {version}."));
        });
    }
    if parse(version).is_none() {
        return false; // a development build
    }
    let setup = Setup { feed: feed_url.into(), key: public_key.into(), version: version.into(), on_quit, files };
    if SETUP.set(setup).is_err() {
        return false;
    }
    std::thread::spawn(|| {
        loop {
            let checked = match ONE.try_lock() {
                Ok(_one) => check(false),
                Err(_) => Ok(()),
            };
            if let Err(err) = &checked {
                tracing::warn!("no update: {err:#}");
            }
            std::thread::sleep(if checked.is_ok() { DAILY } else { RETRY });
        }
    });
    true
}

pub fn available() -> bool {
    SETUP.get().is_some()
}

/// The user asked: says how it went, and doesn't wait to install.
pub fn check_now() {
    std::thread::spawn(|| match ONE.try_lock() {
        Ok(_one) => {
            if let Err(err) = check(true) {
                tracing::warn!("no update: {err:#}");
                dialog::tell("KVM", &format!("KVM couldn't be updated: {err:#}"));
            }
        }
        Err(_) => {
            let text = "An update is on its way, and gets installed when nobody is using this computer. Install it as soon as it's ready instead?";
            if dialog::ask("KVM", text) {
                NOW.store(true, Ordering::Release);
            }
        }
    });
}

pub fn stop() {}

/// The user or the system ends the app: a new version waits for the next start.
pub fn dont_relaunch() {
    RELAUNCH.store(false, Ordering::Release);
}

/// At the very end, with everything put back: becomes the new version, if one was installed.
/// `drop_env`: variables this process set for itself.
pub fn relaunch(drop_env: &[&str]) {
    if !RELAUNCH.load(Ordering::Acquire) {
        return;
    }
    let Some(setup) = SETUP.get() else { return };
    // Nothing of this process stays open in the next (the X server's connection, sockets).
    // SAFETY: only marks descriptors to be closed by exec; harmless where it isn't known.
    unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) };
    let mut command = Command::new(&setup.files.exe);
    command.args(std::env::args_os().skip(1));
    for name in drop_env {
        command.env_remove(name);
    }
    let err = command.exec(); // the same process, so whatever started it doesn't notice
    tracing::error!("the new version doesn't start: {err}");
    std::process::exit(1); // the watcher puts this version back
}

/// This is a new version that hasn't run for long enough to count as working.
pub fn unproven() -> bool {
    Files::here().is_some_and(|f| f.unproven.exists())
}

/// It works (or was ended in good order): the watcher leaves.
pub fn proven() {
    if let Some(files) = Files::here().filter(|f| f.unproven.exists()) {
        let _ = std::fs::remove_file(&files.unproven);
        let _ = std::fs::remove_file(&files.previous);
    }
}

fn check(asked: bool) -> Result<()> {
    let setup = SETUP.get().context("not started")?;
    let xml = String::from_utf8(download(&setup.feed, 20, 1024 * 1024).context("the list of versions")?)?;
    let feed = Feed::parse(&xml).context("the list of versions isn't valid")?;
    if parse(&feed.version) <= parse(&setup.version) {
        if asked {
            dialog::tell("KVM", &format!("KVM {} is the latest version.", setup.version));
        }
        return Ok(());
    }
    let (new, current) = (&feed.version, &setup.version);
    tracing::info!("version {new} is out");
    if !asked && std::fs::read_to_string(&setup.files.failed).is_ok_and(|v| v.trim() == new) {
        tracing::info!("{new} didn't start here before: not trying it again");
        return Ok(());
    }
    if !replaceable(&setup.files) {
        // Installed by someone else (root, a package): theirs to update.
        if dialog::ask("KVM", &format!("KVM {new} is available (you have {current}). Open the download page?")) {
            let _ = Command::new("xdg-open").arg(WEBSITE).spawn();
        }
        return Ok(());
    }
    if (asked || !AUTOMATIC.load(Ordering::Acquire))
        && !dialog::ask("KVM", &format!("KVM {new} is available (you have {current}). Install it now? KVM restarts, which takes a few seconds."))
    {
        return Ok(());
    }
    let asked = asked || !AUTOMATIC.load(Ordering::Acquire);
    let archive = download(&feed.url, 900, MAX_ARCHIVE).context("the new version")?;
    verify(&archive, &feed.signature, &setup.key)?;
    stage(&archive, new, &setup.files).inspect_err(|_| {
        let _ = std::fs::remove_file(&setup.files.staged);
    })?;
    drop(archive);
    if !asked {
        tracing::info!("{new} is ready: installing it when nobody is using this computer");
        wait_until_idle();
    }
    install(setup, new)
}

/// Whether this user can put another file in the executable's place.
fn replaceable(files: &Files) -> bool {
    let _ = std::fs::remove_file(&files.staged);
    let ok = std::fs::write(&files.staged, []).is_ok();
    let _ = std::fs::remove_file(&files.staged);
    ok
}

fn wait_until_idle() {
    let mut since = Instant::now();
    while since.elapsed() < IDLE && !NOW.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_secs(1));
        if IN_USE.get().is_some_and(|in_use| in_use()) {
            since = Instant::now();
        }
    }
}

fn download(url: &str, seconds: u32, limit: usize) -> Result<Vec<u8>> {
    // Only a test's feed is on plain HTTP.
    let test = SETUP.get().is_some_and(|s| s.feed.starts_with("http://"));
    let protocols = if test { "=http" } else { "=https" };
    let mut curl = Command::new("curl")
        .args(["-fsSL", "--proto", protocols, "--proto-redir", protocols, "--connect-timeout", "20"])
        .args(["--max-time", &seconds.to_string(), "--", url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("curl is needed for updates")?;
    let mut data = Vec::new();
    let read = curl.stdout.take().context("curl")?.take(limit as u64 + 1).read_to_end(&mut data);
    if data.len() > limit {
        let _ = curl.kill();
    }
    let out = curl.wait_with_output()?;
    ensure!(data.len() <= limit, "the download is too large");
    ensure!(out.status.success(), "the download failed ({})", String::from_utf8_lossy(&out.stderr).trim());
    read?;
    Ok(data)
}

struct Feed {
    version: String,
    url: String,
    signature: String,
}

impl Feed {
    /// The first item of a feed as macos/release.sh writes it.
    fn parse(xml: &str) -> Option<Feed> {
        let between = |text: &str, start: &str, end: &str| {
            let rest = &text[text.find(start)? + start.len()..];
            Some(rest[..rest.find(end)?].to_string())
        };
        let version = between(xml, "<sparkle:version>", "<")?;
        parse(&version)?;
        let enclosure = between(xml, "<enclosure ", ">")?;
        Some(Feed {
            version,
            url: between(&enclosure, "url=\"", "\"")?.replace("&amp;", "&"),
            signature: between(&enclosure, "sparkle:edSignature=\"", "\"")?,
        })
    }
}

/// 1.2.3 as numbers; none for anything else ("0.0.0-dev").
fn parse(version: &str) -> Option<Vec<u32>> {
    version.split('.').map(|p| p.parse().ok()).collect()
}

fn verify(archive: &[u8], signature: &str, key: &str) -> Result<()> {
    let decode = |text: &str| base64::engine::general_purpose::STANDARD.decode(text);
    let key: [u8; 32] = decode(key)?.try_into().ok().context("the signing key isn't valid")?;
    let key = ed25519_dalek::VerifyingKey::from_bytes(&key).ok().context("the signing key isn't valid")?;
    let good = decode(signature)
        .ok()
        .and_then(|s| ed25519_dalek::Signature::from_slice(&s).ok())
        .is_some_and(|s| key.verify_strict(archive, &s).is_ok());
    ensure!(good, "the download isn't signed by KVM's developer: not installed");
    Ok(())
}

/// Takes the executable out of the archive, next to the current one.
fn stage(archive: &[u8], version: &str, files: &Files) -> Result<()> {
    let _ = std::fs::remove_file(&files.staged);
    let staged = std::fs::File::create_new(&files.staged)?;
    let mut tar = Command::new("tar")
        .args(["-xzOf", "-", "kvm/kvm"])
        .stdin(Stdio::piped())
        .stdout(staged.try_clone()?)
        .stderr(Stdio::null())
        .spawn()
        .context("tar is needed for updates")?;
    let written = tar.stdin.take().context("tar")?.write_all(archive);
    ensure!(tar.wait()?.success() && written.is_ok(), "the download can't be unpacked");
    staged.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    staged.sync_all()?;
    check_executable(&std::fs::read(&files.staged)?, &std::fs::read("/proc/self/exe")?, version)
}

/// For this kind of processor, and the version the feed said.
fn check_executable(new: &[u8], current: &[u8], version: &str) -> Result<()> {
    // The ELF header's magic, class and byte order, and its machine.
    let kind = |exe: &[u8]| Some((exe.get(..6)?.to_vec(), exe.get(18..20)?.to_vec()));
    ensure!(kind(new).is_some() && kind(new) == kind(current), "the new version isn't for this computer");
    let mark = format!("{VERSION_MARK}{version};").into_bytes();
    ensure!(new.windows(mark.len()).any(|w| w == mark), "the download isn't version {version}");
    Ok(())
}

/// Puts the new version in place and has the app end, to be started again as that.
fn install(setup: &Setup, version: &str) -> Result<()> {
    let files = &setup.files;
    let _ = std::fs::remove_file(&files.previous);
    if std::fs::hard_link(&files.exe, &files.previous).is_err() {
        std::fs::copy(&files.exe, &files.previous)?;
    }
    std::fs::write(&files.unproven, version)?;
    let undo = || {
        let _ = std::fs::remove_file(&files.unproven);
        let _ = std::fs::remove_file(&files.staged);
    };
    let watcher = Command::new(&files.previous)
        .arg(WATCH)
        .arg(std::process::id().to_string())
        .arg(&files.exe)
        .arg(version)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    if let Err(err) = watcher.and_then(|_| std::fs::rename(&files.staged, &files.exe)) {
        undo();
        bail!("the new version can't be put in place: {err}");
    }
    tracing::info!("installed {version}, restarting");
    RELAUNCH.store(true, Ordering::Release);
    (setup.on_quit)();
    Ok(())
}

/// Run as the watcher (by [`install`]): stays until the new version works, or puts the
/// previous one back. False if this is a normal start.
pub fn watch() -> bool {
    let args: Vec<_> = std::env::args_os().collect();
    let [_, flag, pid, exe, version] = args.as_slice() else { return false };
    if flag != WATCH {
        return false;
    }
    let Some(pid) = pid.to_str().and_then(|p| p.parse::<i32>().ok()).filter(|p| *p > 1) else { return true };
    let files = Files::next_to(exe.into());
    // The app started this and keeps its process when it becomes the new version.
    // SAFETY: getppid has no preconditions.
    let running = || unsafe { libc::getppid() } == pid;
    let start = Instant::now();
    while files.unproven.exists() {
        if running() && start.elapsed() < GIVE_UP {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        for signal in [libc::SIGTERM, libc::SIGKILL] {
            let asked = Instant::now();
            while running() && asked.elapsed() < Duration::from_secs(5) {
                // SAFETY: our parent, still there, so the id is its own.
                unsafe { libc::kill(pid, signal) };
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        // Ending in good order just now, it may have said that it works after all.
        if files.unproven.exists() {
            put_back(&files, &version.to_string_lossy());
        }
        return true;
    }
    let _ = std::fs::remove_file(&files.previous);
    true
}

fn put_back(files: &Files, version: &str) {
    tracing::error!("version {version} didn't start: putting the previous one back");
    if let Err(err) = std::fs::rename(&files.previous, &files.exe) {
        tracing::error!("couldn't: {err}");
        return;
    }
    let _ = std::fs::write(&files.failed, version);
    let _ = std::fs::remove_file(&files.unproven);
    let started = Command::new(&files.exe).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0).spawn();
    if let Err(err) = started {
        tracing::error!("couldn't start it: {err}");
    }
    dialog::note("KVM", &format!("KVM {version} didn't start, so the previous version is back."));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    const FEED: &str = r#"<item><title>KVM 0.30.1</title>
        <sparkle:version>0.30.1</sparkle:version>
        <description><![CDATA[<ul><li>x</li></ul>]]></description>
        <enclosure url="https://example.com/a.tar.gz" sparkle:os="linux" sparkle:edSignature="c2ln" length="3"/>"#;

    #[test]
    fn reads_the_feed() {
        let feed = Feed::parse(FEED).unwrap();
        assert_eq!((feed.version.as_str(), feed.signature.as_str()), ("0.30.1", "c2ln"));
        assert_eq!(feed.url, "https://example.com/a.tar.gz");
        assert!(Feed::parse("<html>Not Found</html>").is_none());
        assert!(Feed::parse(&FEED.replace("0.30.1<", "latest<")).is_none());
        assert!(Feed::parse(&FEED.replace("edSignature", "other")).is_none());
    }

    #[test]
    fn compares_versions_as_numbers() {
        assert!(parse("0.30.0") > parse("0.9.12"));
        assert!(parse("1.0") > parse("0.99.99"));
        assert!(parse("0.0.0-dev").is_none());
    }

    #[test]
    fn takes_only_what_is_signed() {
        let encode = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let key = SigningKey::from_bytes(&[7; 32]);
        let public = encode(key.verifying_key().as_bytes());
        let signature = encode(&key.sign(b"archive").to_bytes());
        assert!(verify(b"archive", &signature, &public).is_ok());
        assert!(verify(b"Archive", &signature, &public).is_err());
        assert!(verify(b"archive", "", &public).is_err());
        let other = encode(SigningKey::from_bytes(&[8; 32]).verifying_key().as_bytes());
        assert!(verify(b"archive", &signature, &other).is_err());
    }

    /// The feed isn't signed: it could name an old, signed archive as a new version.
    #[test]
    fn takes_only_the_version_and_processor_it_should_be() {
        let exe = |machine: u8, version: &str| {
            let mut e = b"\x7fELF\x02\x01".to_vec();
            e.resize(18, 0);
            e.extend([machine, 0]);
            e.extend(format!("..{VERSION_MARK}{version};..").bytes());
            e
        };
        let current = exe(62, "0.29.0");
        assert!(check_executable(&exe(62, "0.30.1"), &current, "0.30.1").is_ok());
        assert!(check_executable(&exe(62, "0.24.5"), &current, "0.30.1").is_err());
        assert!(check_executable(&exe(183, "0.30.1"), &current, "0.30.1").is_err());
        assert!(check_executable(b"", &current, "0.30.1").is_err());
    }
}
