//! Locking the screen.

/// Locks the screen now.
pub fn lock() {
    let _ = std::process::Command::new("loginctl").arg("lock-session").spawn();
}
