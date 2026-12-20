//! Shrinkr — Dioxus desktop frontend.
//! shadcn-style dark UI from vendored rust-ui components + Tailwind.
//! Backend + orchestration live in `shrinkr-core` / `jobs`.
//! Threading rule: worker threads only send `JobMsg`; the UI-thread
//! coroutine applies them to the (unsync) state signal.

// This is a GUI app: never own a console window on Windows, in any build
// profile. Without this, launching the .exe pops up a terminal that owns
// the process (closing it kills the app). All diagnostics live in the
// in-app Log panel, so nothing is lost by detaching.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod close_guard;
mod components;
mod dialog;
mod jobs;
mod persist;
mod state;
mod views;

use dioxus::html::{DragEvent, HasFileData};
use dioxus::prelude::*;
use futures_channel::mpsc::{UnboundedReceiver, UnboundedSender};
use futures_util::StreamExt;
use jobs::JobMsg;
use shrinkr_core::pipeline::{preflight_auto_with, Preflight, VideoBackend};
use state::AppState;
use std::collections::HashSet;
use std::sync::{atomic::AtomicBool, Arc};

/// 64x64 RGBA dump of assets/icons/icon.png; decoded at compile time to
/// avoid pulling in an image codec just for the window icon.
const APP_ICON_RGBA: &[u8] = include_bytes!("../assets/icons/icon_64.rgba");

fn app_icon() -> dioxus::desktop::tao::window::Icon {
    dioxus::desktop::tao::window::Icon::from_rgba(APP_ICON_RGBA.to_vec(), 64, 64)
        .expect("bundled window icon has valid dimensions")
}

fn main() {
    // A panic in a Dioxus event/coroutine takes the window down with it,
    // and the log panel is memory-only — so record panics (with a
    // backtrace when the build carries one) in the on-disk log before the
    // process dies. This is what makes "it just closes, no logs" diagnosable.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // The debounced saver may still be sleeping on the user's last
        // change; keep it before the process goes down. (Also drains the
        // log writer's queue.)
        crate::persist::flush();
        let bt = std::backtrace::Backtrace::force_capture();
        shrinkr_core::log::to_file(&format!("PANIC: {info}\n{bt}"));
        // The panic line above was only queued: force it onto the disk
        // before the default hook tears the process down.
        shrinkr_core::log::flush();
        default_hook(info);
    }));
    if let Some(path) = shrinkr_core::log::log_file() {
        shrinkr_core::log::to_file(&format!(
            "--- Shrinkr {} starting (log: {}) ---",
            env!("CARGO_PKG_VERSION"),
            path.display()
        ));
    }
    // Recover gigabytes a crashed run can leave behind (staged outputs are
    // full-size and Windows never cleans them up); background so startup
    // never waits on disk deletes.
    std::thread::spawn(shrinkr_core::ffmpeg::sweep_stale_work_roots);
    // NOTE: dioxus-desktop forces always-on-top in DEBUG builds unless told
    // otherwise ("so we can see it while we work"). A shrink tool that pins
    // itself above file dialogs is unusable, so spell out a normal window.
    use dioxus::desktop::{Config, LogicalSize, WindowBuilder};
    let config = Config::new().with_window(
        WindowBuilder::new()
            .with_title("Shrinkr")
            .with_window_icon(Some(app_icon()))
            .with_inner_size(LogicalSize::new(1280.0, 900.0))
            .with_min_inner_size(LogicalSize::new(1024.0, 700.0))
            .with_decorations(true)
            .with_always_on_top(false),
    );
    // Dioxus adds a placeholder Window/Edit/Help menu bar with nothing
    // Shrinkr-specific in it. macOS keeps it: there the Edit menu is what
    // routes Cmd+C/V into the webview's text fields.
    #[cfg(not(target_os = "macos"))]
    let config = config.with_menu(None);
    #[cfg(target_os = "windows")]
    let config = match webview_data_dir() {
        Some(dir) => config.with_data_directory(dir),
        None => config,
    };
    // The desktop event loop calls `process::exit` when it ends, so this
    // call never returns; the last-used settings are written by the
    // close/`LoopDestroyed` event handler in `App`.
    dioxus::LaunchBuilder::desktop()
        .with_cfg(config)
        .launch(App);
}

/// WebView2 keeps its profile in a user-data directory. A profile left by an
/// older runtime, an elevated run, or a sandboxed run can make controller
/// creation fail with `ERROR_BUSY`; Dioxus then waits forever for a window
/// that never appears. Use a fresh, versioned profile for every launch and
/// fall back to the temp directory (then the executable's directory) if the
/// preferred location isn't writable.
#[cfg(target_os = "windows")]
fn webview_data_dir() -> Option<std::path::PathBuf> {
    let version = webview2_runtime_version().unwrap_or_else(|| "unknown".to_string());
    // A fresh profile per launch means a stale lock or crashed WebView2
    // process can never leave the next launch waiting forever.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let unique = format!("shrinkr-webview-{version}-{}-{stamp}", std::process::id());

    let mut bases = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        bases.push(std::path::PathBuf::from(local));
    }
    bases.push(std::env::temp_dir());
    let exe_base = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|p| p.to_path_buf()));

    let mut chosen = None;
    for base in &bases {
        let dir = base.join(&unique);
        if writable_dir(&dir) {
            chosen = Some(dir);
            break;
        }
    }
    let dir = chosen?;
    if let Some(exe_base) = exe_base {
        bases.push(exe_base);
    }
    // Every launch leaves a profile behind and each is tens of megabytes,
    // so the sweep runs against every candidate base (a previous launch
    // may have fallen back to a different one), in the background so
    // startup never waits on a multi-hundred-MB delete.
    let sweep_dir = dir.clone();
    std::thread::spawn(move || {
        for base in &bases {
            cleanup_old_webview_profiles(base, &sweep_dir);
        }
    });
    Some(dir)
}

