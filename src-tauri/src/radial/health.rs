//! Keeping the ring alive however long the Mac has been running.
//!
//! The ring is a web page in a window that is hidden almost all the time, and macOS treats hidden
//! web pages as fair game: WebKit suspends their process after a few seconds, and under memory
//! pressure (or after sleep) the system may end that process altogether. A suspended page answers
//! the shortcut late; a page whose process is gone never answers at all, so the shortcut seemed
//! dead until Toolbox was restarted. Every layer here exists to make that impossible:
//!
//! 1. **No suspension.** The ring's web view runs with `inactiveSchedulingPolicy = none`
//!    (macOS 14+), so its JavaScript is awake when the shortcut fires. It is idle React: free.
//! 2. **Reload when the process dies.** WebKit reports a terminated web process; the page is
//!    reloaded at once (`lib.rs` wires Tauri's hook to [`web_process_terminated`]).
//! 3. **Every open is acknowledged.** The page answers `radial://open` straight away
//!    (`radial_ack`). No answer in time means the page is dead or hung: it is reloaded and, being
//!    the session that is still pending, picks the open back up by itself (`radial_last_open`).
//! 4. **Checked while idle.** Every few minutes, and whenever the Mac wakes or the screen is
//!    unlocked, the hidden page is pinged; one that does not answer is reloaded before anyone
//!    needs it. Waking also re-registers the global shortcuts.
//!
//! What happens is written to `~/Library/Logs/Toolbox/radial.log`, so a failure can be traced.

use super::{window, STATE};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

/// The last session the page said it received.
static ACKED: AtomicU64 = AtomicU64::new(0);
/// Ping bookkeeping: the last nonce sent and the last one answered.
static PINGED: AtomicU64 = AtomicU64::new(0);
static PONGED: AtomicU64 = AtomicU64::new(0);
/// Reloads done by this process, for the log.
static RELOADS: AtomicU64 = AtomicU64::new(0);

/// How long a page has to say it received an open before it counts as dead.
pub const ACK_LIMIT: Duration = Duration::from_millis(1200);
/// How long a reloaded page has to pick the pending open back up.
const HEAL_LIMIT: Duration = Duration::from_secs(8);
/// How long an idle page has to answer a ping.
const PONG_LIMIT: Duration = Duration::from_secs(4);
/// How often the hidden page is checked when nothing else happens.
const IDLE_CHECK_EVERY: Duration = Duration::from_secs(5 * 60);

// ------------------------------------------------------------------ log

fn log_path() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|h| h.join("Library/Logs/Toolbox/radial.log"))
}

/// Append one line to the radial log. Never fails loudly; trims the file when it grows.
pub fn note(message: &str) {
    let Some(path) = log_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 512 * 1024) {
        let _ = std::fs::rename(&path, path.with_extension("old.log"));
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let stamp = chrono_like_now();
        let _ = writeln!(file, "{stamp} [{}] {message}", std::process::id());
    }
}

/// `2026-11-29 10:04:23` in local time, without pulling in a date crate.
fn chrono_like_now() -> String {
    let out = std::process::Command::new("/bin/date").arg("+%Y-%m-%d %H:%M:%S").output();
    out.ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("t+{}ms", crate::types::now_ms()))
}

// ------------------------------------------------------------------ acknowledgements

/// The page received `session` (`radial_ack`).
pub fn acknowledge(session: u64) {
    ACKED.fetch_max(session, Ordering::SeqCst);
}

pub fn pong(nonce: u64) {
    PONGED.fetch_max(nonce, Ordering::SeqCst);
}

fn acked(session: u64) -> bool {
    ACKED.load(Ordering::SeqCst) >= session
}

/// Wait up to `limit` for the page to acknowledge `session`.
pub fn wait_for_ack(session: u64, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if acked(session) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    acked(session)
}

fn session_pending(session: u64) -> bool {
    STATE.lock().map(|st| st.session == session && st.visible).unwrap_or(false)
}

// ------------------------------------------------------------------ healing

/// Reload the ring's page. Runs on the main thread; safe to call from anywhere.
pub fn reload(app: &AppHandle, why: &str) {
    let n = RELOADS.fetch_add(1, Ordering::SeqCst) + 1;
    note(&format!("reloading the ring page (#{n}): {why}"));
    window::mark_loading();
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(win) = handle.get_webview_window(window::LABEL) {
            if win.reload().is_err() {
                // A page that cannot even be reloaded is navigated afresh.
                let _ = win.eval("window.location.reload()");
            }
        }
    });
}

