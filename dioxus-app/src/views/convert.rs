//! Convert page: each file picks its own output type in its row; the
//! panel holds what applies to all of them; the action bar runs and
//! stops the batch.

use super::common::*;
use crate::components::ui::{Button, ButtonVariant, Spinner};
use crate::state::{AppState, OutputDirTarget};
use dioxus::document;
use dioxus::prelude::*;
use icons::{Info, Square, Trash2, X};
use shrinkr_core::convert::MediaKind;
use shrinkr_core::media::human_bytes;

/// Fixed row height (window math depends on it).
const CONV_ROW_H: usize = 56;
const CONV_ROWS_VISIBLE: usize = 18;

#[component]
pub fn ConvertPage() -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let s = state.read();
    let total = s.convert_files.len();
    let scanning = s.convert_scanning;
    let executing = s.convert_executing;
    let bytes: u64 = s.convert_files.iter().map(|f| f.bytes).sum();
    drop(s);
    let nothing = total == 0 && !scanning;
    let summary = if total == 0 {
        "Change file types: video, audio, images, subtitles and documents.".to_string()
    } else {
        format!("{} · {}", plural(total, "file"), human_bytes(bytes))
    };
    rsx! {
        div { class: "flex min-h-0 flex-1 flex-col",
            div { class: "flex min-h-0 flex-1",
                DropSurface { mode: ImportMode::Convert, class: "flex min-w-0 flex-1 flex-col",
                    PageHeader { title: "Convert", summary,
                        if scanning {
                            span { class: "mr-2 flex items-center gap-2 text-xs text-muted-foreground",
                                Spinner { class: "size-3.5" }
                                "Reading files…"
                            }
                        }
                        if !nothing {
                            ImportButtons { mode: ImportMode::Convert, disabled: executing }
                            Button {
                                variant: ButtonVariant::Ghost,
                                class: "h-8 px-2.5 text-muted-foreground",
                                disabled: total == 0 || executing,
                                onclick: move |_| {
                                    let mut w = state.write();
                                    if !w.convert_executing {
                                        w.convert_files.clear();
                                        w.convert_done = 0;
                                    }
                                },
                                Trash2 { class: "size-4" }
                                "Clear"
                            }
                        }
                    }
                    if nothing {
                        EmptyDrop { mode: ImportMode::Convert, title: "Add files to convert" }
                    } else {
                        ConvertList {}
                    }
                }
                aside { class: "w-[340px] shrink-0 overflow-y-auto border-l border-border bg-card",
                    ConvertSettings {}
                }
            }
            ConvertActionBar {}
        }
    }
}