/// Best-effort cleanup: every earlier launch leaves a WebView2 profile
/// behind and each is tens of megabytes, so anything older than an hour
/// is removed. The age floor spares a concurrently running instance's
/// profile; files still locked by a live webview simply fail the delete
/// and stay for the next sweep.
#[cfg(target_os = "windows")]
fn cleanup_old_webview_profiles(base: &std::path::Path, current: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path == current || !name.starts_with("shrinkr-webview-") {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .map(|age| age.as_secs() > 60 * 60)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// Installed WebView2 runtime version, used to version its profile directory.
#[cfg(target_os = "windows")]
fn webview2_runtime_version() -> Option<String> {
    let mut roots = Vec::new();
    for key in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(base) = std::env::var_os(key) {
            roots.push(std::path::PathBuf::from(base).join(r"Microsoft\EdgeWebView\Application"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        roots.push(std::path::PathBuf::from(local).join(r"Microsoft\EdgeWebView\Application"));
    }

    let mut versions = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.chars().next().is_some_and(|c| c.is_ascii_digit())
                && path.join("msedgewebview2.exe").is_file()
            {
                versions.push(name);
            }
        }
    }
    versions.sort_by_key(|v| {
        v.split('.')
            .map(|part| part.parse::<u32>().unwrap_or(0))
            .collect::<Vec<_>>()
    });
    versions.pop()
}

#[cfg(target_os = "windows")]
fn writable_dir(dir: &std::path::Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".write-test-{}", std::process::id()));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// Styles are inlined (rather than linked as manganis assets) so the
/// window is styled even without the `dx` asset server. Rebuild
/// `assets/tailwind.css` with the Tailwind CLI after markup changes —
/// the new output is picked up automatically at the next `cargo build`.
const TAILWIND_CSS: &str = include_str!("../assets/tailwind.css");
const SLIDER_CSS: &str = include_str!("../assets/slider.css");

#[component]
fn App() -> Element {
    // Load the persisted state once, before the first render (file reads,
    // not subprocesses — cheap enough for the first paint to stay fast).
    // Both loads happen in hooks: the disk is touched on the first render
    // only, not on every re-render this component goes through.
    let restored_queue = use_hook(persist::load_queue);
    let queue_for_initial = restored_queue.clone();
    let mut state = use_signal(move || {
        let mut initial = AppState::default();
        if let Some(saved) = persist::load() {
            saved.apply(&mut initial);
        }
        // The history count is NOT loaded here: counting means parsing
        // the whole `history.json` (potentially ~1 MB / 5,000 entries),
        // which used to sit on the first paint's critical path. The
        // warmup worker delivers it via JobMsg::HistoryCount.
        if let Some(snapshot) = &queue_for_initial {
            initial.queue_restoring = true;
            initial.push_log(format!(
                "Restoring {} unfinished file(s) from the previous session.",
                snapshot.file_count()
            ));
        }
        initial
    });
    use_context_provider(|| state);
    let pump = use_coroutine(move |mut rx: UnboundedReceiver<JobMsg>| async move {
        while let Some(m) = rx.next().await {
            // The close-guard answer needs the window handle (UI thread
            // only) — resolve it here, never inside apply_msg.
            if let JobMsg::CloseGuardResolved { quit } = m {
                let ctx = dioxus::desktop::window();
                use dioxus::desktop::WindowCloseBehaviour;
                if quit {
                    // The settings saver is debounced; closing right
                    // after a change must still keep that change.
                    persist::flush();
                    ctx.set_close_behavior(WindowCloseBehaviour::WindowCloses);
                    ctx.close();
                } else {
                    // Keep "hide while busy" active; just bring the
                    // window back from the close attempt.
                    ctx.window.set_visible(true);
                }
                continue;
            }
            jobs::apply_msg(&mut state, m);
        }
    });
    // Stored sender lets job handlers start chained batches on ExecDone.
    state.write().job_tx = Some(pump.tx());
    // Restore the unfinished queue written by the previous session. The
    // saved settings are already applied above; the queue snapshot keeps
    // its own per-segment settings, so a resume runs exactly what was
    // queued even if the sidebar knobs changed since.
    let mut restore_started = use_signal(|| false);
    use_effect(move || {
        if !restore_started() {
            restore_started.set(true);
            if let Some(snapshot) = restored_queue.clone() {
                crate::jobs::start_queue_restore(pump.tx(), snapshot);
            }
        }
    });
    // One silent update check shortly after launch (worker reports back
    // via JobMsg::UpdateChecked; result lands in the Header + Log).
    let mut auto_checked = use_signal(|| false);
    use_effect(move || {
        if !auto_checked() {
            auto_checked.set(true);
            state.write().update_checking = true;
            let tx = pump.tx();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(3));
                crate::jobs::start_update_check(tx, env!("CARGO_PKG_VERSION").to_string());
            });
        }
    });
    // Startup warmup, off the UI thread: tool probes + GPU/convert
    // capability detection used to run synchronously during the first
    // render and froze the window for seconds (a hung driver: up to 80).
    let mut warmed = use_signal(|| false);
    use_effect(move || {
        if !warmed() {
            warmed.set(true);
            let tx = pump.tx();
            crate::jobs::start_warmup(tx.clone());
            persist::spawn_saver();
            // Paths handed to the executable (files dropped onto its icon,
            // "Open with", a shortcut's arguments) join the Shrink selection
            // exactly like a window drop.
            let launch_paths: Vec<std::path::PathBuf> = std::env::args_os()
                .skip(1)
                .map(std::path::PathBuf::from)
                .filter(|p| p.exists())
                .collect();
            if !launch_paths.is_empty() {
                let _ = tx.unbounded_send(JobMsg::TargetsAdded(launch_paths));
            }
        }
    });
    // Close guard: mirror "anything running" into the static the
    // window-proc / event-handler paths read, and on non-Windows flip
    // dioxus' close behaviour to hide-while-busy (the dialog resolution
    // runs through the pump above). Windows intercepts WM_CLOSE natively
    // and needs no behaviour flip.
    use_effect(move || {
        let s = state.read();
        let busy =
            s.executing || s.convert_executing || s.optimize_executing || s.update_installing;
        drop(s);
        close_guard::set_busy(busy);
        #[cfg(not(target_os = "windows"))]
        {
            let ctx = dioxus::desktop::window();
            use dioxus::desktop::WindowCloseBehaviour;
            ctx.set_close_behavior(if busy {
                WindowCloseBehaviour::WindowHides
            } else {
                WindowCloseBehaviour::WindowCloses
            });
        }
    });
    // Every platform: a close request is the last moment the live state
    // is readable, so snapshot the settings and write them before the
    // window can go away. `LoopDestroyed` is the final event before tao
    // calls `process::exit` (desktop `launch` never returns), which is
    // the last chance to persist. This is what guarantees "I picked it,
    // closed it, and it is still there on the next launch": the
    // background saver is debounced and the settings effect can still be
    // a frame behind.
    //
    // macOS/Linux also ask here before closing a busy app: tao's close
    // request can't be prevented synchronously, so the "hide while busy"
    // behaviour set above keeps the window alive until the pump receives
    // the answer.
    {
        use dioxus::desktop::tao::event::{Event, WindowEvent};
        let s = state;
        #[cfg(not(target_os = "windows"))]
        let tx = pump.tx();
        dioxus::desktop::use_wry_event_handler(move |event, _target| match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested { .. },
                ..
            } => {
                // peek: the event handler is not a reactive context, and a
                // close must not register the whole state as a dependency.
                persist::offer(persist::collect(&s.peek()));
                persist::flush();
                #[cfg(not(target_os = "windows"))]
                if close_guard::should_intercept() {
                    close_guard::spawn_confirm_dialog(tx.clone());
                }
            }
            // The close request already snapshotted the live state; this
            // only makes sure the (debounced) write has happened before
            // tao replaces the process.
            Event::LoopDestroyed => persist::flush(),
            _ => {}
        });
    }
    // Windows-only: intercept the main window's WM_CLOSE while busy.
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::HasWindowHandle;
        let ctx = dioxus::desktop::window();
        let hwnd = ctx
            .window
            .window_handle()
            .ok()
            .and_then(|h| match h.as_raw() {
                raw_window_handle::RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                _ => None,
            });
        if let Some(hwnd) = hwnd {
            close_guard::install(hwnd);
        }
    }
    // Settings saver: every state change refreshes the pending snapshot;
    // the background thread writes at most once per second. Collecting
    // ~25 small fields per message is far cheaper than the render it
    // rides on.
    use_effect(move || {
        let snapshot = persist::collect(&state.read());
        persist::offer(snapshot);
    });
    let page = use_signal(|| views::Page::Shrink);
    let activity_open = use_signal(|| false);
    rsx! {
        style { dangerous_inner_html: TAILWIND_CSS }
        style { dangerous_inner_html: SLIDER_CSS }
        div { class: "dark flex h-screen w-screen overflow-hidden bg-background text-foreground",
            views::shell::NavRail { page }
            div { class: "flex min-w-0 flex-1 flex-col",
                views::shell::ToolsBanner {}
                // Only the visible page renders: progress ticks re-render
                // one page, not four.
                {match page() {
                    views::Page::Shrink => rsx! { views::shrink::ShrinkPage {} },
                    views::Page::Convert => rsx! { views::convert::ConvertPage {} },
                    views::Page::Optimize => rsx! { views::optimize::OptimizePage {} },
                    views::Page::History => rsx! { views::history::HistoryPage {} },
                }}
                views::shell::Activity { open: activity_open }
            }
        }
    }
}

