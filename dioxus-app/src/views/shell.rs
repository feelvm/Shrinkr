//! App chrome: the navigation rail (pages + this machine's status), the
//! FFmpeg banner, and the activity strip that keeps the newest log line
//! in view and opens into the full log.

use super::common::plural;
use super::Page;
use crate::components::ui::{Button, ButtonVariant, Spinner};
use crate::state::AppState;
use dioxus::document;
use dioxus::prelude::*;
use icons::{
    ArrowLeftRight, ChevronDown, ChevronUp, Cpu, Download, FileArchive, History, RefreshCw, Shrink,
    TriangleAlert,
};
use shrinkr_core::log::{Level, LogEntry};
use std::time::SystemTime;

/// One nav entry's live badge.
enum NavBadge {
    None,
    Count(usize),
    Running,
    Waiting,
}

#[component]
pub fn NavRail(page: Signal<Page>) -> Element {
    let state = use_context::<Signal<AppState>>();
    let s = state.read();
    let items = [
        (
            Page::Shrink,
            "Shrink",
            if s.executing {
                NavBadge::Running
            } else if !s.pending.is_empty() {
                NavBadge::Waiting
            } else if !s.files.is_empty() {
                NavBadge::Count(s.files.len())
            } else {
                NavBadge::None
            },
        ),
        (
            Page::Convert,
            "Convert",
            if s.convert_executing {
                NavBadge::Running
            } else if !s.convert_files.is_empty() {
                NavBadge::Count(s.convert_files.len())
            } else {
                NavBadge::None
            },
        ),
        (
            Page::Optimize,
            "Optimize",
            if s.optimize_executing {
                NavBadge::Running
            } else if s.optimize_queued.is_some() {
                NavBadge::Waiting
            } else if !s.optimize_files.is_empty() {
                NavBadge::Count(s.optimize_files.len())
            } else {
                NavBadge::None
            },
        ),
        (Page::History, "History", NavBadge::None),
    ];
    drop(s);
    rsx! {
        nav { class: "flex w-52 shrink-0 flex-col border-r border-border bg-rail",
            div { class: "flex items-baseline gap-2 px-5 pb-5 pt-5",
                span { class: "text-[19px] font-bold tracking-tight text-foreground", "Shrinkr" }
            }
            div { class: "flex flex-col gap-0.5 px-2.5",
                for (p , label , badge) in items {
                    {
                        let active = page() == p;
                        let cls = if active {
                            "relative flex h-9 w-full items-center gap-3 rounded-md bg-accent px-3 text-left text-[13px] font-semibold text-foreground"
                        } else {
                            "relative flex h-9 w-full items-center gap-3 rounded-md px-3 text-left text-[13px] font-medium text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                        };
                        let icon_cls = if active { "size-4 text-primary" } else { "size-4" };
                        rsx! {
                            button {
                                key: "{label}",
                                class: "{cls}",
                                "aria-current": if active { "page" } else { "false" },
                                onclick: move |_| page.set(p),
                                if active {
                                    span { class: "absolute -left-2.5 top-2 bottom-2 w-[3px] rounded-r bg-primary" }
                                }
                                {match p {
                                    Page::Shrink => rsx! { Shrink { class: "{icon_cls}" } },
                                    Page::Convert => rsx! { ArrowLeftRight { class: "{icon_cls}" } },
                                    Page::Optimize => rsx! { FileArchive { class: "{icon_cls}" } },
                                    Page::History => rsx! { History { class: "{icon_cls}" } },
                                }}
                                span { class: "flex-1", "{label}" }
                                {match badge {
                                    NavBadge::None => rsx! {},
                                    NavBadge::Count(n) => rsx! {
                                        span { class: "num text-xs font-normal text-faint", "{n}" }
                                    },
                                    NavBadge::Running => rsx! {
                                        span { class: "flex items-center gap-1.5 text-xs font-normal text-primary",
                                            span { class: "size-1.5 animate-pulse rounded-full bg-primary" }
                                            "Running"
                                        }
                                    },
                                    NavBadge::Waiting => rsx! {
                                        span { class: "text-xs font-normal text-muted-foreground", "Waiting" }
                                    },
                                }}
                            }
                        }
                    }
                }
            }
            div { class: "mt-auto flex flex-col gap-3 border-t border-border px-5 py-4",
                MachineStatus {}
                UpdateStatus {}
            }
        }
    }
}

/// GPU + FFmpeg line. Missing encoders are a tooltip, not a red badge:
/// a Mac without NVENC isn't broken, and the encoder menu already only
/// lists what works here.
#[component]
fn MachineStatus() -> Element {
    let state = use_context::<Signal<AppState>>();
    let s = state.read();
    let caps = s.caps;
    let tools_ok = s.ffmpeg_ok && s.ffprobe_ok;
    drop(s);
    let (label, tip) = match caps {
        None => ("Detecting hardware…".to_string(), String::new()),
        Some(c) => {
            let mut missing: Vec<&str> = vec![];
            if !c.hevc_nvenc {
                missing.push("NVENC HEVC");
            }
            if !c.h264_nvenc {
                missing.push("NVENC H.264");
            }
            if !c.svt_av1 {
                missing.push("CPU AV1 (SVT)");
            }
            let tip = if missing.is_empty() {
                "Every encoder Shrinkr knows is available on this machine.".to_string()
            } else {
                format!("Not available on this machine: {}.", missing.join(", "))
            };
            let label = match c.gpu_label.as_str() {
                "" | "none" | "unknown" => "CPU encoding".to_string(),
                g => g.to_string(),
            };
            (label, tip)
        }
    };
    rsx! {
        div { class: "flex flex-col gap-1.5",
            div { class: "flex items-start gap-2 text-xs text-muted-foreground", title: "{tip}",
                if caps.is_none() {
                    Spinner { class: "mt-px size-3.5 shrink-0" }
                } else {
                    Cpu { class: "mt-px size-3.5 shrink-0" }
                }
                span { class: "leading-snug", "{label}" }
            }
            if !tools_ok {
                div { class: "flex items-center gap-2 text-xs text-destructive",
                    TriangleAlert { class: "size-3.5 shrink-0" }
                    "FFmpeg not found"
                }
            }
        }
    }
}

/// Version + the one update action that applies right now.
#[component]
fn UpdateStatus() -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let s = state.read();
    let checking = s.update_checking;
    let installing = s.update_installing;
    let available = s.update_available.clone();
    let ready = s.update_ready.clone();
    let busy = s.executing || s.convert_executing || s.optimize_executing;
    drop(s);
    let version = env!("CARGO_PKG_VERSION");
    rsx! {
        div { class: "flex flex-col gap-2",
            if let Some(v) = ready {
                p { class: "text-xs text-success", "Version {v} is installed." }
                Button {
                    variant: ButtonVariant::Default,
                    class: "h-7 w-full text-xs",
                    onclick: move |_| {
                        crate::persist::flush();
                        if let Err(e) = shrinkr_core::update::restart_now() {
                            state.write().push_log(format!("ERROR: restart failed: {e:#}"));
                        }
                    },
                    "Restart to finish updating"
                }
            } else if let Some(u) = available {
                p { class: "text-xs text-foreground", "Version {u.version} is available." }
                if installing {
                    div { class: "flex items-center gap-2 text-xs text-muted-foreground",
                        Spinner { class: "size-3.5" }
                        "Installing…"
                    }
                } else {
                    Button {
                        variant: ButtonVariant::Default,
                        class: "h-7 w-full text-xs",
                        disabled: busy,
                        title: if busy { Some("Finish or cancel the running batch first".to_string()) } else { None },
                        onclick: move |_| crate::update_clicked(state),
                        Download { class: "size-3.5" }
                        "Update"
                    }
                }
            }
            div { class: "flex items-center justify-between gap-2 text-xs text-faint",
                span { class: "num", "Version {version}" }
                if checking {
                    span { class: "flex items-center gap-1.5",
                        Spinner { class: "size-3" }
                        "Checking"
                    }
                } else if installing {
                    span { "Installing…" }
                } else {
                    button {
                        class: "flex items-center gap-1 rounded px-1 py-0.5 text-faint hover:bg-accent hover:text-foreground",
                        title: "Check GitHub for a newer version",
                        onclick: move |_| crate::check_clicked(state),
                        RefreshCw { class: "size-3" }
                        "Check"
                    }
                }
            }
        }
    }
}

