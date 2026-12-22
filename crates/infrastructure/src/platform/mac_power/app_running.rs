//! Snapshot of running macOS apps and window titles: `NSWorkspace.runningApplications` +
//! `CGWindowListCopyWindowInfo`
//! read-only collection, parsing and pure function matching.
//!
//! Design trade-offs:
//! - no ObjC binding dependency is added; a single read-only JXA (`osascript -l JavaScript`)
//!   collects both
//!   `NSWorkspace.sharedWorkspace.runningApplications` (getting `bundleURL`/`executableURL`/`pid`
//!   exactly)
//!   and `CGWindowListCopyWindowInfo` (visible window titles at the normal level `layer == 0`),
//!   keeping `ps` as the degraded fallback;
//! - parsing and matching are all pure functions, unit testable with fake JSON / fake snapshots on
//!   any platform;
//! - matching rule: the process `bundle_path` equals the `.app` path, or `command` starts with
//!   `<app>/Contents/MacOS/`
//!   (so separate Helpers are not mistaken for the main app);
//! - window titles are bound by the macOS screen recording permission, and without authorization
//!   `window_titles` is empty while `is_running` is still
//!   given accurately by `NSWorkspace.runningApplications`; external commands have timeout
//!   protection and degrade to an empty snapshot on failure.
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::{process::Command, sync::mpsc, thread, time::Duration};

use serde::Deserialize;

/// Maximum number of window titles kept per app.
pub const MAX_WINDOW_TITLES_PER_APP: usize = 8;

/// Maximum wait time of external read-only collection commands.
#[cfg(target_os = "macos")]
const SNAPSHOT_COMMAND_TIMEOUT: Duration = Duration::from_secs(3);

/// Queries both `NSWorkspace.runningApplications` and `CGWindowListCopyWindowInfo` (visible layer 0
/// windows) through JXA.
#[cfg(target_os = "macos")]
const RUNNING_APPS_AND_WINDOWS_JXA: &str = r#"ObjC.import('AppKit');
ObjC.import('CoreGraphics');
var running = ObjC.unwrap($.NSWorkspace.sharedWorkspace.runningApplications).map(function (a) {
  var b = a.bundleURL;
  var e = a.executableURL;
  return {
    pid: a.processIdentifier,
    bundle_path: b && b.path ? ObjC.unwrap(b.path) : null,
    command: e && e.path ? ObjC.unwrap(e.path) : ""
  };
});
var raw = $.CGWindowListCopyWindowInfo($.kCGWindowListOptionOnScreenOnly | $.kCGWindowListExcludeDesktopElements, 0);
var list = ObjC.deepUnwrap(ObjC.castRefToObject(raw)) || [];
var windows = list.filter(function (w) { return w.kCGWindowLayer === 0 && w.kCGWindowName; }).map(function (w) {
  return { pid: w.kCGWindowOwnerPID, name: w.kCGWindowName };
});
JSON.stringify({ processes: running, windows: windows });"#;

/// Snapshot entry of a running macOS app process (supporting `bundle_path` and `command` from
/// `NSWorkspace.runningApplications`).
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
pub struct MacProcess {
    pub pid: u32,
    #[serde(default)]
    pub bundle_path: Option<String>,
    #[serde(default)]
    pub command: String,
}

/// A window visible on screen (the owning process pid and title).
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
pub struct MacWindow {
    pub pid: u32,
    #[serde(rename = "name")]
    pub title: String,
}

/// macOS running state snapshot (list of running processes + list of visible window titles).
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize)]
pub struct MacRunningSnapshot {
    #[serde(default)]
    pub processes: Vec<MacProcess>,
    #[serde(default)]
    pub windows: Vec<MacWindow>,
}

/// Parses the degraded `ps -axo pid=,comm=` output (`pid command-path` per line), ignoring
/// unparsable lines.
pub fn parse_ps_output(output: &str) -> Vec<MacProcess> {
    output
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            let (pid_text, command) = trimmed.split_once(char::is_whitespace)?;
            let command = command.trim();
            (!command.is_empty()).then_some(())?;
            Some(MacProcess {
                pid: pid_text.parse().ok()?,
                bundle_path: None,
                command: command.to_owned(),
            })
        })
        .collect()
}