/// Pump sender for click handlers. Read from state (set once by App)
/// instead of resolving the coroutine hook: calling a hook from inside an
/// event closure silently grew a hook slot per click.
fn pump_tx(state: &Signal<AppState>) -> UnboundedSender<JobMsg> {
    state
        .read()
        .job_tx
        .clone()
        .expect("pump sender is set once App mounts")
}

/// OS file-drop paths from an HTML5 drop event. On desktop the webview
/// synthesises the drop with real disk paths (see dioxus-desktop's
/// file-drop handler), so this covers Explorer/Finder drops on all OSes.
fn dropped_paths(evt: &DragEvent) -> Vec<std::path::PathBuf> {
    evt.data().files().into_iter().map(|f| f.path()).collect()
}

/// UI-thread part of "Download FFmpeg": flag + worker handoff.
fn fetch_clicked(mut state: Signal<AppState>) {
    state.write().ffmpeg_fetching = true;
    state.write().ffmpeg_fetch_pct = 0.0;
    state.write().push_log(
        "Downloading FFmpeg (bundled builds come from github.com/BtbN/FFmpeg-Builds)…".into(),
    );
    crate::jobs::start_ffmpeg_fetch(pump_tx(&state));
}

/// UI-thread part of "Check for updates": flag + worker handoff.
fn check_clicked(mut state: Signal<AppState>) {
    state.write().update_checking = true;
    state.write().update_error = None;
    crate::jobs::start_update_check(pump_tx(&state), env!("CARGO_PKG_VERSION").to_string());
}

/// UI-thread part of "Update": refuse while a batch runs (the running
/// exe is being replaced), otherwise flag + worker handoff.
fn update_clicked(mut state: Signal<AppState>) {
    {
        let s = state.read();
        if s.executing || s.convert_executing || s.optimize_executing {
            drop(s);
            state.write().push_log(
                "Update deferred — a batch is running. Wait for it to finish, then press Update again.".into(),
            );
            return;
        }
    }
    state.write().update_installing = true;
    state.write().update_error = None;
    state
        .write()
        .push_log("Downloading + installing update…".into());
    crate::jobs::start_update_install(pump_tx(&state), env!("CARGO_PKG_VERSION").to_string());
}