/// One place that says FFmpeg is missing and what to do about it.
#[component]
pub fn ToolsBanner() -> Element {
    let state = use_context::<Signal<AppState>>();
    let s = state.read();
    let tools_ok = s.ffmpeg_ok && s.ffprobe_ok;
    let fetching = s.ffmpeg_fetching;
    let pct = (s.ffmpeg_fetch_pct * 100.0) as u32;
    let busy = s.executing || s.convert_executing || s.optimize_executing;
    drop(s);
    if tools_ok {
        return rsx! {};
    }
    let supported = shrinkr_core::ffmpeg_fetch::supported();
    rsx! {
        div { class: "flex shrink-0 items-center gap-4 border-b border-destructive/40 bg-destructive/10 px-5 py-3",
            TriangleAlert { class: "size-5 shrink-0 text-destructive" }
            div { class: "flex min-w-0 flex-1 flex-col",
                p { class: "text-[13px] font-semibold text-foreground", "FFmpeg isn't installed" }
                p { class: "text-xs text-muted-foreground",
                    if supported {
                        "Shrinkr uses FFmpeg to read and encode media. Download it once and it stays next to the app."
                    } else {
                        "Shrinkr uses FFmpeg to read and encode media. Install ffmpeg and ffprobe (or use a release archive, which bundles them), then restart."
                    }
                }
            }
            if fetching {
                div { class: "flex items-center gap-2 text-xs text-muted-foreground",
                    Spinner { class: "size-4" }
                    span { class: "num", "Downloading… {pct}%" }
                }
            } else if supported {
                Button {
                    variant: ButtonVariant::Default,
                    disabled: busy,
                    onclick: move |_| crate::fetch_clicked(state),
                    Download { class: "size-4" }
                    "Download FFmpeg"
                }
            }
        }
    }
}

