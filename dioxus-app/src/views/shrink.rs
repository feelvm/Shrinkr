//! Shrink page. One list holds every file: before a run each row says
//! what will happen to it (and why not, when it won't); during a run the
//! same column shows the queue with live progress. Settings sit beside the
//! list, simplest first, with encoder internals under Advanced. The action
//! bar at the bottom starts the run and then controls it.

use super::common::*;
use crate::components::ui::{Button, ButtonVariant, Slider, Spinner};
use crate::state::{AppState, Goal, OutputDirTarget};
use dioxus::document;
use dioxus::prelude::*;
use icons::{
    Check, ChevronDown, ChevronRight, CircleAlert, Pause, Play, RotateCcw, Square, Trash2, X,
};
use shrinkr_core::images::{jpeg_q_for, webp_quality_for};
use shrinkr_core::media::human_bytes;
use shrinkr_core::pipeline::{NvencPreset, Preflight, ScalePolicy, VideoBackend};
use std::path::PathBuf;
use std::sync::{atomic::AtomicBool, Arc};

/// Fixed row height of the file and queue lists (window math depends on it).
const FILE_ROW_H: usize = 40;
/// Rows painted around the scroll position; generous because the list
/// fills the window's height.
const FILE_ROWS_VISIBLE: usize = 26;

#[component]
pub fn ShrinkPage() -> Element {
    let state = use_context::<Signal<AppState>>();
    let s = state.read();
    let nothing = s.files.is_empty()
        && s.targets.is_empty()
        && s.pending.is_empty()
        && s.staged.is_empty()
        && !s.scanning
        && !s.probing
        && !s.executing
        && !s.queue_restoring;
    let summary = if s.files.is_empty() {
        "Make videos and photos smaller, verified before anything is kept.".to_string()
    } else {
        format!(
            "{} · {}",
            plural(s.files.len(), "file"),
            human_bytes(s.total_bytes())
        )
    };
    drop(s);
    rsx! {
        div { class: "flex min-h-0 flex-1 flex-col",
            div { class: "flex min-h-0 flex-1",
                DropSurface { mode: ImportMode::Shrink, class: "flex min-w-0 flex-1 flex-col",
                    PageHeader { title: "Shrink", summary,
                        ShrinkHeaderStatus {}
                        if !nothing {
                            ImportButtons { mode: ImportMode::Shrink }
                            ClearButton {}
                        }
                    }
                    if nothing {
                        EmptyDrop { mode: ImportMode::Shrink, title: "Add videos and photos to shrink" }
                    } else {
                        ShrinkFiles {}
                    }
                }
                aside { class: "w-[340px] shrink-0 overflow-y-auto border-l border-border bg-card",
                    ShrinkSettings {}
                }
            }
            ShrinkActionBar {}
        }
    }
}

/// Scan/probe progress in the header, where the files are arriving.
#[component]
fn ShrinkHeaderStatus() -> Element {
    let state = use_context::<Signal<AppState>>();
    let s = state.read();
    let text = if s.probing && s.probe_total > 0 {
        Some(format!("Reading {} of {}…", s.probe_done, s.probe_total))
    } else if s.scanning || s.probing {
        Some("Looking for media…".to_string())
    } else if !s.targets.is_empty() {
        Some(format!("{} waiting to scan", plural(s.targets.len(), "folder")))
    } else {
        None
    };
    drop(s);
    rsx! {
        if let Some(t) = text {
            span { class: "num mr-2 flex items-center gap-2 text-xs text-muted-foreground",
                Spinner { class: "size-3.5" }
                "{t}"
            }
        }
    }
}

#[component]
fn ClearButton() -> Element {
    let state = use_context::<Signal<AppState>>();
    let s = state.read();
    let has = !s.files.is_empty()
        || !s.targets.is_empty()
        || !s.staged.is_empty()
        || s.scanning
        || s.probing;
    drop(s);
    rsx! {
        Button {
            variant: ButtonVariant::Ghost,
            class: "h-8 px-2.5 text-muted-foreground",
            disabled: !has,
            title: "Remove every file from this list (a running batch keeps going)",
            onclick: move |_| crate::clear_clicked(state),
            Trash2 { class: "size-4" }
            "Clear"
        }
    }
}

/// The files column below the header.
#[component]
fn ShrinkFiles() -> Element {
    let state = use_context::<Signal<AppState>>();
    let mut show_all = use_signal(|| false);
    let s = state.read();
    let executing = s.executing;
    let restored = !executing && !s.pending.is_empty();
    let has_library = !s.files.is_empty();
    let has_video = s.has_videos();
    let run_count = s.exec_items.len()
        + s.pending.iter().map(|seg| seg.files.len()).sum::<usize>()
        + s.staged.len();
    let lib_count = s.files.len();
    drop(s);
    let queue_view = executing && !show_all();
    rsx! {
        if executing {
            div { class: "flex shrink-0 items-center gap-1 border-b border-border px-5 py-2",
                div { class: "flex w-64 gap-0.5 rounded-md bg-secondary p-0.5",
                    button {
                        class: seg_cls(queue_view),
                        onclick: move |_| show_all.set(false),
                        "Queue · {run_count}"
                    }
                    button {
                        class: seg_cls(!queue_view),
                        onclick: move |_| show_all.set(true),
                        "All files · {lib_count}"
                    }
                }
            }
        }
        if restored {
            RestoredQueue { full: !has_library }
        }
        if queue_view {
            RunQueue {}
        } else if has_library {
            TypeFilter {}
            LibraryTable {}
        } else if !restored {
            div { class: "flex flex-1 items-center justify-center text-sm text-muted-foreground",
                "Files appear here as they're read."
            }
        }
        if has_video && !queue_view {
            BenchPanel {}
        }
    }
}

/// Codec chips: click one to leave that kind of file out of the run.
/// Only shown when there is more than one kind to choose between.
#[component]
fn TypeFilter() -> Element {
    let state = use_context::<Signal<AppState>>();
    let s = state.read();
    let kinds = crate::sidebar_summary(&s);
    let muted = s.muted_codecs.clone();
    drop(s);
    if kinds.len() < 2 {
        return rsx! {};
    }
    rsx! {
        div { class: "flex shrink-0 flex-wrap items-center gap-1.5 border-b border-border px-5 py-2",
            span { class: "mr-1 text-xs text-faint", "Include" }
            for (codec , n , bytes) in kinds {
                {
                    let on = !muted.contains(&codec);
                    let label = codec_label(&codec);
                    let tip = if on {
                        format!("{} · {} — click to leave these out", plural(n, "file"), human_bytes(bytes))
                    } else {
                        format!("Left out of the run — click to include {}", plural(n, "file"))
                    };
                    let cls = if on {
                        "flex items-center gap-1.5 rounded-full border border-input bg-secondary px-2.5 py-1 text-xs text-foreground hover:border-faint"
                    } else {
                        "flex items-center gap-1.5 rounded-full border border-dashed border-input px-2.5 py-1 text-xs text-faint line-through hover:text-muted-foreground"
                    };
                    let codec_t = codec.clone();
                    rsx! {
                        button {
                            key: "{codec}",
                            class: "{cls}",
                            title: "{tip}",
                            "aria-pressed": "{on}",
                            onclick: move |_| crate::toggle_codec(state, &codec_t, !on),
                            if on {
                                Check { class: "size-3 text-primary" }
                            }
                            "{label}"
                            span { class: "num text-faint", "{n}" }
                        }
                    }
                }
            }
        }
    }
}

/// One library row, flattened for rendering.
struct FileRow {
    key: String,
    name: String,
    tip: String,
    res: String,
    src: u64,
    out: Option<u64>,
    verdict: String,
    tone: &'static str,
    dim: bool,
}