/// (codec, count, bytes) sorted by bytes desc.
fn sidebar_summary(s: &AppState) -> Vec<(String, usize, u64)> {
    use std::collections::HashMap;
    let mut by: HashMap<String, (usize, u64)> = HashMap::new();
    for f in &s.files {
        let e = by.entry(f.vcodec.clone()).or_insert((0, 0));
        e.0 += 1;
        e.1 += f.bytes;
    }
    let mut rows: Vec<_> = by.into_iter().map(|(c, (n, b))| (c, n, b)).collect();
    rows.sort_by_key(|(_, _, b)| std::cmp::Reverse(*b));
    rows
}

/// Library codec circle toggled: unchecked mutes the type — its files
/// grey out in the library and every queue gate drops them (Process,
/// mid-run Queue, mid-run staging). Files already passed to the queue
/// keep running; the mute governs what gets queued from now on.
fn toggle_codec(mut state: Signal<AppState>, codec: &str, on: bool) {
    let mut w = state.write();
    if on {
        w.muted_codecs.remove(codec);
    } else {
        w.muted_codecs.insert(codec.to_string());
    }
    let n = w.files.iter().filter(|f| f.vcodec == codec).count();
    if on {
        w.push_log(format!(
            "{codec} re-enabled — {n} file(s) back in the plan."
        ));
    } else {
        let mut line =
            format!("{codec} muted — {n} file(s) stay in the library and won't be queued.");
        if w.executing {
            line.push_str(" Files already queued keep running.");
        }
        w.push_log(line);
    }
}

/// Clear removes every file added to the selection: probed library rows,
/// paths still waiting behind a running scan, and mid-run staging. The
/// running batch and its waiting queue are snapshots of their own, so
/// they keep going, and the settings stay exactly as picked.
fn clear_clicked(mut state: Signal<AppState>) {
    let mut w = state.write();
    let dropped = w.clear_selection();
    let mut line = if dropped == 0 {
        "Selection cleared.".to_string()
    } else {
        format!("Cleared {dropped} file(s) from the selection.")
    };
    if w.executing {
        line.push_str(" The running batch and its queue keep going.");
    }
    w.push_log(line);
}

/// Mid-run manual queue: move the still-queueable library files behind
/// the running batch. Everything preflight can run on joins — including
/// below-threshold files, run with a warning; the no-gain guard keeps
/// their originals safe. The files encode with the running batch's
/// frozen settings.
fn queue_clicked(mut state: Signal<AppState>) {
    let s = state.read();
    // Belt and braces: the button only exists mid-run and is disabled
    // when nothing is addable.
    if !s.executing {
        return;
    }
    let idx = s.queueable();
    if idx.is_empty() {
        return;
    }
    let files: Vec<_> = idx.iter().map(|&i| s.files[i].clone()).collect();
    let Some(cfg) = s.exec_cfg.clone() else {
        return;
    };
    drop(s);
    let mut w = state.write();
    let added = files.len();
    w.pending.push(crate::state::PendingSegment {
        files,
        cfg,
        warn: true,
    });
    w.push_log(format!(
        "Queued {added} more file(s) behind the running batch - they start when it finishes, same settings (below-threshold files warn)."
    ));
    crate::persist::save_queue(&w);
}

/// Mid-run "Add to queue": commit the staged files — folders picked
/// while a batch runs and scanned into the library — behind that batch.
/// The click snapshots the settings: these files encode with exactly
/// what the sidebar holds at this moment (warn policy, so
/// below-threshold files the user deliberately staged run after all;
/// the no-gain guard keeps their originals safe).
fn add_staged_clicked(mut state: Signal<AppState>) {
    let s = state.read();
    // Belt and braces: the button only exists mid-run.
    if !s.executing || s.staged.is_empty() {
        return;
    }
    let extra_args = match shrinkr_core::ffmpeg::parse_extra_args(s.effective_extra_args()) {
        Ok(v) => v,
        Err(e) => {
            drop(s);
            state
                .write()
                .push_log(format!("ERROR: extra ffmpeg flags rejected: {e}"));
            return;
        }
    };
    let cfg = crate::state::ExecCfg {
        params: s.est_params(),
        keep_subs: s.effective_keep_subs(),
        parallel: s.parallel.clamp(1, 8),
        replace: s.replace,
        out_dir: if s.replace {
            None
        } else {
            s.shrink_out_dir.clone()
        },
        threshold: s.threshold(),
        threshold_policy: s.threshold_policy(),
        extra_args,
    };
    let files: Vec<_> = s.staged.clone();
    drop(s);
    let mut w = state.write();
    let added = files.len();
    w.pending.push(crate::state::PendingSegment {
        files,
        cfg,
        warn: true,
    });
    w.staged.clear();
    w.push_log(format!(
        "Queued {added} staged file(s) behind the running batch - they start when it finishes, with the picked settings (below-threshold files warn)."
    ));
    crate::persist::save_queue(&w);
}