fn level_name(level: Level) -> &'static str {
    match level {
        Level::Error => "Errors",
        Level::Warn => "Warnings",
        Level::Success => "Done",
        Level::Skip => "Skipped",
        Level::Command => "Commands",
        Level::Info => "Info",
    }
}

fn level_tone(level: Level) -> (&'static str, &'static str) {
    // (dot, text)
    match level {
        Level::Error => ("bg-destructive", "text-destructive"),
        Level::Warn => ("bg-warning", "text-warning"),
        Level::Success => ("bg-success", "text-success"),
        Level::Skip => ("bg-faint", "text-muted-foreground"),
        Level::Command => ("bg-info", "text-info"),
        Level::Info => ("bg-faint", "text-muted-foreground"),
    }
}

/// The strip along the bottom of the window: newest log line, unseen
/// problem counts, and the toggle into the full log.
#[component]
pub fn Activity(open: Signal<bool>) -> Element {
    let state = use_context::<Signal<AppState>>();
    // Problems logged since the log was last looked at: a count that
    // stays forever turns into wallpaper.
    let mut seen_at = use_signal(|| SystemTime::UNIX_EPOCH);
    let is_open = open();
    let s = state.read();
    let last = s.log.last().cloned();
    let (errors, warnings) = if is_open {
        (0, 0)
    } else {
        let cutoff = seen_at();
        s.log.iter().rev().take_while(|e| e.at > cutoff).fold((0, 0), |(e, w), x| match x.level {
            Level::Error => (e + 1, w),
            Level::Warn => (e, w + 1),
            _ => (e, w),
        })
    };
    drop(s);
    let errors_label = plural(errors, "error");
    let warnings_label = plural(warnings, "warning");
    let mut toggle = move || {
        let now_open = !open();
        open.set(now_open);
        seen_at.set(SystemTime::now());
    };
    rsx! {
        div { class: "flex shrink-0 flex-col border-t border-border bg-rail",
            if is_open {
                LogPanel {}
            }
            button {
                class: "flex h-9 w-full items-center gap-3 px-5 text-left hover:bg-accent/40",
                title: if is_open { "Hide activity" } else { "Show all activity" },
                onclick: move |_| toggle(),
                if let Some(e) = last {
                    {
                        let (dot, _) = level_tone(e.level);
                        rsx! {
                            span { class: "size-1.5 shrink-0 rounded-full {dot}" }
                            span { class: "min-w-0 flex-1 truncate text-xs text-muted-foreground", "{e.text}" }
                        }
                    }
                } else {
                    span { class: "flex-1 text-xs text-faint", "No activity yet" }
                }
                if errors > 0 {
                    span { class: "num shrink-0 rounded-full bg-destructive/15 px-2 py-0.5 text-xs font-medium text-destructive",
                        "{errors_label}"
                    }
                }
                if warnings > 0 {
                    span { class: "num shrink-0 rounded-full bg-warning/15 px-2 py-0.5 text-xs font-medium text-warning",
                        "{warnings_label}"
                    }
                }
                span { class: "flex shrink-0 items-center gap-1 text-xs text-faint",
                    "Activity"
                    if is_open {
                        ChevronDown { class: "size-3.5" }
                    } else {
                        ChevronUp { class: "size-3.5" }
                    }
                }
            }
        }
    }
}