/// An open went unanswered: bring the page back and let it pick the open up again.
/// The window stays where it is (transparent) so the ring appears as soon as the page is back.
pub fn heal(app: &AppHandle, session: u64) {
    if !session_pending(session) {
        return;
    }
    if let Ok(mut st) = STATE.lock() {
        st.healing = true;
    }
    reload(app, &format!("open #{session} was not acknowledged"));
    let app = app.clone();
    std::thread::spawn(move || {
        let ok = wait_for_ack(session, HEAL_LIMIT);
        if let Ok(mut st) = STATE.lock() {
            st.healing = false;
        }
        if ok {
            note(&format!("open #{session} picked up after the reload"));
            return;
        }
        note(&format!("open #{session} still unanswered after the reload; closing it"));
        if session_pending(session) {
            window::hide(&app, true);
        }
    });
}

/// WebKit ended the page's process (memory pressure, a crash): reload whatever window it was.
pub fn web_process_terminated(webview: &tauri::Webview) {
    let label = webview.label().to_string();
    note(&format!("web content process of '{label}' terminated"));
    if label == window::LABEL {
        reload(&webview.app_handle().clone(), "its web process was terminated");
    } else {
        let _ = webview.reload();
    }
}

/// Ping the hidden page and reload it if it does not answer. Skipped while the ring is up.
pub fn check(app: &AppHandle, why: &'static str) {
    let busy = STATE.lock().map(|st| st.visible || st.healing).unwrap_or(true);
    if busy || !window::is_ready() {
        return;
    }
    let nonce = PINGED.fetch_add(1, Ordering::SeqCst) + 1;
    let _ = app.emit_to(window::LABEL, "radial://ping", serde_json::json!({ "nonce": nonce }));
    let app = app.clone();
    std::thread::spawn(move || {
        let until = Instant::now() + PONG_LIMIT;
        while Instant::now() < until {
            if PONGED.load(Ordering::SeqCst) >= nonce {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let still_idle = STATE.lock().map(|st| !st.visible && !st.healing).unwrap_or(false);
        if still_idle && PONGED.load(Ordering::SeqCst) < nonce {
            reload(&app, &format!("no answer to a ping ({why})"));
        }
    });
}

// ------------------------------------------------------------------ setup

/// Keep the ring's web process running while the window is hidden (macOS 14+).
fn keep_page_awake(app: &AppHandle) {
    let Some(win) = app.get_webview_window(window::LABEL) else { return };
    let _ = win.with_webview(|webview| unsafe {
        use objc2::rc::Retained;
        use objc2::runtime::AnyObject;
        use objc2::{msg_send, sel};
        let Some(view) = (webview.inner() as *mut AnyObject).as_ref() else { return };
        let config: Option<Retained<AnyObject>> = msg_send![view, configuration];
        let Some(config) = config else { return };
        let prefs: Option<Retained<AnyObject>> = msg_send![&*config, preferences];
        let Some(prefs) = prefs else { return };
        let supported: bool = msg_send![&*prefs, respondsToSelector: sel!(setInactiveSchedulingPolicy:)];
        if supported {
            // WKInactiveSchedulingPolicyNone
            let _: () = msg_send![&*prefs, setInactiveSchedulingPolicy: 2isize];
        }
    });
}

/// Re-register the shortcuts and check the page when the Mac wakes or the user comes back.
fn watch_wake(app: &AppHandle) {
    use block2::RcBlock;
    use objc2_app_kit::{
        NSWorkspace, NSWorkspaceDidWakeNotification, NSWorkspaceScreensDidWakeNotification,
        NSWorkspaceSessionDidBecomeActiveNotification,
    };
    use objc2_foundation::NSNotification;
    use std::ptr::NonNull;

    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    let names = unsafe {
        [
            (NSWorkspaceDidWakeNotification, "the Mac woke up"),
            (NSWorkspaceScreensDidWakeNotification, "the screens woke up"),
            (NSWorkspaceSessionDidBecomeActiveNotification, "the user session became active"),
        ]
    };
    for (name, why) in names {
        let handle = app.clone();
        let block = RcBlock::new(move |_note: NonNull<NSNotification>| {
            note(&format!("{why}: re-registering shortcuts"));
            super::reconcile(&handle);
            // Give the system a moment to settle before pinging.
            let later = handle.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                check(&later, why);
            });
        });
        let token = unsafe { center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block) };
        // The observer lives as long as the app.
        std::mem::forget(token);
    }
}

/// Start every layer. Main thread, once, after the ring window exists.
pub fn start(app: &AppHandle) {
    note(&format!("Toolbox {} started", app.package_info().version));
    keep_page_awake(app);
    watch_wake(app);
    let app = app.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(IDLE_CHECK_EVERY);
        check(&app, "routine check");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledgements_only_move_forward() {
        acknowledge(5);
        acknowledge(3);
        assert!(acked(5));
        assert!(acked(4));
        assert!(!acked(6));
        assert!(wait_for_ack(5, Duration::from_millis(10)));
        assert!(!wait_for_ack(99, Duration::from_millis(30)));
    }
}