fn process_clicked(mut state: Signal<AppState>, tx: UnboundedSender<JobMsg>) {
    let s = state.read();
    // One core run at a time: an optimize batch owns the workers until it
    // finishes (the Process button is hidden then, this is the guard).
    if s.optimize_executing || s.optimize_queued.is_some() {
        drop(s);
        state
            .write()
            .push_log("An optimize batch is waiting or running - wait for it to finish.".into());
        return;
    }
    // Adding files auto-scans; a batch must not snapshot a half-probed
    // selection (files still arriving would land in staging afterwards).
    if s.scanning || s.probing {
        drop(s);
        state
            .write()
            .push_log("Scan still running - wait for it to finish, then press Process.".into());
        return;
    }
    // A queue restored from the previous session owns the run until the
    // user resumes or discards it; otherwise Process would run the same
    // files out of the library and double-encode them.
    if !s.pending.is_empty() {
        drop(s);
        state
            .write()
            .push_log("A restored queue is waiting - press Resume queue or Discard first.".into());
        return;
    }
    let idx = s.eligible();
    if idx.is_empty() {
        let files = s.files.clone();
        let muted_set = s.muted_codecs.clone();
        let muted_n = s
            .files
            .iter()
            .filter(|f| s.muted_codecs.contains(&f.vcodec))
            .count();
        let p = s.est_params();
        let t = s.threshold();
        let policy = s.threshold_policy();
        let skip_efficient = s.skip_efficient;
        drop(s);
        let mut w = state.write();
        w.push_log("Process pressed but 0 files eligible — reasons:".into());
        if files.is_empty() {
            w.push_log("  (no probed files — add files first; they scan automatically)".into());
        }
        // Muted-codec files are not part of the run at all: their
        // threshold verdicts would just be noise here.
        for f in files
            .iter()
            .filter(|f| !muted_set.contains(&f.vcodec))
            .take(10)
        {
            if let Preflight::Skip { reason } = preflight_auto_with(f, &p, t, policy) {
                let name = f.path.file_name().and_then(|s| s.to_str()).unwrap_or("?");
                w.push_log(format!("  ✗ {}: {}", name, reason));
            }
        }
        if muted_n > 0 {
            w.push_log(format!(
                "  hint: {muted_n} file(s) are unchecked in the Library (codec muted) — tick the circle back on to include them."
            ));
        }
        let audio_only = p.backend == VideoBackend::CopyVideo && p.opus_bps.is_some();
        if audio_only {
            w.push_log(
                "  hint: audio-only passes skip only files without an audio track — everything else runs."
                    .into(),
            );
        } else if skip_efficient {
            w.push_log(
                "  hint: uncheck 'Skip already-efficient files' to queue low-gain files with a warning, or lower 'Min. saving %'."
                    .into(),
            );
        } else {
            w.push_log(
                "  hint: these files can't be shrunk even with the threshold off (see the reasons above)."
                    .into(),
            );
        }
        return;
    }
    let files: Vec<_> = idx.iter().map(|&i| s.files[i].clone()).collect();
    drop(s);
    start_batch(state, tx, files);
}

/// Re-run this run's failed files with the current settings. Failure is
/// technical (decode, disk, flags), not a threshold verdict, so there's
/// no preflight re-gate — the attempt either runs or fails again with a
/// fresh log line. The failed list restarts at what this retry produces.
fn retry_clicked(mut state: Signal<AppState>, tx: UnboundedSender<JobMsg>) {
    let s = state.read();
    // Belt and braces: the button only exists between runs.
    if s.executing {
        return;
    }
    if !s.pending.is_empty() {
        drop(s);
        state
            .write()
            .push_log("A restored queue is waiting - press Resume queue or Discard first.".into());
        return;
    }
    let files = s.retry_files().to_vec();
    drop(s);
    if files.is_empty() {
        return;
    }
    start_batch(state, tx, files);
}

/// Forget the processed-file ledger. Scans stop skipping files that were
/// handled before; the files themselves are untouched.
fn clear_history_clicked(mut state: Signal<AppState>) {
    crate::persist::clear_history();
    let mut w = state.write();
    w.history_count = 0;
    w.history_revision = w.history_revision.wrapping_add(1);
    w.push_log(
        "Cleared processed-file history - the next scan treats every file as a fresh input.".into(),
    );
}

/// Shared run entry for Process and Retry: ffmpeg sanity check, extra
/// flags parsed up front (typos fail in the log, not halfway through a
/// batch), a first-command echo, then the worker hand-off.
fn start_batch(
    mut state: Signal<AppState>,
    tx: UnboundedSender<JobMsg>,
    files: Vec<shrinkr_core::media::MediaFile>,
) {
    let s = state.read();
    let mut cfg = crate::state::ExecCfg {
        params: s.est_params(),
        keep_subs: s.effective_keep_subs(),
        parallel: s.parallel.clamp(1, 8),
        replace: s.replace,
        out_dir: if s.replace {
            None
        } else {
            s.shrink_out_dir.clone()
        },
        threshold: s.threshold(),
        threshold_policy: s.threshold_policy(),
        extra_args: Vec::new(),
    };
    // Parse the advanced flags now so typos fail fast with a log line,
    // not halfway through a batch.
    let extra_args = match shrinkr_core::ffmpeg::parse_extra_args(s.effective_extra_args()) {
        Ok(v) => v,
        Err(e) => {
            drop(s);
            state
                .write()
                .push_log(format!("ERROR: extra ffmpeg flags rejected: {e}"));
            return;
        }
    };
    drop(s);
    cfg.extra_args = extra_args;
    let _ = run_batch(state, tx, files, cfg);
}