/// The full log, filterable by kind, following new lines while the view
/// is at the bottom.
#[component]
fn LogPanel() -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let s = state.read();
    let entries = s.log_visible.clone();
    let filter = s.log_filter;
    drop(s);
    let mut at_bottom = use_signal(|| true);
    let stuck = at_bottom();
    use_effect(move || {
        let _ = state.read().log.len();
        if *at_bottom.peek() {
            crate::spawn_coalesced_eval(
                &crate::LOG_AUTOSCROLL_EVAL,
                &crate::LOG_AUTOSCROLL_PENDING,
                50,
                move || async move {
                    let _ = document::eval(
                        "const el = document.getElementById('log-scroll'); if (el) el.scrollTop = el.scrollHeight;",
                    )
                    .await;
                },
            );
        }
    });
    rsx! {
        div { class: "flex h-64 flex-col border-b border-border",
            div { class: "flex shrink-0 items-center gap-1.5 px-5 pb-1 pt-2.5",
                span { class: "mr-2 text-xs font-semibold text-foreground", "Show" }
                for level in Level::all() {
                    {
                        let on = filter.visible(level);
                        let (dot, _) = level_tone(level);
                        let cls = if on {
                            "flex items-center gap-1.5 rounded-full border border-input bg-secondary px-2.5 py-0.5 text-xs text-foreground"
                        } else {
                            "flex items-center gap-1.5 rounded-full border border-transparent px-2.5 py-0.5 text-xs text-faint line-through"
                        };
                        rsx! {
                            button {
                                class: "{cls}",
                                "aria-pressed": "{on}",
                                onclick: move |_| {
                                    let mut w = state.write();
                                    w.log_filter.toggle(level);
                                    w.refresh_log_visible();
                                },
                                span { class: "size-1.5 rounded-full {dot}" }
                                "{level_name(level)}"
                            }
                        }
                    }
                }
                if !stuck {
                    button {
                        class: "ml-auto rounded px-2 py-0.5 text-xs text-primary hover:bg-accent",
                        onclick: move |_| {
                            at_bottom.set(true);
                            spawn(async move {
                                let _ = document::eval(
                                    "const el = document.getElementById('log-scroll'); if (el) el.scrollTop = el.scrollHeight;",
                                )
                                .await;
                            });
                        },
                        "Jump to latest"
                    }
                }
            }
            div {
                id: "log-scroll",
                class: "selectable flex min-h-0 flex-1 flex-col gap-0.5 overflow-y-auto px-5 pb-2 pt-1",
                onscroll: move |_| {
                    crate::spawn_coalesced_eval(
                        &crate::LOG_SCROLL_EVAL,
                        &crate::LOG_SCROLL_PENDING,
                        50,
                        move || async move {
                            let mut eval = document::eval(
                                "const el = document.getElementById('log-scroll'); \
                                 if (!el) { dioxus.send(true); } else { \
                                 dioxus.send((el.scrollHeight - el.scrollTop - el.clientHeight) < 48); }",
                            );
                            if let Ok(near) = eval.recv::<bool>().await {
                                if *at_bottom.peek() != near {
                                    at_bottom.set(near);
                                }
                            }
                        },
                    );
                },
                if entries.is_empty() {
                    p { class: "py-2 text-xs text-faint", "Nothing to show with these filters." }
                }
                for entry in entries {
                    LogLine { entry }
                }
            }
        }
    }
}

#[component]
fn LogLine(entry: std::sync::Arc<LogEntry>) -> Element {
    let (dot, text) = level_tone(entry.level);
    rsx! {
        div { class: "flex items-start gap-2.5 py-0.5",
            span { class: "num w-14 shrink-0 text-[11px] leading-5 text-faint", title: "UTC", "{entry.stamp()}" }
            span { class: "mt-2 size-1.5 shrink-0 rounded-full {dot}" }
            p { class: "min-w-0 flex-1 break-words text-xs leading-5 {text}", "{entry.text}" }
        }
    }
}