/// Short, plain verdict for a plan row + its color. The full reason stays
/// on the row's tooltip.
fn short_verdict(v: &Preflight, src: u64, out: u64, muted: bool) -> (String, &'static str) {
    if muted {
        return ("Left out by type".into(), "text-faint");
    }
    match v {
        Preflight::Shrink { .. } => (format!("{} smaller", pct_change(src, out).trim_start_matches('−')), "text-success"),
        Preflight::Warn { .. } => {
            if out >= src {
                ("May grow · tries anyway".into(), "text-warning")
            } else {
                (format!("Only {} · tries anyway", pct_change(src, out)), "text-warning")
            }
        }
        Preflight::Skip { reason } => {
            let r = reason.as_str();
            let text = if r.contains("no audio track") {
                "No audio to re-encode".to_string()
            } else if r.contains("no video stream") {
                "No video stream".to_string()
            } else if r.contains("already small") {
                "Already small".to_string()
            } else if r.contains("animated") {
                "Animated — left alone".to_string()
            } else if r.starts_with("already ") {
                "Already efficient".to_string()
            } else if r.contains("threshold") {
                if out >= src {
                    "Would get bigger".to_string()
                } else {
                    format!("Saves only {}", pct_change(src, out).trim_start_matches('−'))
                }
            } else {
                let cut = r
                    .find([';', '('])
                    .or_else(|| r.find(" — "))
                    .unwrap_or(r.len());
                let mut t = r[..cut].trim().to_string();
                if let Some(c) = t.get(..1) {
                    t = c.to_uppercase() + &t[1..];
                }
                t
            };
            (text, "text-muted-foreground")
        }
    }
}

#[component]
fn LibraryTable() -> Element {
    let state = use_context::<Signal<AppState>>();
    let mut top = use_signal(|| 0usize);
    use_effect(move || {
        if state.read().files.is_empty() && *top.peek() != 0 {
            top.set(0);
        }
    });
    let s = state.read();
    let plan = s.preflight_rows();
    let outs = s.file_estimates();
    let total = plan.len().min(s.files.len());
    let win = crate::list_window(total, top(), FILE_ROWS_VISIBLE, FILE_ROW_H);
    let rows: Vec<FileRow> = (win.start..win.end)
        .map(|i| {
            let f = &s.files[i];
            let (name, res, verdict) = &plan[i];
            let muted = s.muted_codecs.contains(&f.vcodec);
            let out = outs.get(i).copied().unwrap_or(f.bytes);
            let (text, tone) = short_verdict(verdict, f.bytes, out, muted);
            let runs = !muted && !matches!(verdict, Preflight::Skip { .. });
            FileRow {
                key: f.path.display().to_string(),
                name: name.clone(),
                tip: format!("{}\n\n{}", f.path.display(), verdict.reason()),
                res: if res == "?" { String::new() } else { res.clone() },
                src: f.bytes,
                out: runs.then_some(out),
                verdict: text,
                tone,
                dim: !runs,
            }
        })
        .collect();
    drop(s);
    rsx! {
        div { class: "flex h-8 shrink-0 items-center gap-4 border-b border-border px-5 text-xs text-faint",
            span { class: "min-w-0 flex-1", "Name" }
            span { class: "hidden w-24 text-right xl:block", "Resolution" }
            span { class: "w-20 text-right", "Size" }
            span { class: "w-20 text-right", "Estimate" }
            span { class: "w-48", "Result" }
        }
        div {
            id: "plan-rows",
            class: "min-h-0 flex-1 overflow-y-auto",
            onscroll: move |_| {
                crate::spawn_coalesced_eval(
                    &crate::PLAN_SCROLL_EVAL,
                    &crate::PLAN_SCROLL_PENDING,
                    50,
                    move || async move {
                        let script = format!(
                            "const el = document.getElementById('plan-rows'); \
                             if (!el) {{ dioxus.send(0); }} else {{ \
                             dioxus.send(Math.floor(el.scrollTop / {FILE_ROW_H})); }}"
                        );
                        let mut eval = document::eval(&script);
                        if let Ok(row) = eval.recv::<usize>().await {
                            if *top.peek() != row {
                                top.set(row);
                            }
                        }
                    },
                );
            },
            div { style: "height: {win.pad_top}px" }
            for r in rows {
                div {
                    key: "{r.key}",
                    class: "flex items-center gap-4 border-b border-border/50 px-5 hover:bg-accent/30",
                    style: "height: {FILE_ROW_H}px",
                    title: "{r.tip}",
                    span {
                        class: if r.dim { "min-w-0 flex-1 truncate text-[13px] text-muted-foreground" } else { "min-w-0 flex-1 truncate text-[13px] text-foreground" },
                        "{r.name}"
                    }
                    span { class: "num hidden w-24 shrink-0 text-right text-xs text-faint xl:block", "{r.res}" }
                    span { class: "num w-20 shrink-0 text-right text-xs text-muted-foreground", "{human_bytes(r.src)}" }
                    span { class: "num w-20 shrink-0 text-right text-xs text-foreground",
                        if let Some(o) = r.out {
                            "{human_bytes(o)}"
                        } else {
                            span { class: "text-faint", "—" }
                        }
                    }
                    span { class: "w-48 shrink-0 truncate text-xs {r.tone}", "{r.verdict}" }
                }
            }
            div { style: "height: {win.pad_bottom}px" }
        }
    }
}

/// Unfinished queue from the last session, shown above the library until
/// it is resumed or discarded (the action bar holds both buttons).
#[component]
fn RestoredQueue(full: bool) -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let mut top = use_signal(|| 0usize);
    let s = state.read();
    let total: usize = s.pending.iter().map(|seg| seg.files.len()).sum();
    let win = crate::list_window(total, top(), FILE_ROWS_VISIBLE, FILE_ROW_H);
    let mut rows: Vec<(String, String, PathBuf)> = Vec::new();
    let mut idx = 0usize;
    for seg in &s.pending {
        for f in &seg.files {
            if idx >= win.start && idx < win.end {
                let name = f
                    .path
                    .file_name()
                    .and_then(|x| x.to_str())
                    .unwrap_or("?")
                    .to_string();
                let res = f.res_label();
                rows.push((name, if res == "?" { String::new() } else { res }, f.path.clone()));
            }
            idx += 1;
        }
    }
    drop(s);
    let title = format!("Unfinished queue from your last session · {}", plural(total, "file"));
    let list_cls = if full {
        "min-h-0 flex-1 overflow-y-auto"
    } else {
        "max-h-48 overflow-y-auto"
    };
    rsx! {
        div { class: if full { "flex min-h-0 flex-1 flex-col" } else { "flex shrink-0 flex-col border-b border-border" },
            div { class: "flex shrink-0 items-start gap-3 border-b border-border bg-primary/8 px-5 py-3",
                RotateCcw { class: "mt-0.5 size-4 shrink-0 text-primary" }
                div { class: "flex flex-col gap-0.5",
                    p { class: "text-[13px] font-semibold text-foreground",
                        "{title}"
                    }
                    p { class: "text-xs text-muted-foreground",
                        "These were still waiting when Shrinkr closed. Resume runs them with the settings they were queued with."
                    }
                }
            }
            div {
                id: "idle-rows",
                class: "{list_cls}",
                onscroll: move |_| {
                    crate::spawn_coalesced_eval(
                        &crate::IDLE_SCROLL_EVAL,
                        &crate::IDLE_SCROLL_PENDING,
                        50,
                        move || async move {
                            let script = format!(
                                "const el = document.getElementById('idle-rows'); \
                                 if (!el) {{ dioxus.send(0); }} else {{ \
                                 dioxus.send(Math.floor(el.scrollTop / {FILE_ROW_H})); }}"
                            );
                            let mut eval = document::eval(&script);
                            if let Ok(row) = eval.recv::<usize>().await {
                                if *top.peek() != row {
                                    top.set(row);
                                }
                            }
                        },
                    );
                },
                div { style: "height: {win.pad_top}px" }
                for (name , res , path) in rows {
                    div {
                        key: "{path.display()}",
                        class: "flex items-center gap-4 border-b border-border/50 px-5",
                        style: "height: {FILE_ROW_H}px",
                        title: "{path.display()}",
                        span { class: "min-w-0 flex-1 truncate text-[13px] text-foreground", "{name}" }
                        span { class: "num w-24 shrink-0 text-right text-xs text-faint", "{res}" }
                        span { class: "w-24 shrink-0 text-xs text-muted-foreground", "Waiting" }
                        button {
                            class: ROW_BTN_CLS,
                            title: "Remove from the unfinished queue",
                            onclick: move |_| {
                                let mut w = state.write();
                                for seg in w.pending.iter_mut() {
                                    seg.files.retain(|f| f.path != path);
                                }
                                w.pending.retain(|seg| !seg.files.is_empty());
                                crate::persist::save_queue(&w);
                            },
                            X { class: "size-3.5" }
                        }
                    }
                }
                div { style: "height: {win.pad_bottom}px" }
            }
        }
    }
}