/// Start one batch from an already-resolved settings snapshot. Process,
/// Retry and Resume all land here; the snapshot is stored as `exec_cfg`
/// so chained segments keep their queue-time settings, and the queue is
/// persisted immediately for crash recovery.
fn run_batch(
    mut state: Signal<AppState>,
    tx: UnboundedSender<JobMsg>,
    files: Vec<shrinkr_core::media::MediaFile>,
    cfg: crate::state::ExecCfg,
) -> bool {
    use shrinkr_core::ffmpeg::{build_args, command_line};
    use shrinkr_core::hw::caps;
    use shrinkr_core::pipeline::{plan_streams_with, select_levels_for_media};
    // No ffmpeg preflight here: the exec worker checks on its own thread
    // and reports through ExecError/ExecDone, so pressing Process never
    // blocks the UI thread on a process spawn.
    let params = cfg.params;
    let keep_subs = cfg.keep_subs;
    let parallel = cfg.parallel;
    let replace = cfg.replace;
    let out_dir = cfg.out_dir.clone();
    let threshold = cfg.threshold;
    let threshold_policy = cfg.threshold_policy;
    let extra_args = cfg.extra_args.clone();
    let first_cmd = files.first().and_then(|f0| {
        let params = params.for_media(f0);
        if shrinkr_core::images::is_shrinkable_image(&f0.path) {
            // Image jobs echo the image command; target ext comes from the plan.
            shrinkr_core::images::plan_image(f0, params.image_preserve_format)
                .ok()
                .map(|plan| {
                    if plan.encoder == "jpegtran" {
                        "jpegtran --optimize --progressive (lossless)".to_string()
                    } else {
                        command_line(&shrinkr_core::images::build_image_args(
                            f0,
                            &plan,
                            params.image_cq,
                            params.image_scale,
                            std::path::Path::new(&format!("<tmp>.{}", plan.target_ext)),
                        ))
                    }
                })
        } else {
            let levels = select_levels_for_media(params.backend, caps(), f0);
            levels.first().map(|l0| {
                let plan = plan_streams_with(
                    f0,
                    keep_subs,
                    params.opus_bps,
                    params.all_audio,
                    shrinkr_core::pipeline::forces_audio_reencode(params.backend, params.opus_bps),
                );
                let args = build_args(
                    f0,
                    *l0,
                    params.preset,
                    params.cq,
                    params.scale,
                    keep_subs,
                    std::path::Path::new("<tmp>.mkv"),
                    &plan,
                    &extra_args,
                    caps(),
                    if params.film_grain { 8 } else { 0 },
                );
                command_line(&args)
            })
        }
    });
    let cancel = Arc::new(AtomicBool::new(false));
    // A fresh run starts with an empty skip set; queue decisions from the
    // previous run don't leak into this one. Shared with the workers so a
    // mid-run Skip/✕ beats the queue.
    let skips = Arc::new(std::sync::Mutex::new(HashSet::new()));
    {
        let mut w = state.write();
        w.executing = true;
        w.exec_skips = Some(skips.clone());
        w.exec_items = files
            .iter()
            .map(|f| {
                crate::state::ExecItem::new(
                    f.path
                        .file_name()
                        .and_then(|x| x.to_str())
                        .unwrap_or("?")
                        .to_string(),
                    f.path.clone(),
                    f.res_label(),
                )
            })
            .collect();
        // Failure bookkeeping runs off this snapshot; a fresh run (Process
        // or Retry) restarts the failed list — retries re-fail into it.
        w.exec_files = files.clone();
        w.failed_files.clear();
        w.exec_total = files.len();
        w.exec_discarded = 0;
        w.cancel = Some(cancel.clone());
        w.exec_cfg = Some(cfg);
        w.push_log(format!(
            "Executing {} files via {:?}+{} cq{} …",
            files.len(),
            params.backend,
            params.preset.as_str(),
            params.cq
        ));
        if !extra_args.is_empty() {
            w.push_log(format!("extra flags: {}", extra_args.join(" ")));
        }
        if let Some(cmd) = first_cmd {
            w.push_log(format!("cmd[0]: {}", cmd));
        }
    }
    crate::jobs::start_exec(
        tx,
        files,
        params,
        keep_subs,
        parallel,
        replace,
        out_dir,
        threshold,
        threshold_policy,
        extra_args,
        cancel,
        skips,
    );
    let s = state.read();
    crate::persist::save_queue(&s);
    true
}

/// Resume the queue restored from `queue.json`: run the first segment
/// with its own settings snapshot; the remaining segments chain after it
/// through the normal `ExecDone` path.
fn resume_queue_clicked(mut state: Signal<AppState>, tx: UnboundedSender<JobMsg>) {
    let seg = {
        let mut w = state.write();
        if w.executing
            || w.optimize_executing
            || w.optimize_queued.is_some()
            || w.queue_restoring
            || w.pending.is_empty()
        {
            return;
        }
        w.pending.remove(0)
    };
    // Mid-run explicit queue additions run below-threshold files with a
    // warning; the persisted `warn` flag is what carries that decision.
    let mut cfg = seg.cfg.clone();
    if seg.warn {
        cfg.threshold_policy = shrinkr_core::pipeline::ThresholdPolicy::Warn;
    }
    if !run_batch(state, tx, seg.files.clone(), cfg) {
        // ffmpeg missing / failed hand-off: leave the queue intact.
        state.write().pending.insert(0, seg);
        let s = state.read();
        crate::persist::save_queue(&s);
    }
}

/// Throw away a restored queue (the files themselves stay untouched).
fn discard_restored(mut state: Signal<AppState>) {
    let mut w = state.write();
    let n = w.pending_len();
    if n == 0 {
        return;
    }
    w.pending.clear();
    crate::persist::save_queue(&w);
    w.push_log(format!("Discarded {n} restored queued file(s)."));
}