#[component]
fn ConvertList() -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let mut top = use_signal(|| 0usize);
    use_effect(move || {
        if state.read().convert_files.is_empty() && *top.peek() != 0 {
            top.set(0);
        }
    });
    let s = state.read();
    let executing = s.convert_executing;
    let total = s.convert_files.len();
    let win = crate::list_window(total, top(), CONV_ROWS_VISIBLE, CONV_ROW_H);
    let rows: Vec<(usize, crate::state::ConvertItem)> = (win.start..win.end)
        .map(|i| (i, s.convert_files[i].clone()))
        .collect();
    drop(s);
    rsx! {
        div {
            id: "convert-rows",
            class: "min-h-0 flex-1 overflow-y-auto",
            onscroll: move |_| {
                crate::spawn_coalesced_eval(
                    &crate::CONVERT_SCROLL_EVAL,
                    &crate::CONVERT_SCROLL_PENDING,
                    50,
                    move || async move {
                        let script = format!(
                            "const el = document.getElementById('convert-rows'); \
                             if (!el) {{ dioxus.send(0); }} else {{ \
                             dioxus.send(Math.floor(el.scrollTop / {CONV_ROW_H})); }}"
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
            for (i , f) in rows {
                {
                    let name = f.name();
                    let kind = f.kind.label().to_string();
                    let src = f.src_ext.clone();
                    let target = f.target_ext.clone();
                    let res = f.media.as_ref().map(|m| m.res_label()).unwrap_or_default();
                    let options = f.feasible_options();
                    let est = f.estimate_text();
                    let unconvertible = options.is_empty();
                    let stub_label = if !target.is_empty()
                        && !options.iter().any(|t| t.ext == target)
                    {
                        if f.is_source_format(&target) {
                            format!("No change (.{src})")
                        } else {
                            format!("{} (unavailable)", target.to_uppercase())
                        }
                    } else {
                        String::new()
                    };
                    let is_doc = f.kind == MediaKind::Document;
                    let video_opts: Vec<_> = options
                        .iter()
                        .filter(|t| !shrinkr_core::convert::is_audio_extract(f.kind, t.ext))
                        .cloned()
                        .collect();
                    let audio_opts: Vec<_> = options
                        .iter()
                        .filter(|t| shrinkr_core::convert::is_audio_extract(f.kind, t.ext))
                        .cloned()
                        .collect();
                    let grouped = !video_opts.is_empty() && !audio_opts.is_empty();
                    let kind = {
                        let mut k = kind;
                        if let Some(c) = k.get(..1) {
                            k = c.to_uppercase() + &k[1..];
                        }
                        k
                    };
                    let mut meta = vec![kind, human_bytes(f.bytes)];
                    if !res.is_empty() && res != "?" {
                        meta.push(res);
                    }
                    let meta = meta.join(" · ");
                    let status = f.status_text(executing);
                    let tone = if f.failed {
                        "text-destructive"
                    } else if f.done {
                        "text-success"
                    } else if f.frac > 0.0 {
                        "text-foreground"
                    } else {
                        "text-muted-foreground"
                    };
                    let bar = if f.failed {
                        "bg-destructive"
                    } else if f.done {
                        "bg-success"
                    } else {
                        "bg-primary"
                    };
                    let show_bar = f.frac > 0.0 || f.done;
                    let tip = format!("{}\n{}", f.path.display(), f.detail);
                    rsx! {
                        div {
                            key: "{f.path.display()}",
                            class: "relative flex items-center gap-4 border-b border-border/50 px-5",
                            style: "height: {CONV_ROW_H}px",
                            div { class: "flex min-w-0 flex-1 flex-col gap-0.5", title: "{tip}",
                                span { class: "truncate text-[13px] text-foreground", "{name}" }
                                span { class: "num truncate text-xs text-faint", "{meta}" }
                            }
                            div { class: "flex w-[300px] shrink-0 items-center gap-2",
                                span { class: "num w-12 shrink-0 text-right text-xs text-muted-foreground", ".{src}" }
                                span { class: "text-faint", "→" }
                                if unconvertible {
                                    span { class: "flex-1 text-xs text-destructive",
                                        if is_doc { "Needs LibreOffice" } else { "No output available" }
                                    }
                                } else {
                                    select {
                                        class: "{SELECT_CLS} flex-1",
                                        "aria-label": "Convert {name} to",
                                        disabled: executing,
                                        onchange: move |e: FormEvent| {
                                            let v = e.value();
                                            if let Some(item) = state.write().convert_files.get_mut(i) {
                                                item.target_ext = v;
                                                item.left_out = None;
                                            }
                                        },
                                        if !stub_label.is_empty() {
                                            option { value: "{target}", selected: true, "{stub_label}" }
                                        }
                                        if grouped {
                                            optgroup { label: "Video",
                                                for t in video_opts.iter() {
                                                    option { value: "{t.ext}", selected: t.ext == target, "{t.label} (.{t.ext})" }
                                                }
                                            }
                                            optgroup { label: "Extract the audio",
                                                for t in audio_opts.iter() {
                                                    option { value: "{t.ext}", selected: t.ext == target, "{t.label} (.{t.ext})" }
                                                }
                                            }
                                        } else {
                                            for t in options.iter() {
                                                option { value: "{t.ext}", selected: t.ext == target, "{t.label} (.{t.ext})" }
                                            }
                                        }
                                    }
                                }
                            }
                            div { class: "flex w-44 shrink-0 flex-col items-end gap-0.5",
                                if status.is_empty() {
                                    span { class: "num truncate text-xs text-muted-foreground", title: "{est}", "{est}" }
                                } else {
                                    span { class: "num text-xs {tone}", "{status}" }
                                }
                            }
                            button {
                                class: ROW_BTN_CLS,
                                title: "Remove from the list",
                                disabled: executing,
                                onclick: move |_| {
                                    let mut w = state.write();
                                    if !w.convert_executing && i < w.convert_files.len() {
                                        w.convert_files.remove(i);
                                    }
                                },
                                X { class: "size-3.5" }
                            }
                            if show_bar {
                                div { class: "absolute inset-x-0 bottom-0 h-0.5 bg-secondary",
                                    div { class: "h-full {bar}", style: "width: {f.frac * 100.0}%" }
                                }
                            }
                        }
                    }
                }
            }
            div { style: "height: {win.pad_bottom}px" }
        }
    }
}

#[component]
fn ConvertSettings() -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let s = state.read();
    let replace = s.convert_replace;
    let executing = s.convert_executing;
    let caps_ready = s.convert_caps_ready;
    let originals_hint = replace.then(|| {
        "Each original is replaced only after the converted file is verified.".to_string()
    });
    let bulk_groups = if executing {
        Vec::new()
    } else {
        s.convert_bulk_groups()
            .into_iter()
            .filter(|g| g.indices.len() > 1)
            .collect::<Vec<_>>()
    };
    drop(s);
    let (caps_summary, has_office) = if caps_ready {
        let c = shrinkr_core::convert::caps();
        (c.summary(), c.has_office())
    } else {
        (String::new(), true)
    };
    rsx! {
        if !bulk_groups.is_empty() {
            PanelSection { title: "Bulk convert",
                for group in bulk_groups {
                    {
                        let kind = group.kind;
                        let count = group.indices.len();
                        let current = group.current.clone();
                        let options = group.options.clone();
                        rsx! {
                            Field {
                                key: "{kind.label()}",
                                label: "{kind.label()}",
                                value: plural(count, "file"),
                                select {
                                    class: "{SELECT_CLS}",
                                    "aria-label": "Convert all {kind.label()} to",
                                    disabled: executing,
                                    onchange: move |e: FormEvent| {
                                        let v = e.value();
                                        if !v.is_empty() {
                                            state.write().apply_convert_bulk(kind, &v);
                                        }
                                    },
                                    if current.is_none() {
                                        option { value: "", selected: true, disabled: true, "Mixed formats" }
                                    }
                                    for opt in options.iter() {
                                        option {
                                            key: "{opt.ext}",
                                            value: "{opt.ext}",
                                            selected: current.as_deref() == Some(opt.ext.as_str()),
                                            "{opt.label}"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        PanelSection { title: "Output",
            Field {
                label: "Originals",
                hint: originals_hint,
                div { class: "flex gap-0.5 rounded-md bg-secondary p-0.5",
                    button { class: seg_cls(!replace), disabled: executing, onclick: move |_| state.write().convert_replace = false, "Keep" }
                    button { class: seg_cls(replace), disabled: executing, onclick: move |_| state.write().convert_replace = true, "Replace" }
                }
            }
            if !replace {
                OutputDirField { target: OutputDirTarget::Convert, disabled: executing }
            }
            p { class: "text-xs leading-snug text-faint",
                "Pick each file's new type in its row. Shrinkr copies streams when the new container allows it and only re-encodes when it has to."
            }
        }
        if !has_office {
            PanelSection { title: "Documents need LibreOffice",
                note: "Word, Excel, PowerPoint and PDF conversion uses LibreOffice. Install it to enable those rows; media and subtitles work without it.",
            }
        }
        PanelSection { title: "What converts to what",
            ul { class: "flex flex-col gap-1 text-xs leading-snug text-muted-foreground",
                li { "Video → another video format, or just its audio" }
                li { "Audio → audio" }
                li { "Image → image" }
                li { "Subtitles → subtitles" }
                li { "Documents, spreadsheets, slides → their own kind" }
            }
            if !caps_summary.is_empty() {
                div { class: "flex items-start gap-2 text-xs text-faint",
                    Info { class: "mt-0.5 size-3.5 shrink-0" }
                    span { "Only outputs this machine can write are offered. {caps_summary}" }
                }
            }
        }
    }
}

#[component]
fn ConvertActionBar() -> Element {
    let state = use_context::<Signal<AppState>>();
    let s = state.read();
    let executing = s.convert_executing;
    let total = s.convert_files.len();
    let ready = s.convert_files.iter().filter(|f| f.runnable()).count();
    let done_run = s.convert_done;
    let remaining_frac: f64 = s
        .convert_files
        .iter()
        .filter(|f| f.runnable())
        .map(|f| f.frac)
        .sum();
    let finished = s.convert_files.iter().filter(|f| f.done).count();
    let failed = s.convert_files.iter().filter(|f| f.failed).count();
    let unchanged = s
        .convert_files
        .iter()
        .filter(|f| f.left_out.is_some())
        .count();
    let eta = if executing {
        s.convert_remaining_secs()
    } else {
        s.convert_estimate_secs()
    };
    drop(s);
    if executing {
        let run_total = (done_run + ready).max(1);
        let frac = (done_run as f64 + remaining_frac) / run_total as f64;
        let pct = format!("{:.0}%", frac * 100.0);
        let headline = format!("Converting · {done_run} of {run_total} done");
        let eta_label = eta
            .map(|t| format!("{} left", about_time(t)))
            .unwrap_or_default();
        return rsx! {
            ActionBar {
                div { class: "flex min-w-0 flex-1 flex-col gap-2",
                    div { class: "num flex items-baseline gap-3 text-[13px]",
                        span { class: "font-semibold text-foreground", "{headline}" }
                        span { class: "font-semibold text-primary", "{pct}" }
                        if !eta_label.is_empty() {
                            span { class: "ml-auto truncate text-xs text-muted-foreground", "{eta_label}" }
                        }
                    }
                    RunMeter { frac }
                }
                Button {
                    variant: ButtonVariant::Outline,
                    class: "h-10 px-4 text-destructive hover:text-destructive",
                    title: "Stop after cancelling the file in progress. Finished files are kept.",
                    onclick: move |_| crate::jobs::cancel_convert(state),
                    Square { class: "size-3.5" }
                    "Stop"
                }
            }
        };
    }
    let label = if ready == 0 {
        "Convert".to_string()
    } else {
        format!("Convert {}", plural(ready, "file"))
    };
    let mut parts = vec![];
    if total > 0 {
        parts.push(format!("{ready} of {total} ready"));
    }
    if unchanged > 0 {
        parts.push(format!("{unchanged} unchanged"));
    }
    if finished > 0 {
        parts.push(format!("{finished} done"));
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    if ready > 0 {
        if let Some(t) = eta {
            parts.push(about_time(t));
        }
    }
    let line = if total == 0 {
        "Add files, then choose a new type for each.".to_string()
    } else {
        parts.join(" · ")
    };
    rsx! {
        ActionBar {
            p { class: "num flex-1 text-[13px] text-muted-foreground", "{line}" }
            Button {
                variant: ButtonVariant::Default,
                class: "h-10 min-w-40 px-5 text-[14px] font-semibold",
                disabled: ready == 0,
                onclick: move |_| crate::convert_clicked(state, crate::pump_tx(&state)),
                "{label}"
            }
        }
    }
}