/// A run-queue row: running/finished items, files waiting behind the
/// batch, and files added mid-run that aren't queued yet.
enum QueueRow {
    Exec {
        item: crate::state::ExecItem,
        skipped: bool,
    },
    Waiting {
        name: String,
        res: String,
        path: PathBuf,
        skipped: bool,
    },
    Staged {
        name: String,
        res: String,
        path: PathBuf,
    },
}

#[component]
fn RunQueue() -> Element {
    let state = use_context::<Signal<AppState>>();
    let mut top = use_signal(|| 0usize);
    let s = state.read();
    let exec_len = s.exec_items.len();
    let pending_total: usize = s.pending.iter().map(|seg| seg.files.len()).sum();
    let total = exec_len + pending_total + s.staged.len();
    let win = crate::list_window(total, top(), FILE_ROWS_VISIBLE, FILE_ROW_H);
    let rows: Vec<QueueRow> = {
        let guard = s.exec_skips.as_ref().and_then(|m| m.lock().ok());
        let in_set = |p: &std::path::Path| guard.as_ref().is_some_and(|g| g.contains(p));
        let mut rows = Vec::with_capacity(win.end - win.start);
        for i in win.start..win.end {
            if i < exec_len {
                let item = s.exec_items[i].clone();
                let skipped = in_set(&item.path);
                rows.push(QueueRow::Exec { item, skipped });
            } else if i < exec_len + pending_total {
                let mut k = i - exec_len;
                for seg in &s.pending {
                    if k < seg.files.len() {
                        let f = &seg.files[k];
                        let res = f.res_label();
                        rows.push(QueueRow::Waiting {
                            name: f
                                .path
                                .file_name()
                                .and_then(|x| x.to_str())
                                .unwrap_or("?")
                                .to_string(),
                            res: if res == "?" { String::new() } else { res },
                            path: f.path.clone(),
                            skipped: in_set(&f.path),
                        });
                        break;
                    }
                    k -= seg.files.len();
                }
            } else {
                let f = &s.staged[i - exec_len - pending_total];
                let res = f.res_label();
                rows.push(QueueRow::Staged {
                    name: f
                        .path
                        .file_name()
                        .and_then(|x| x.to_str())
                        .unwrap_or("?")
                        .to_string(),
                    res: if res == "?" { String::new() } else { res },
                    path: f.path.clone(),
                });
            }
        }
        rows
    };
    drop(s);
    rsx! {
        div { class: "flex h-8 shrink-0 items-center gap-4 border-b border-border px-5 text-xs text-faint",
            span { class: "min-w-0 flex-1", "Name" }
            span { class: "hidden w-24 text-right xl:block", "Resolution" }
            span { class: "w-64", "Progress" }
            span { class: "w-[88px]" }
        }
        div {
            id: "run-rows",
            class: "min-h-0 flex-1 overflow-y-auto",
            onscroll: move |_| {
                crate::spawn_coalesced_eval(
                    &crate::RUN_SCROLL_EVAL,
                    &crate::RUN_SCROLL_PENDING,
                    50,
                    move || async move {
                        let script = format!(
                            "const el = document.getElementById('run-rows'); \
                             if (!el) {{ dioxus.send(0); }} else {{ \
                             dioxus.send(Math.floor(el.scrollTop / {FILE_ROW_H})); }}"
                        );
                        let mut eval = document::eval(&script);
                        if let Ok(row) = eval.recv::<usize>().await {
                            if *top.peek() != row {
                                top.set(row);
                            }
                        }
                    },
                );
            },
            div { style: "height: {win.pad_top}px" }
            for row in rows {
                {match row {
                    QueueRow::Exec { item, skipped } => {
                        let actionable = !item.done && !item.failed && item.frac == 0.0 && !skipped && !item.removed;
                        let (status, tone, bar) = if item.removed {
                            ("Removed from queue".to_string(), "text-faint", "bg-faint")
                        } else if skipped {
                            ("Skipped".to_string(), "text-faint", "bg-faint")
                        } else if item.failed {
                            ("Failed — see Activity".to_string(), "text-destructive", "bg-destructive")
                        } else if item.done {
                            ("Done".to_string(), "text-success", "bg-success")
                        } else if item.checking_quality {
                            ("Checking quality…".to_string(), "text-foreground", "bg-primary")
                        } else if item.frac > 0.0 {
                            (item.status_text(), "text-foreground", "bg-primary")
                        } else {
                            ("Queued".to_string(), "text-muted-foreground", "bg-primary")
                        };
                        let frac = if item.done { 1.0 } else { item.frac };
                        let path = item.path.clone();
                        let path_del = item.path.clone();
                        rsx! {
                            div {
                                key: "{item.path.display()}",
                                class: "flex items-center gap-4 border-b border-border/50 px-5",
                                style: "height: {FILE_ROW_H}px",
                                title: "{item.path.display()}",
                                span { class: "min-w-0 flex-1 truncate text-[13px] text-foreground", "{item.name}" }
                                span { class: "num hidden w-24 shrink-0 text-right text-xs text-faint xl:block",
                                    if item.res != "?" { "{item.res}" }
                                }
                                div { class: "flex w-64 shrink-0 items-center gap-3",
                                    div { class: "w-28", RowProgress { frac, tone: bar } }
                                    span { class: "num truncate text-xs {tone}", "{status}" }
                                }
                                div { class: "flex w-[88px] shrink-0 justify-end gap-1",
                                    if actionable {
                                        button {
                                            class: ROW_BTN_CLS,
                                            title: "Skip this file — it stays as it is",
                                            onclick: move |_| crate::jobs::skip_queued(state, &path),
                                            "Skip"
                                        }
                                        button {
                                            class: ROW_BTN_CLS,
                                            title: "Remove from the queue",
                                            onclick: move |_| crate::jobs::unqueue(state, &path_del),
                                            X { class: "size-3.5" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    QueueRow::Waiting { name, res, path, skipped } => {
                        let path_del = path.clone();
                        let path_skip = path.clone();
                        rsx! {
                            div {
                                key: "{path.display()}",
                                class: "flex items-center gap-4 border-b border-border/50 px-5",
                                style: "height: {FILE_ROW_H}px",
                                title: "{path.display()}",
                                span { class: "min-w-0 flex-1 truncate text-[13px] text-muted-foreground", "{name}" }
                                span { class: "num hidden w-24 shrink-0 text-right text-xs text-faint xl:block", "{res}" }
                                span { class: "w-64 shrink-0 text-xs text-muted-foreground",
                                    if skipped { "Skipped" } else { "Waiting for the current batch" }
                                }
                                div { class: "flex w-[88px] shrink-0 justify-end gap-1",
                                    if !skipped {
                                        button {
                                            class: ROW_BTN_CLS,
                                            title: "Skip this file — it stays as it is",
                                            onclick: move |_| crate::jobs::skip_queued(state, &path_skip),
                                            "Skip"
                                        }
                                        button {
                                            class: ROW_BTN_CLS,
                                            title: "Remove from the queue",
                                            onclick: move |_| crate::jobs::unqueue(state, &path_del),
                                            X { class: "size-3.5" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    QueueRow::Staged { name, res, path } => {
                        let path_del = path.clone();
                        rsx! {
                            div {
                                key: "{path.display()}",
                                class: "flex items-center gap-4 border-b border-border/50 bg-primary/5 px-5",
                                style: "height: {FILE_ROW_H}px",
                                title: "{path.display()}",
                                span { class: "min-w-0 flex-1 truncate text-[13px] text-muted-foreground", "{name}" }
                                span { class: "num hidden w-24 shrink-0 text-right text-xs text-faint xl:block", "{res}" }
                                span { class: "w-64 shrink-0 text-xs text-primary", "Added — not queued yet" }
                                div { class: "flex w-[88px] shrink-0 justify-end gap-1",
                                    button {
                                        class: ROW_BTN_CLS,
                                        title: "Don't add this file",
                                        onclick: move |_| crate::jobs::unqueue(state, &path_del),
                                        X { class: "size-3.5" }
                                    }
                                }
                            }
                        }
                    }
                }}
            }
            div { style: "height: {win.pad_bottom}px" }
        }
    }
}

/// Encoder benchmark: collapsed by default under the file list.
#[component]
fn BenchPanel() -> Element {
    let state = use_context::<Signal<AppState>>();
    let mut open = use_signal(|| false);
    let mut full_file = use_signal(|| false);
    let parent = crate::dialog::DialogParent::capture(&dioxus::desktop::use_window());
    let s = state.read();
    let running = s.bench_running;
    let note = s.bench_note.clone();
    let has_rows = !s.bench_rows.is_empty();
    let rows: Vec<[String; 7]> = s
        .bench_rows
        .iter()
        .map(|r| {
            let out = r.out_bytes > 0;
            let approx = if r.sampled { "~" } else { "" };
            let dash = || "—".to_string();
            [
                r.encoder.clone(),
                r.preset.clone(),
                if out { format!("{approx}{}", human_bytes(r.out_bytes as u64)) } else { dash() },
                if out { format!("{:.0}%", r.ratio * 100.0) } else { dash() },
                if out { format!("{approx}{:.0} s", r.elapsed_s) } else { dash() },
                if out { format!("{:.2}×", r.realtime) } else { dash() },
                if r.gpu_max > 0 { format!("{}% / {}%", r.gpu_avg, r.gpu_max) } else { dash() },
            ]
        })
        .collect();
    drop(s);
    let expanded = open() || running;
    rsx! {
        div { class: "flex shrink-0 flex-col border-t border-border",
            button {
                class: "flex h-10 w-full items-center gap-2 px-5 text-left text-xs font-medium text-muted-foreground hover:text-foreground",
                "aria-expanded": "{expanded}",
                onclick: move |_| open.toggle(),
                if expanded {
                    ChevronDown { class: "size-3.5" }
                } else {
                    ChevronRight { class: "size-3.5" }
                }
                "Benchmark encoders on this machine"
                if running {
                    Spinner { class: "ml-2 size-3.5" }
                }
            }
            if expanded {
                div { class: "flex max-h-72 flex-col gap-3 overflow-y-auto px-5 pb-4",
                    p { class: "max-w-2xl text-xs leading-snug text-muted-foreground",
                        "Encodes a sample of the first video in the list with each encoder this machine can run, and compares size and speed. The results also make future size estimates more accurate. Temporary outputs are deleted."
                    }
                    div { class: "flex items-center gap-3",
                        if running {
                            Button {
                                variant: ButtonVariant::Outline,
                                class: "h-8",
                                onclick: move |_| crate::jobs::cancel_bench(state),
                                Square { class: "size-3.5" }
                                "Stop benchmark"
                            }
                        } else {
                            Button {
                                variant: ButtonVariant::Outline,
                                class: "h-8",
                                onclick: move |_| bench_clicked(state, full_file()),
                                Play { class: "size-3.5" }
                                "Run benchmark"
                            }
                            div { class: "w-60",
                                Toggle {
                                    label: "Use the whole video",
                                    checked: full_file(),
                                    hint: "Slower, exact numbers",
                                    on_change: move |v| full_file.set(v),
                                }
                            }
                        }
                    }
                    if !note.is_empty() {
                        p { class: "text-xs font-medium text-foreground", "{note}" }
                    }
                    if has_rows {
                        table { class: "num w-full max-w-3xl text-xs",
                            thead {
                                tr { class: "border-b border-border text-left text-faint",
                                    th { class: "py-1.5 pr-3 font-normal", "Encoder" }
                                    th { class: "py-1.5 pr-3 font-normal", "Preset" }
                                    th { class: "py-1.5 pr-3 text-right font-normal", "Output" }
                                    th { class: "py-1.5 pr-3 text-right font-normal", "Of source" }
                                    th { class: "py-1.5 pr-3 text-right font-normal", "Time" }
                                    th { class: "py-1.5 pr-3 text-right font-normal", "Speed" }
                                    th { class: "py-1.5 text-right font-normal", "GPU avg / peak" }
                                }
                            }
                            tbody {
                                for cells in rows {
                                    tr { class: "border-b border-border/50 text-foreground",
                                        td { class: "py-1.5 pr-3", "{cells[0]}" }
                                        td { class: "py-1.5 pr-3 text-muted-foreground", "{cells[1]}" }
                                        td { class: "py-1.5 pr-3 text-right", "{cells[2]}" }
                                        td { class: "py-1.5 pr-3 text-right", "{cells[3]}" }
                                        td { class: "py-1.5 pr-3 text-right", "{cells[4]}" }
                                        td { class: "py-1.5 pr-3 text-right", "{cells[5]}" }
                                        td { class: "py-1.5 text-right text-muted-foreground", "{cells[6]}" }
                                    }
                                }
                            }
                        }
                        div {
                            Button {
                                variant: ButtonVariant::Ghost,
                                class: "h-8 px-2.5",
                                onclick: move |_| {
                                    let rows = state.read().bench_rows.clone();
                                    let tx = crate::pump_tx(&state);
                                    std::thread::spawn(move || {
                                        let mut dlg = rfd::FileDialog::new();
                                        if let Some(p) = &parent {
                                            dlg = dlg.set_parent(p);
                                        }
                                        if let Some(p) = dlg.set_file_name("shrinkr-bench.csv").save_file() {
                                            let line = match shrinkr_core::bench::write_csv(&p, &rows) {
                                                Ok(()) => format!("benchmark CSV saved to {}", p.display()),
                                                Err(e) => format!("warn: CSV save failed: {e}"),
                                            };
                                            let _ = tx.unbounded_send(crate::jobs::JobMsg::BenchLog { line });
                                        }
                                    });
                                },
                                "Save results as CSV…"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Start the benchmark on the first eligible video (or the first video).
fn bench_clicked(mut state: Signal<AppState>, full: bool) {
    let tx = crate::pump_tx(&state);
    let s = state.read();
    let vi = s
        .eligible()
        .iter()
        .copied()
        .find(|&i| !shrinkr_core::images::is_shrinkable_image(&s.files[i].path))
        .or_else(|| {
            s.files
                .iter()
                .position(|f| !shrinkr_core::images::is_shrinkable_image(&f.path))
        });
    let Some(vi) = vi else {
        drop(s);
        state
            .write()
            .push_log("Benchmark needs a video in the list — photos don't go through the encoder matrix.".into());
        return;
    };
    let m = s.files[vi].clone();
    let (cq, scale, keep_subs) = (s.cq, s.scale, s.keep_subs);
    drop(s);
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut w = state.write();
        w.bench_running = true;
        w.bench_cancel = Some(cancel.clone());
        w.bench_rows.clear();
        w.bench_note.clear();
        w.push_log(format!("Benchmark: {} (cq{cq}) …", m.path.display()));
    }
    let mode = if full {
        shrinkr_core::bench::BenchMode::Full
    } else {
        shrinkr_core::bench::BenchMode::Sampled
    };
    crate::jobs::start_bench(tx, m, cq, scale, keep_subs, mode, cancel);
}

// ───────────────────────────── Settings ─────────────────────────────

#[component]
fn ShrinkSettings() -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let mut advanced = use_signal(|| false);
    let mut image_cq_drag = use_signal(|| None::<f64>);
    let mut min_saving_drag = use_signal(|| None::<f64>);
    let s = state.read();
    let empty = s.files.is_empty();
    // Sections follow the library; an empty list shows both so settings
    // can be picked before adding files.
    let show_video = empty || s.has_videos();
    let show_image = empty || s.has_images();
    let preserve = s.preserve_quality;
    let replace = s.replace;
    let originals_hint = replace.then(|| {
        "Each original is replaced only after its new version passes verification.".to_string()
    });
    let scale = s.effective_scale();
    let image_cq = s.image_cq;
    let image_scale = s.image_scale;
    let image_preserve_format = s.image_preserve_format;
    let skip_processed = s.skip_processed;
    let skip_efficient = s.skip_efficient;
    let min_saving = s.min_saving_pct;
    let audio_only = s.backend == VideoBackend::CopyVideo && s.effective_opus().is_some();
    let target_text = s.target_text.clone();
    let target_solving = s.target_solving;
    drop(s);
    let shown_image_cq = image_cq_drag()
        .map(|v| (58.0 - v).clamp(18.0, 40.0) as u32)
        .unwrap_or(image_cq);
    // A 0–100 position, not an encoder scale: FFmpeg's JPEG q:v runs
    // 2–31 with lower = better, which read as "quality 9 of 100".
    let image_value = format!("{} / 100", quality_level(shown_image_cq));
    let image_hint = format!(
        "Encodes at JPEG q:v {} / WebP {}. PNG, BMP and TIFF become JPEG when that's smaller, unless formats are kept.",
        jpeg_q_for(shown_image_cq),
        webp_quality_for(shown_image_cq)
    );
    let saving_shown = min_saving_drag()
        .map(|v| v.clamp(0.0, 30.0))
        .unwrap_or(min_saving);
    let efficient_hint = if audio_only {
        "Doesn't apply to audio-only passes.".to_string()
    } else if skip_efficient {
        format!("Files estimated to save less than {saving_shown:.0}% are left alone.")
    } else {
        "Low-gain files run too; a result is only kept if it's smaller.".to_string()
    };
    rsx! {
        if show_video {
            PanelSection { title: "Goal", note: "Estimates cover the videos in the list.",
                GoalList {}
            }
        }
        PanelSection { title: "Quality and safety",
            Toggle {
                label: "Preserve quality",
                checked: preserve,
                hint: if preserve {
                    "Each video gets the strongest setting that still passes a strict visual check, keeps every audio and subtitle track, and is kept only if verified."
                } else {
                    "Off: you choose the quality yourself (Advanced) or set a target size."
                },
                on_change: move |v| state.write().preserve_quality = v,
            }
            Field {
                label: "Originals",
                hint: originals_hint,
                div { class: "flex gap-0.5 rounded-md bg-secondary p-0.5",
                    button { class: seg_cls(!replace), onclick: move |_| state.write().replace = false, "Keep" }
                    button { class: seg_cls(replace), onclick: move |_| state.write().replace = true, "Replace" }
                }
            }
            if !replace {
                OutputDirField { target: OutputDirTarget::Shrink }
            }
        }
        if show_video {
            PanelSection { title: "Video",
                Field { label: "Resolution", hint: "Never upscales; aspect ratio is kept.",
                    ScalePicker { value: scale, on_change: move |v| state.write().scale = v }
                }
                if !preserve && !audio_only {
                    Field {
                        label: "Target size",
                        hint: "A size like 400MB, or 2x for half the size. Tunes the quality setting on the first video, then uses it for all.",
                        div { class: "flex gap-2",
                            input {
                                class: INPUT_CLS,
                                r#type: "text",
                                placeholder: "400MB or 2x",
                                value: "{target_text}",
                                oninput: move |e: FormEvent| state.write().target_text = e.value(),
                            }
                            if target_solving {
                                Button {
                                    variant: ButtonVariant::Outline,
                                    class: "h-8 shrink-0 px-3",
                                    onclick: move |_| crate::jobs::cancel_target_solve(state),
                                    "Stop"
                                }
                            } else {
                                Button {
                                    variant: ButtonVariant::Outline,
                                    class: "h-8 shrink-0 px-3",
                                    disabled: target_text.trim().is_empty() || empty,
                                    onclick: move |_| crate::solve_clicked(state, crate::pump_tx(&state)),
                                    "Fit"
                                }
                            }
                        }
                    }
                }
            }
        }
        if show_image {
            PanelSection { title: "Photos",
                Field { label: "Quality", value: image_value, hint: image_hint,
                    Slider {
                        class: "w-full",
                        min: 18.0,
                        max: 40.0,
                        step: 1.0,
                        value: image_cq_drag().unwrap_or(58.0 - image_cq as f64),
                        oninput: move |e: FormEvent| {
                            if let Ok(v) = e.value().parse::<f64>() {
                                image_cq_drag.set(Some(v));
                            }
                        },
                        onchange: move |e: FormEvent| {
                            image_cq_drag.set(None);
                            if let Ok(v) = e.value().parse::<f64>() {
                                state.write().image_cq = (58.0 - v).clamp(18.0, 40.0) as u32;
                            }
                        },
                    }
                    SliderEnds { left: "Smaller file", right: "Better quality" }
                }
                Field { label: "Resolution",
                    ScalePicker { value: image_scale, on_change: move |v| state.write().image_scale = v }
                }
                Toggle {
                    label: "Keep original formats",
                    checked: image_preserve_format,
                    hint: "PNG stays PNG and TIFF stays TIFF (lossless). Files that can't get smaller that way are skipped.",
                    on_change: move |v| state.write().image_preserve_format = v,
                }
            }
        }
        PanelSection { title: "Skip files",
            Toggle {
                label: "Already processed by Shrinkr",
                checked: skip_processed,
                hint: "Matched by path, size and date (see History). Applies when files are added.",
                on_change: move |v| state.write().skip_processed = v,
            }
            Toggle {
                label: "With little to gain",
                checked: skip_efficient,
                disabled: audio_only,
                hint: efficient_hint,
                on_change: move |v| state.write().skip_efficient = v,
            }
            if skip_efficient && !audio_only {
                Field { label: "Minimum saving", value: format!("{saving_shown:.0}%"),
                    Slider {
                        class: "w-full",
                        min: 0.0,
                        max: 30.0,
                        step: 1.0,
                        value: min_saving_drag().unwrap_or(min_saving),
                        oninput: move |e: FormEvent| {
                            if let Ok(v) = e.value().parse::<f64>() {
                                min_saving_drag.set(Some(v));
                            }
                        },
                        onchange: move |e: FormEvent| {
                            min_saving_drag.set(None);
                            if let Ok(v) = e.value().parse::<f64>() {
                                state.write().min_saving_pct = v.clamp(0.0, 30.0);
                            }
                        },
                    }
                }
            }
        }
        div { class: "border-b border-border",
            button {
                class: "flex h-11 w-full items-center gap-2 px-5 text-left text-[13px] font-semibold text-foreground hover:bg-accent/40",
                "aria-expanded": "{advanced()}",
                onclick: move |_| advanced.toggle(),
                if advanced() {
                    ChevronDown { class: "size-4 text-muted-foreground" }
                } else {
                    ChevronRight { class: "size-4 text-muted-foreground" }
                }
                "Advanced"
                span { class: "ml-auto text-xs font-normal text-faint", "Encoder, audio, tracks, jobs" }
            }
            if advanced() {
                AdvancedSettings {}
            }
        }
    }
}

/// Slider position as 0–100 (100 = best quality) for a CQ in 18..=40.
fn quality_level(cq: u32) -> u32 {
    ((40.0 - cq.clamp(18, 40) as f64) / 22.0 * 100.0).round() as u32
}

/// Labels under a slider's two ends, so direction is never a guess.
#[component]
fn SliderEnds(#[props(into)] left: String, #[props(into)] right: String) -> Element {
    rsx! {
        div { class: "-mt-1 flex justify-between text-[11px] text-faint",
            span { "{left}" }
            span { "{right}" }
        }
    }
}

/// The three goals as a vertical list: order is the speed → size axis,
/// and each row carries this library's own numbers.
/// (saving, tone class, time) shown on the right of a goal row.
type GoalNumbers = (String, &'static str, String);

#[component]
fn GoalList() -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let s = state.read();
    let caps = s.caps;
    let backend = s.backend;
    let preset = s.nvenc_preset;
    let cq = s.cq;
    let preserve = s.preserve_quality;
    let has_video = s.has_videos();
    let rows: Vec<(Goal, bool, Option<GoalNumbers>)> = Goal::ALL
        .iter()
        .map(|&goal| {
            let active = match caps {
                Some(c) if preserve => goal.matches_preserve_quality(backend, preset, c),
                Some(c) => goal.matches(backend, preset, cq, c),
                None => false,
            };
            let numbers = (has_video && caps.is_some()).then(|| {
                let est = s.goal_estimate(goal);
                let counted = est.files + est.warned;
                if counted == 0 || est.files == 0 {
                    ("won't shrink".to_string(), "text-faint", String::new())
                } else {
                    let (txt, tone) = match est.saving_frac() {
                        Some(f) if f <= 0.0 => (format!("−{:.0}%", -f * 100.0), "text-success"),
                        Some(f) => (format!("+{:.0}%", f * 100.0), "text-warning"),
                        None => ("won't shrink".to_string(), "text-faint"),
                    };
                    (txt, tone, about_time(est.secs))
                }
            });
            (goal, active, numbers)
        })
        .collect();
    drop(s);
    let any_active = rows.iter().any(|(_, a, _)| *a);
    let detecting = caps.is_none();
    rsx! {
        div { class: "flex flex-col gap-1",
            for (goal , active , numbers) in rows {
                {
                    let cls = if active {
                        "flex w-full items-center gap-3 rounded-md border border-primary/60 bg-primary/10 px-3 py-2 text-left"
                    } else {
                        "flex w-full items-center gap-3 rounded-md border border-transparent px-3 py-2 text-left hover:bg-accent/50 disabled:cursor-wait"
                    };
                    let dot = if active {
                        "size-4 shrink-0 rounded-full border-[5px] border-primary bg-card"
                    } else {
                        "size-4 shrink-0 rounded-full border-2 border-input"
                    };
                    let desc = goal.subtitle();
                    rsx! {
                        button {
                            key: "{goal:?}",
                            class: "{cls}",
                            role: "radio",
                            "aria-checked": "{active}",
                            disabled: detecting,
                            onclick: move |_| {
                                let caps = state.read().caps;
                                if let Some(caps) = caps {
                                    let (b, p, c) = goal.resolve(caps);
                                    let mut w = state.write();
                                    w.backend = b;
                                    w.nvenc_preset = p;
                                    w.cq = c;
                                }
                            },
                            span { class: "{dot}" }
                            div { class: "flex min-w-0 flex-1 flex-col",
                                span { class: "text-[13px] font-medium text-foreground", "{goal.label()}" }
                                span { class: "text-xs text-faint", "{desc}" }
                            }
                            if let Some((pct, tone, time)) = numbers {
                                div { class: "num flex shrink-0 flex-col items-end",
                                    span { class: "text-[13px] font-semibold {tone}", "{pct}" }
                                    if !time.is_empty() {
                                        span { class: "text-xs text-faint", "{time}" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if detecting {
                p { class: "flex items-center gap-2 px-1 pt-1 text-xs text-faint",
                    Spinner { class: "size-3" }
                    "Checking which encoders this machine can run…"
                }
            } else if !any_active {
                p { class: "px-1 pt-1 text-xs text-faint",
                    "Custom encoder settings (see Advanced). Pick a goal to reset them."
                }
            }
        }
    }
}

/// Encoder internals: only needed when the goals don't fit.
#[component]
fn AdvancedSettings() -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let mut cq_drag = use_signal(|| None::<f64>);
    let s = state.read();
    let preserve = s.preserve_quality;
    let backend = s.backend;
    let preset = s.nvenc_preset;
    let cq = s.effective_cq();
    let opus_bps = s.effective_opus();
    let keep_subs = s.effective_keep_subs();
    let all_audio = preserve || s.all_audio;
    let film_grain = !preserve && s.film_grain;
    let parallel = s.parallel;
    let extra_args = s.extra_args.clone();
    let caps = s.caps;
    drop(s);
    let copy_video = backend == VideoBackend::CopyVideo;
    let has = |f: fn(&shrinkr_core::hw::HwCaps) -> bool| caps.is_some_and(f);
    let shown_cq = cq_drag().map(|v| (58.0 - v).clamp(18.0, 40.0) as u32).unwrap_or(cq);
    let cq_term = if backend.cq_is_av1_crf()
        || matches!(backend, VideoBackend::CpuX264 | VideoBackend::CpuX265)
    {
        "CRF"
    } else {
        "CQ"
    };
    let audio_hint = match opus_bps {
        None => "Audio tracks are copied unchanged.".to_string(),
        Some(_) => "Re-encoded to Opus. Tracks already smaller are kept as they are.".to_string(),
    };
    rsx! {
        div { class: "flex flex-col gap-4 px-5 pb-5",
            Field { label: "Encoder", hint: if copy_video { "Turn off “Audio only” to pick a video encoder." } else { "Only encoders that work on this machine are listed." },
                select {
                    class: SELECT_CLS,
                    disabled: copy_video,
                    onchange: move |e: FormEvent| {
                        let mut w = state.write();
                        w.backend = match e.value().as_str() {
                            "av1-nvenc" => VideoBackend::Av1Nvenc,
                            "hevc" => VideoBackend::HevcNvenc,
                            "h264" => VideoBackend::H264Nvenc,
                            "vt-hevc" => VideoBackend::VtHevc,
                            "qsv-hevc" => VideoBackend::QsvHevc,
                            "qsv-av1" => VideoBackend::QsvAv1,
                            "amf-hevc" => VideoBackend::AmfHevc,
                            "amf-av1" => VideoBackend::AmfAv1,
                            "x264" => VideoBackend::CpuX264,
                            "x265" => VideoBackend::CpuX265,
                            "av1" => VideoBackend::CpuAv1,
                            _ => VideoBackend::Auto,
                        };
                        if w.backend != VideoBackend::CpuAv1
                            && matches!(w.nvenc_preset, NvencPreset::P7 | NvencPreset::P8 | NvencPreset::P9)
                        {
                            w.nvenc_preset = NvencPreset::P6;
                        }
                    },
                    if copy_video {
                        option { selected: true, "Video copied unchanged" }
                    } else {
                        option { value: "auto", selected: backend == VideoBackend::Auto, "Automatic (best available)" }
                        if has(|c| c.av1_nvenc_usable) {
                            option { value: "av1-nvenc", selected: backend == VideoBackend::Av1Nvenc, "NVIDIA AV1 (NVENC)" }
                        }
                        if has(|c| c.hevc_nvenc) {
                            option { value: "hevc", selected: backend == VideoBackend::HevcNvenc, "NVIDIA HEVC (NVENC)" }
                        }
                        if has(|c| c.h264_nvenc) {
                            option { value: "h264", selected: backend == VideoBackend::H264Nvenc, "NVIDIA H.264 (NVENC)" }
                        }
                        if has(|c| c.vt_hevc) {
                            option { value: "vt-hevc", selected: backend == VideoBackend::VtHevc, "Apple HEVC (VideoToolbox)" }
                        }
                        if has(|c| c.qsv_hevc) {
                            option { value: "qsv-hevc", selected: backend == VideoBackend::QsvHevc, "Intel HEVC (Quick Sync)" }
                        }
                        if has(|c| c.qsv_av1_usable) {
                            option { value: "qsv-av1", selected: backend == VideoBackend::QsvAv1, "Intel AV1 (Quick Sync)" }
                        }
                        if has(|c| c.amf_hevc) {
                            option { value: "amf-hevc", selected: backend == VideoBackend::AmfHevc, "AMD HEVC (AMF)" }
                        }
                        if has(|c| c.amf_av1_usable) {
                            option { value: "amf-av1", selected: backend == VideoBackend::AmfAv1, "AMD AV1 (AMF)" }
                        }
                        option { value: "x264", selected: backend == VideoBackend::CpuX264, "CPU H.264 (x264)" }
                        option { value: "x265", selected: backend == VideoBackend::CpuX265, "CPU HEVC (x265, slow)" }
                        if has(|c| c.svt_av1) {
                            option { value: "av1", selected: backend == VideoBackend::CpuAv1, "CPU AV1 (SVT, slowest)" }
                        }
                    }
                }
            }
            if !copy_video {
                Field { label: "Speed", hint: "Slower presets make smaller files at the same quality.",
                    select {
                        class: SELECT_CLS,
                        onchange: move |e: FormEvent| {
                            state.write().nvenc_preset = match e.value().as_str() {
                                "p3" => NvencPreset::P3,
                                "p4" => NvencPreset::P4,
                                "p6" => NvencPreset::P6,
                                "p7" => NvencPreset::P7,
                                "p8" => NvencPreset::P8,
                                "p9" => NvencPreset::P9,
                                _ => NvencPreset::P5,
                            };
                        },
                        option { value: "p3", selected: preset == NvencPreset::P3, "Fast" }
                        option { value: "p4", selected: preset == NvencPreset::P4, "Medium" }
                        option { value: "p5", selected: preset == NvencPreset::P5, "Slow" }
                        option { value: "p6", selected: preset == NvencPreset::P6, "Slower" }
                        if backend == VideoBackend::CpuAv1 {
                            option { value: "p7", selected: preset == NvencPreset::P7, "Very slow (SVT 6)" }
                            option { value: "p8", selected: preset == NvencPreset::P8, "Very slow (SVT 5)" }
                            option { value: "p9", selected: preset == NvencPreset::P9, "Slowest (SVT 4)" }
                        }
                    }
                }
                if preserve {
                    p { class: "rounded-md bg-secondary px-3 py-2 text-xs leading-snug text-muted-foreground",
                        "Preserve quality picks the quality per file and keeps every audio and subtitle track. Turn it off to set quality, tracks, film grain and extra flags yourself."
                    }
                } else {
                    Field { label: "Video quality", value: format!("{cq_term} {shown_cq}"),
                        Slider {
                            class: "w-full",
                            min: 18.0,
                            max: 40.0,
                            step: 1.0,
                            value: cq_drag().unwrap_or(58.0 - cq as f64),
                            oninput: move |e: FormEvent| {
                                if let Ok(v) = e.value().parse::<f64>() {
                                    cq_drag.set(Some(v));
                                }
                            },
                            onchange: move |e: FormEvent| {
                                cq_drag.set(None);
                                if let Ok(v) = e.value().parse::<f64>() {
                                    state.write().cq = (58.0 - v).clamp(18.0, 40.0) as u32;
                                }
                            },
                        }
                        SliderEnds { left: "Smaller file", right: "Better quality" }
                    }
                }
            }
            Field { label: "Audio", hint: audio_hint,
                select {
                    class: SELECT_CLS,
                    onchange: move |e: FormEvent| {
                        state.write().opus_bps = match e.value().as_str() {
                            "off" => None,
                            v => v.parse::<u32>().ok().map(|k| k * 1000),
                        };
                    },
                    option { value: "off", selected: opus_bps.is_none(), "Keep original audio" }
                    for kbps in shrinkr_core::pipeline::OPUS_TARGETS_KBPS {
                        option {
                            value: "{kbps}",
                            selected: opus_bps == Some(kbps * 1000),
                            "Opus {kbps} kbps"
                        }
                    }
                }
            }
            Toggle {
                label: "Audio only",
                checked: copy_video,
                hint: "Copy the video untouched and only re-encode the audio.",
                on_change: move |v| {
                    let mut w = state.write();
                    if v {
                        if w.backend != VideoBackend::CopyVideo {
                            w.last_video_backend = w.backend;
                        }
                        w.backend = VideoBackend::CopyVideo;
                        if w.opus_bps.is_none() {
                            w.opus_bps = Some(192_000);
                        }
                    } else {
                        w.backend = if w.last_video_backend == VideoBackend::CopyVideo {
                            VideoBackend::Auto
                        } else {
                            w.last_video_backend
                        };
                    }
                },
            }
            if !preserve {
                Toggle {
                    label: "Keep subtitles",
                    checked: keep_subs,
                    on_change: move |v| state.write().keep_subs = v,
                }
                Toggle {
                    label: "Keep every audio track",
                    checked: all_audio,
                    hint: "Off keeps only the first track (e.g. drops a second language).",
                    on_change: move |v| state.write().all_audio = v,
                }
                if has(|c| c.svt_av1) {
                    Toggle {
                        label: "Film-grain synthesis",
                        checked: film_grain,
                        hint: "CPU AV1 only. Rebuilds grain instead of storing it — much smaller grainy videos.",
                        on_change: move |v| state.write().film_grain = v,
                    }
                }
            }
            Field { label: "Files at once", hint: "More helps CPU encoders. A GPU is shared by every job.",
                div { class: "flex gap-0.5 rounded-md bg-secondary p-0.5",
                    for n in 1..=4usize {
                        button {
                            key: "{n}",
                            class: seg_cls(parallel == n),
                            onclick: move |_| state.write().parallel = n,
                            "{n}"
                        }
                    }
                }
            }
            if !preserve {
                Field {
                    label: "Extra FFmpeg options",
                    hint: "Added to every video encode. Estimates ignore them. Input, mapping and output options aren't allowed.",
                    input {
                        class: "{INPUT_CLS} font-mono text-xs",
                        r#type: "text",
                        placeholder: "-tune grain -maxrate 8M",
                        value: "{extra_args}",
                        oninput: move |e: FormEvent| state.write().extra_args = e.value(),
                    }
                }
            }
        }
    }
}

/// Resolution policy picker shared by video and photos. "Custom" reveals
/// a width × height box (downscale-only, aspect kept). Field text lives
/// in local signals so half-typed numbers never clamp under the cursor.
#[component]
fn ScalePicker(value: ScalePolicy, on_change: EventHandler<ScalePolicy>) -> Element {
    let is_custom = matches!(value, ScalePolicy::Custom(_, _));
    let mut wtext = use_signal(move || match value {
        ScalePolicy::Custom(w, _) => w.to_string(),
        _ => String::new(),
    });
    let mut htext = use_signal(move || match value {
        ScalePolicy::Custom(_, h) => h.to_string(),
        _ => String::new(),
    });
    let side = |text: String, fallback: u32| -> u32 {
        text.parse::<u32>()
            .map(|v| v.clamp(16, 8192))
            .unwrap_or(fallback.clamp(16, 8192))
    };
    let box_now = move || match value {
        ScalePolicy::Custom(w, h) => (side(wtext(), w), side(htext(), h)),
        _ => (side(wtext(), 1920), side(htext(), 1080)),
    };
    rsx! {
        div { class: "flex flex-col gap-2",
            select {
                class: SELECT_CLS,
                onchange: move |e: FormEvent| match e.value().as_str() {
                    "1080p" => on_change.call(ScalePolicy::Force1080p),
                    "720p" => on_change.call(ScalePolicy::Force720p),
                    "480p" => on_change.call(ScalePolicy::Force480p),
                    "custom" => {
                        let (w, h) = box_now();
                        wtext.set(w.to_string());
                        htext.set(h.to_string());
                        on_change.call(ScalePolicy::Custom(w, h));
                    }
                    _ => on_change.call(ScalePolicy::Preserve),
                },
                option { value: "preserve", selected: value == ScalePolicy::Preserve, "Keep original" }
                option { value: "1080p", selected: value == ScalePolicy::Force1080p, "Up to 1080p" }
                option { value: "720p", selected: value == ScalePolicy::Force720p, "Up to 720p" }
                option { value: "480p", selected: value == ScalePolicy::Force480p, "Up to 480p" }
                option { value: "custom", selected: is_custom, "Fit inside a custom size…" }
            }
            if is_custom {
                div { class: "flex items-center gap-2",
                    input {
                        class: "{INPUT_CLS} num w-24",
                        r#type: "number",
                        min: "16",
                        max: "8192",
                        "aria-label": "Maximum width",
                        placeholder: "Width",
                        value: "{wtext}",
                        oninput: move |e: FormEvent| {
                            let v = e.value();
                            wtext.set(v.clone());
                            if let Ok(w) = v.parse::<u32>() {
                                let (_, h) = box_now();
                                on_change.call(ScalePolicy::Custom(w.clamp(16, 8192), h));
                            }
                        },
                    }
                    span { class: "text-xs text-faint", "×" }
                    input {
                        class: "{INPUT_CLS} num w-24",
                        r#type: "number",
                        min: "16",
                        max: "8192",
                        "aria-label": "Maximum height",
                        placeholder: "Height",
                        value: "{htext}",
                        oninput: move |e: FormEvent| {
                            let v = e.value();
                            htext.set(v.clone());
                            if let Ok(h) = v.parse::<u32>() {
                                let (w, _) = box_now();
                                on_change.call(ScalePolicy::Custom(w, h.clamp(16, 8192)));
                            }
                        },
                    }
                    span { class: "text-xs text-faint", "px" }
                }
            }
        }
    }
}

// ──────────────────────────── Action bar ────────────────────────────

#[component]
fn ShrinkActionBar() -> Element {
    let state = use_context::<Signal<AppState>>();
    let s = state.read();
    if s.executing {
        drop(s);
        return rsx! { ShrinkRunBar {} };
    }
    let restored: usize = s.pending.iter().map(|seg| seg.files.len()).sum();
    let queue_restoring = s.queue_restoring;
    let files = s.files.len();
    let eligible = s.eligible().len();
    let (src, out, _, secs) = s.estimate();
    let scan_busy = s.scanning || s.probing;
    let optimize_busy = s.optimize_executing || s.optimize_queued.is_some();
    let n_retry = s.retry_files().len();
    let preserve = s.preserve_quality && s.has_videos();
    let muted_n = s
        .files
        .iter()
        .filter(|f| s.muted_codecs.contains(&f.vcodec))
        .count();
    let audio_only = s.backend == VideoBackend::CopyVideo && s.effective_opus().is_some();
    let skip_efficient = s.skip_efficient;
    drop(s);

    if queue_restoring {
        return rsx! {
            ActionBar {
                div { class: "flex flex-1 items-center gap-2 text-[13px] text-muted-foreground",
                    Spinner { class: "size-4" }
                    "Restoring the queue from your last session…"
                }
            }
        };
    }
    if restored > 0 {
        let label = format!("Resume {}", plural(restored, "file"));
        return rsx! {
            ActionBar {
                p { class: "flex-1 text-[13px] text-muted-foreground",
                    "Resume the unfinished queue, or discard it to start fresh. Your files aren't touched either way."
                }
                Button {
                    variant: ButtonVariant::Ghost,
                    class: "h-10 px-4",
                    onclick: move |_| crate::discard_restored(state),
                    "Discard queue"
                }
                Button {
                    variant: ButtonVariant::Default,
                    class: "h-10 px-5 text-[14px] font-semibold",
                    disabled: optimize_busy,
                    onclick: move |_| crate::resume_queue_clicked(state, crate::pump_tx(&state)),
                    Play { class: "size-4" }
                    "{label}"
                }
            }
        };
    }

    let blocked = if scan_busy {
        Some("Wait for the files to finish loading")
    } else if optimize_busy {
        Some("Optimize is running — Shrink starts after it")
    } else {
        None
    };
    let button_label = if eligible == 0 {
        "Shrink".to_string()
    } else {
        format!("Shrink {}", plural(eligible, "file"))
    };
    let hint = if muted_n > 0 {
        format!("{} left out by type — click a type above to include it.", plural(muted_n, "file"))
    } else if audio_only {
        "Audio-only passes skip files without an audio track.".to_string()
    } else if skip_efficient {
        "Try another goal, lower the minimum saving, or turn off “With little to gain”.".to_string()
    } else {
        "These files are already as small as these settings can make them.".to_string()
    };
    let retry_label = format!("Retry {}", plural(n_retry, "failed file"));
    let time_tip = if preserve {
        "Excludes the final quality check; a result that fails it is discarded."
    } else {
        ""
    };
    rsx! {
        ActionBar {
            if files == 0 {
                p { class: "flex-1 text-[13px] text-muted-foreground",
                    "Add files to see how much space you'll get back."
                }
            } else if eligible == 0 {
                div { class: "flex min-w-0 flex-1 items-start gap-3",
                    CircleAlert { class: "mt-0.5 size-4 shrink-0 text-warning" }
                    div { class: "flex min-w-0 flex-col",
                        p { class: "text-[13px] font-medium text-foreground", "Nothing to shrink with these settings" }
                        p { class: "truncate text-xs text-muted-foreground", "{hint}" }
                    }
                }
            } else {
                div { class: "flex min-w-0 flex-1 flex-col gap-2",
                    div { class: "num flex items-baseline gap-2 text-[13px]",
                        span { class: "font-semibold text-foreground", "{human_bytes(src)}" }
                        span { class: "text-faint", "→" }
                        span { class: "font-semibold text-foreground", "~{human_bytes(out)}" }
                        span { class: if out < src { "font-semibold text-success" } else { "font-semibold text-warning" }, "{pct_change(src, out)}" }
                        span { class: "ml-auto text-xs text-muted-foreground", title: "{time_tip}",
                            "{eligible} of {files} · {about_time(secs)}"
                        }
                    }
                    ShrinkMeter { src, out }
                }
            }
            if n_retry > 0 {
                Button {
                    variant: ButtonVariant::Outline,
                    class: "h-10 px-4",
                    disabled: optimize_busy,
                    onclick: move |_| crate::retry_clicked(state, crate::pump_tx(&state)),
                    RotateCcw { class: "size-4" }
                    "{retry_label}"
                }
            }
            Button {
                variant: ButtonVariant::Default,
                class: "h-10 min-w-40 px-5 text-[14px] font-semibold",
                disabled: eligible == 0 || blocked.is_some(),
                title: blocked.map(|b| b.to_string()),
                onclick: move |_| crate::process_clicked(state, crate::pump_tx(&state)),
                "{button_label}"
            }
        }
    }
}

/// The action bar while a batch runs: progress, what's left, and the
/// controls for this run.
#[component]
fn ShrinkRunBar() -> Element {
    let state = use_context::<Signal<AppState>>();
    let s = state.read();
    let paused = s.paused;
    let done = s.exec_done();
    let total = s.exec_total;
    let frac = s.exec_overall();
    let eta = s.queue_remaining_secs();
    let size = s.queue_size_estimate();
    let waiting: usize = {
        let guard = s.exec_skips.as_ref().and_then(|m| m.lock().ok());
        let in_set = |p: &std::path::Path| guard.as_ref().is_some_and(|g| g.contains(p));
        s.pending
            .iter()
            .flat_map(|seg| seg.files.iter())
            .filter(|f| !in_set(&f.path))
            .count()
    };
    let n_staged = s.staged.len();
    let n_queueable = s.queueable().len();
    let optimize_queued = s.optimize_queued.as_ref().map(|b| b.indices.len());
    drop(s);
    let mut headline = if paused {
        format!("Paused · {done} of {total} done")
    } else {
        format!("Shrinking · {done} of {total} done")
    };
    if waiting > 0 {
        headline.push_str(&format!(" · {waiting} waiting"));
    }
    let detail = match (eta, size) {
        (Some(t), Some((a, b))) => format!(
            "{} left · {} → ~{}",
            about_time(t),
            human_bytes(a),
            human_bytes(b)
        ),
        (Some(t), None) => format!("{} left", about_time(t)),
        (None, Some((a, b))) => format!("{} → ~{}", human_bytes(a), human_bytes(b)),
        (None, None) => String::new(),
    };
    let pct_label = format!("{:.0}%", frac * 100.0);
    let then_label = optimize_queued.map(|n| format!("Then optimize {}", plural(n, "file")));
    let staged_label = format!("Queue {} added", plural(n_staged, "file"));
    let more_label = format!("Queue {} more", n_queueable);
    rsx! {
        ActionBar {
            div { class: "flex min-w-0 flex-1 flex-col gap-2",
                div { class: "num flex items-baseline gap-3 text-[13px]",
                    span { class: "font-semibold text-foreground", "{headline}" }
                    span { class: "font-semibold text-primary", "{pct_label}" }
                    span { class: "ml-auto truncate text-xs text-muted-foreground", "{detail}" }
                }
                RunMeter { frac, paused }
            }
            if let Some(then_label) = then_label {
                span { class: "flex shrink-0 items-center gap-1 rounded-full bg-secondary py-1 pl-3 pr-1 text-xs text-muted-foreground",
                    "{then_label}"
                    button {
                        class: ROW_BTN_CLS,
                        title: "Don't run Optimize afterwards",
                        onclick: move |_| crate::jobs::cancel_queued_optimize(state),
                        X { class: "size-3" }
                    }
                }
            }
            if n_staged > 0 {
                Button {
                    variant: ButtonVariant::Default,
                    class: "h-10 px-4",
                    title: "Run the files you added during this batch, with the current settings",
                    onclick: move |_| crate::add_staged_clicked(state),
                    "{staged_label}"
                }
            }
            if n_queueable > 0 {
                Button {
                    variant: ButtonVariant::Outline,
                    class: "h-10 px-4",
                    title: "Queue files from the list that aren't part of this run (low-gain files run with a warning)",
                    onclick: move |_| crate::queue_clicked(state),
                    "{more_label}"
                }
            }
            Button {
                variant: ButtonVariant::Secondary,
                class: "h-10 px-4",
                onclick: move |_| crate::jobs::pause_exec(state),
                if paused {
                    Play { class: "size-4" }
                    "Resume"
                } else {
                    Pause { class: "size-4" }
                    "Pause"
                }
            }
            Button {
                variant: ButtonVariant::Outline,
                class: "h-10 px-4 text-destructive hover:text-destructive",
                title: "Stop now. Files already finished are kept; the one in progress is discarded.",
                onclick: move |_| crate::jobs::cancel_exec(state),
                Square { class: "size-3.5" }
                "Stop"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_level_spans_the_slider() {
        assert_eq!(quality_level(40), 0);
        assert_eq!(quality_level(18), 100);
        assert_eq!(quality_level(29), 50);
    }

    #[test]
    fn short_verdicts_are_plain() {
        let skip = |r: &str| Preflight::Skip { reason: r.to_string() };
        assert_eq!(short_verdict(&skip("already small (12 KB)"), 100, 100, false).0, "Already small");
        assert_eq!(
            short_verdict(&skip("est. 63 MB → 118 MB (+88% larger; below 10% saving threshold; h264)"), 63, 118, false).0,
            "Would get bigger"
        );
        assert_eq!(short_verdict(&skip("5% < 10% threshold"), 100, 95, false).0, "Saves only 5%");
        assert_eq!(short_verdict(&skip("whatever"), 100, 50, true).0, "Left out by type");
        let shrink = Preflight::Shrink { reason: String::new() };
        assert_eq!(short_verdict(&shrink, 100, 58, false).0, "42% smaller");
    }
}