/// Parses the full snapshot JSON (`{ processes, windows }`) output by JXA; illegal JSON returns an
/// empty snapshot, and blank window titles are cleaned up.
pub fn parse_running_snapshot_json(json: &str) -> MacRunningSnapshot {
    let mut snapshot = serde_json::from_str::<MacRunningSnapshot>(json.trim()).unwrap_or_default();
    snapshot.windows = sanitize_windows(snapshot.windows);
    snapshot
}

/// Parses the plain window JSON array output by JXA; illegal JSON returns an empty list, and
/// entries with empty titles are dropped.
pub fn parse_window_list_json(json: &str) -> Vec<MacWindow> {
    let raw = serde_json::from_str::<Vec<MacWindow>>(json.trim()).unwrap_or_default();
    sanitize_windows(raw)
}

/// Trims leading and trailing whitespace of window titles and filters out empty titles.
fn sanitize_windows(windows: Vec<MacWindow>) -> Vec<MacWindow> {
    windows
        .into_iter()
        .filter_map(|window| {
            let title = window.title.trim().to_owned();
            (!title.is_empty()).then_some(MacWindow {
                pid: window.pid,
                title,
            })
        })
        .collect()
}

/// Returns whether a process belongs to the given `.app` bundle: matching `bundle_path` first, then
/// the `<app>/Contents/MacOS/` main executable path.
pub fn process_belongs_to_app(process: &MacProcess, app_path: &str) -> bool {
    let app = app_path.trim_end_matches('/');
    if app.is_empty() {
        return false;
    }
    if let Some(bundle) = &process.bundle_path
        && bundle.trim_end_matches('/').eq_ignore_ascii_case(app)
    {
        return true;
    }
    process
        .command
        .strip_prefix(app)
        .is_some_and(|rest| rest.starts_with("/Contents/MacOS/"))
}

/// Matches the given `.app` in the snapshot: returns (whether it is running, deduplicated and
/// capped window titles).
pub fn match_running_app(app_path: &str, snapshot: &MacRunningSnapshot) -> (bool, Vec<String>) {
    let pids: Vec<u32> = snapshot
        .processes
        .iter()
        .filter(|process| process_belongs_to_app(process, app_path))
        .map(|process| process.pid)
        .collect();
    if pids.is_empty() {
        return (false, Vec::new());
    }
    let mut titles: Vec<String> = Vec::new();
    for window in &snapshot.windows {
        if titles.len() >= MAX_WINDOW_TITLES_PER_APP {
            break;
        }
        if pids.contains(&window.pid) && !titles.contains(&window.title) {
            titles.push(window.title.clone());
        }
    }
    (true, titles)
}

/// Collects the current macOS running app snapshot: prefers one JXA collection of
/// `NSWorkspace.runningApplications` + the window list,
/// degrading to `ps` to fill in running processes on failure; returns an empty snapshot on
/// non-macOS platforms.
pub fn collect_running_snapshot() -> MacRunningSnapshot {
    #[cfg(target_os = "macos")]
    {
        if let Some(out) = run_with_timeout(
            "osascript",
            &["-l", "JavaScript", "-e", RUNNING_APPS_AND_WINDOWS_JXA],
        ) {
            let snapshot = parse_running_snapshot_json(&out);
            if !snapshot.processes.is_empty() || !snapshot.windows.is_empty() {
                return snapshot;
            }
        }
        let processes = run_with_timeout("ps", &["-axo", "pid=,comm="])
            .map(|out| parse_ps_output(&out))
            .unwrap_or_default();
        MacRunningSnapshot {
            processes,
            windows: Vec::new(),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        MacRunningSnapshot::default()
    }
}

/// Runs a read-only system command on a separate thread and waits for stdout with a time limit;
/// returns `None` on timeout, failure or a non-zero exit.
#[cfg(target_os = "macos")]
fn run_with_timeout(program: &'static str, args: &[&str]) -> Option<String> {
    let owned_args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let output = Command::new(program).args(&owned_args).output().ok();
        let _ = tx.send(output);
    });
    let output = rx.recv_timeout(SNAPSHOT_COMMAND_TIMEOUT).ok()??;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}