/// UI-thread part of Fit to size: parse the target + flags up front, then
/// hand the first eligible file to the solver worker. The solved value is
/// written back into the quality slider (batch runs reuse it).
fn solve_clicked(mut state: Signal<AppState>, tx: UnboundedSender<JobMsg>) {
    use shrinkr_core::target::parse_target;
    let s = state.read();
    if s.preserve_quality {
        drop(s);
        state
            .write()
            .push_log("Turn off Preserve quality to fit a target size.".into());
        return;
    }
    let spec = match parse_target(&s.target_text) {
        Ok(v) => v,
        Err(e) => {
            drop(s);
            state.write().push_log(format!("ERROR: bad target: {e}"));
            return;
        }
    };
    let idx = s.eligible();
    // Target solving drives the video encoder ladder; still images have
    // no CRF to solve (their quality is the same CQ slider).
    let Some(vi) = idx
        .iter()
        .copied()
        .find(|&i| !shrinkr_core::images::is_shrinkable_image(&s.files[i].path))
    else {
        drop(s);
        state.write().push_log(
            "Fit to size is video-only — no eligible video in the plan (images don't take a CRF)."
                .into(),
        );
        return;
    };
    let f = s.files[vi].clone();
    let fname = f
        .path
        .file_name()
        .and_then(|x| x.to_str())
        .unwrap_or("?")
        .to_string();
    let params = s.est_params();
    let keep_subs = s.effective_keep_subs();
    let extra_args = match shrinkr_core::ffmpeg::parse_extra_args(s.effective_extra_args()) {
        Ok(v) => v,
        Err(e) => {
            drop(s);
            state
                .write()
                .push_log(format!("ERROR: extra ffmpeg flags rejected: {e}"));
            return;
        }
    };
    drop(s);
    // The solver used to be uncancellable: a multi-hour SVT solve could
    // only be stopped by killing the process (orphaning ffmpeg children
    // and temp files). The cancel handle is shared with every probe
    // encode, so the Cancel button kills the in-flight one and no further
    // rounds start.
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut w = state.write();
        w.target_solving = true;
        w.target_cancel = Some(cancel.clone());
        w.push_log(format!(
            "Target solve on {fname}: aiming {} with {:?} …",
            spec.describe(),
            params.backend
        ));
    }
    crate::jobs::start_target_solve(
        tx,
        f,
        params.backend,
        params.preset,
        params.cq,
        params.scale,
        keep_subs,
        extra_args,
        params.opus_bps,
        params.all_audio,
        params.film_grain,
        spec,
        cancel,
    );
}

/// UI-thread part of Convert: eligibility gate, then worker handoff.
fn convert_clicked(mut state: Signal<AppState>, tx: UnboundedSender<JobMsg>) {
    let s = state.read();
    let ready: Vec<usize> = s
        .convert_files
        .iter()
        .enumerate()
        .filter(|(_, f)| f.runnable())
        .map(|(i, _)| i)
        .collect();
    if ready.is_empty() {
        drop(s);
        state.write().push_log(
            "Convert pressed but no convertible files — add files and wait for probing.".into(),
        );
        return;
    }
    // No ffmpeg preflight here: the convert worker checks on its own
    // thread and reports through ConvertError/ConvertDone, so pressing
    // Convert never blocks the UI thread on a process spawn.
    let files = s.convert_files.clone();
    let replace = s.convert_replace;
    let out_dir = if replace {
        None
    } else {
        s.convert_out_dir.clone()
    };
    drop(s);
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut w = state.write();
        w.convert_executing = true;
        w.convert_done = 0;
        w.convert_cancel = Some(cancel.clone());
        for &i in &ready {
            if let Some(f) = w.convert_files.get_mut(i) {
                f.frac = 0.0;
            }
        }
        w.push_log(format!("Converting {} file(s)…", ready.len()));
    }
    crate::jobs::start_convert_exec(tx, files, ready, replace, out_dir, cancel);
}


/// Rows rendered for one scroll position in a fixed-height list, plus
/// the spacer heights that keep the scrollbar proportional to the whole
/// list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ListWindow {
    start: usize,
    end: usize,
    pad_top: usize,
    pad_bottom: usize,
}

fn list_window(total: usize, top_row: usize, rows_visible: usize, row_h: usize) -> ListWindow {
    let first = top_row.min(total.saturating_sub(rows_visible));
    // Overscan keeps the next rows painted before they scroll in.
    let start = first.saturating_sub(2);
    let end = (first + rows_visible + 2).min(total);
    ListWindow {
        start,
        end,
        pad_top: start * row_h,
        pad_bottom: (total - end) * row_h,
    }
}

/// Coalesce high-frequency `document::eval` storm sources: scroll events
/// fire at display rate, and the log auto-scroll fires per appended line.
/// The first event in a burst runs immediately; the rest within
/// `interval_ms` fold into one trailing run so the final position always
/// lands — a pure leading-edge gate would leave the last motion
/// unrendered whenever scrolling halts inside the window. `last` and
/// `pending` are one static pair per call site.
///
/// The trailing wake crosses from a plain timer thread (tokio's time
/// driver is not part of the dioxus desktop runtime's feature set here)
/// into the dioxus task via an unbounded channel; the eval itself always
/// runs inside the dioxus context with the component's current signals.
fn spawn_coalesced_eval<F, Fut>(
    last: &'static std::sync::atomic::AtomicU64,
    pending: &'static std::sync::atomic::AtomicBool,
    interval_ms: u64,
    run: F,
) where
    F: FnOnce() -> Fut + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    use std::sync::atomic::Ordering;
    let now = now_ms();
    if now.saturating_sub(last.load(Ordering::Relaxed)) >= interval_ms {
        last.store(now, Ordering::Relaxed);
        spawn(run());
        return;
    }
    if !pending.swap(true, Ordering::Relaxed) {
        // One short-lived timer thread per burst (a burst already means
        // the user is actively scrolling): its send wakes the dioxus
        // task, which clears the gate and runs the eval once, reading
        // the freshest scroll position.
        let (tx, mut rx) = futures_channel::mpsc::unbounded::<()>();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(interval_ms));
            let _ = tx.unbounded_send(());
        });
        spawn(async move {
            let _ = rx.next().await;
            pending.store(false, Ordering::Relaxed);
            last.store(now_ms(), Ordering::Relaxed);
            run().await;
        });
    }
}

// One gate pair per eval storm site (scroll position readers and the log
// auto-scroll): shared pairs would let one list's scrolling throttle
// another's updates.
static OPT_SCROLL_EVAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static OPT_SCROLL_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static HIST_SCROLL_EVAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static HIST_SCROLL_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static RUN_SCROLL_EVAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RUN_SCROLL_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static IDLE_SCROLL_EVAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static IDLE_SCROLL_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static PLAN_SCROLL_EVAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PLAN_SCROLL_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static CONVERT_SCROLL_EVAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CONVERT_SCROLL_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static LOG_SCROLL_EVAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LOG_SCROLL_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static LOG_AUTOSCROLL_EVAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LOG_AUTOSCROLL_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);


/// Wall time since `processed_at_ms`, in the largest readable unit.
/// Relative ages need no time-zone math; the exact UTC stamp is the row
/// tooltip.
fn age_label(processed_at_ms: u64, now_ms: u64) -> String {
    let secs = now_ms.saturating_sub(processed_at_ms) / 1000;
    if secs < 60 {
        return "just now".to_string();
    }
    if secs < 3_600 {
        return format!("{} min ago", secs / 60);
    }
    if secs < 86_400 {
        return format!("{} h ago", secs / 3_600);
    }
    let days = secs / 86_400;
    if days < 30 {
        format!("{days} d ago")
    } else if days < 365 {
        format!("{} mo ago", days / 30)
    } else {
        format!("{} y ago", days / 365)
    }
}

/// `YYYY-MM-DD HH:MM UTC` — the same clock the log panel stamps with.
fn utc_stamp(ms: u64) -> String {
    let secs = ms / 1000;
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3_600,
        (rem % 3_600) / 60
    )
}

/// Days since the Unix epoch to a civil date (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (year + i64::from(month <= 2), month, day)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// UI-thread part of Optimize: collect runnable rows, snapshot the preset
/// choices, then start the batch or queue it behind a running shrink run.
fn optimize_clicked(mut state: Signal<AppState>, tx: UnboundedSender<JobMsg>) {
    let s = state.read();
    let indices: Vec<usize> = s
        .optimize_files
        .iter()
        .enumerate()
        .filter(|(_, f)| f.runnable())
        .map(|(i, _)| i)
        .collect();
    if indices.is_empty() {
        drop(s);
        state
            .write()
            .push_log("Optimize pressed but no files are runnable.".into());
        return;
    }
    let batch = state::OptimizeBatch {
        indices,
        replace: s.optimize_replace,
        out_dir: if s.optimize_replace {
            None
        } else {
            s.optimize_out_dir.clone()
        },
        pdf_preset: s.optimize_pdf_preset,
        level: s.optimize_image_level,
    };
    drop(s);
    let mut w = state.write();
    if w.optimize_executing || w.optimize_queued.is_some() {
        return;
    }
    if w.executing {
        // The shrink run owns the workers; this batch starts when its
        // queue drains (ExecDone), with the settings picked here.
        w.optimize_summary = None;
        w.push_log(format!(
            "Queued {} optimize file(s) behind the shrink run.",
            batch.indices.len()
        ));
        w.optimize_queued = Some(batch);
    } else if !crate::jobs::start_optimize_batch(&mut w, tx, batch) {
        w.push_log("warn: optimize batch could not start.".into());
    }
}

#[cfg(test)]
mod list_window_tests {
    use super::*;

    const ROW_H: usize = 40;
    const VISIBLE: usize = 12;

    #[test]
    fn short_list_renders_every_row_without_spacers() {
        let win = list_window(5, 0, VISIBLE, ROW_H);
        assert_eq!((win.start, win.end), (0, 5));
        assert_eq!((win.pad_top, win.pad_bottom), (0, 0));
    }

    #[test]
    fn middle_window_keeps_the_total_scroll_height() {
        let total = 1000;
        let win = list_window(total, 500, VISIBLE, ROW_H);
        assert_eq!((win.start, win.end), (498, 514));
        assert_eq!(
            win.pad_top + (win.end - win.start) * ROW_H + win.pad_bottom,
            total * ROW_H
        );
    }

    #[test]
    fn bottom_window_stops_at_the_last_row() {
        let total = 100;
        let win = list_window(total, usize::MAX, VISIBLE, ROW_H);
        assert_eq!(win.end, total);
        assert_eq!(win.pad_bottom, 0);
        assert!(win.start < total);
    }

    #[test]
    fn windows_overscan_two_rows_each_side() {
        let total = 500;
        let win = list_window(total, 40, VISIBLE, ROW_H);
        assert_eq!(win.end - win.start, VISIBLE + 4);
        let empty = list_window(0, 0, VISIBLE, ROW_H);
        assert_eq!((empty.start, empty.end), (0, 0));
        assert_eq!((empty.pad_top, empty.pad_bottom), (0, 0));
    }

    #[test]
    fn age_labels_cover_every_unit() {
        let now = 1_000_000_000_000u64;
        assert_eq!(age_label(now, now), "just now");
        assert_eq!(age_label(now - 59_000, now), "just now");
        assert_eq!(age_label(now - 60_000, now), "1 min ago");
        assert_eq!(age_label(now - 59 * 60_000, now), "59 min ago");
        assert_eq!(age_label(now - 3_600_000, now), "1 h ago");
        assert_eq!(age_label(now - 23 * 3_600_000, now), "23 h ago");
        assert_eq!(age_label(now - 86_400_000, now), "1 d ago");
        assert_eq!(age_label(now - 29 * 86_400_000, now), "29 d ago");
        assert_eq!(age_label(now - 30 * 86_400_000, now), "1 mo ago");
        assert_eq!(age_label(now - 400 * 86_400_000, now), "1 y ago");
        assert_eq!(age_label(now + 5_000, now), "just now");
    }

    #[test]
    fn utc_stamps_are_civil_dates() {
        assert_eq!(utc_stamp(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_stamp(951_914_040_000), "2000-03-01 12:34 UTC");
        assert_eq!(utc_stamp(1_794_925_800_000), "2026-11-17 14:30 UTC");
    }
}
