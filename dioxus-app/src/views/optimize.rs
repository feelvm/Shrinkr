//! Optimize page: PDFs and lossless PNG/JPEG recompression. Same shape as
//! the other tools — files left, settings right, one action bar.

use super::common::*;
use crate::components::ui::{Button, ButtonVariant, Spinner};
use crate::state::{self, AppState, OutputDirTarget};
use dioxus::document;
use dioxus::prelude::*;
use icons::{Pause, Play, Square, Trash2, X};
use shrinkr_core::media::human_bytes;
use shrinkr_core::optimize::OptimizeLevel;
use shrinkr_core::pdf::PdfPreset;

#[component]
pub fn OptimizePage() -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let s = state.read();
    let total = s.optimize_files.len();
    let scanning = s.optimize_scanning;
    let locked = s.optimize_executing || s.optimize_queued.is_some();
    let bytes: u64 = s.optimize_files.iter().map(|f| f.bytes).sum();
    drop(s);
    let nothing = total == 0 && !scanning;
    let summary = if total == 0 {
        "Shrink PDFs, and recompress PNG and JPEG without changing a pixel.".to_string()
    } else {
        format!("{} · {}", plural(total, "file"), human_bytes(bytes))
    };
    rsx! {
        div { class: "flex min-h-0 flex-1 flex-col",
            div { class: "flex min-h-0 flex-1",
                DropSurface { mode: ImportMode::Optimize, class: "flex min-w-0 flex-1 flex-col",
                    PageHeader { title: "Optimize", summary,
                        if scanning {
                            span { class: "mr-2 flex items-center gap-2 text-xs text-muted-foreground",
                                Spinner { class: "size-3.5" }
                                "Looking for files…"
                            }
                        }
                        if !nothing {
                            ImportButtons { mode: ImportMode::Optimize, disabled: locked }
                            Button {
                                variant: ButtonVariant::Ghost,
                                class: "h-8 px-2.5 text-muted-foreground",
                                disabled: total == 0 || locked,
                                onclick: move |_| {
                                    let mut w = state.write();
                                    if !w.optimize_executing && w.optimize_queued.is_none() {
                                        w.optimize_files.clear();
                                        w.optimize_done = 0;
                                        w.optimize_run.clear();
                                        w.optimize_summary = None;
                                    }
                                },
                                Trash2 { class: "size-4" }
                                "Clear"
                            }
                        }
                    }
                    if nothing {
                        EmptyDrop { mode: ImportMode::Optimize, title: "Add PDFs and images to optimize" }
                    } else {
                        OptimizeSummaryStrip {}
                        OptimizeList {}
                    }
                }
                aside { class: "w-[340px] shrink-0 overflow-y-auto border-l border-border bg-card",
                    OptimizeSettings {}
                }
            }
            OptimizeActionBar {}
        }
    }
}

/// Results of the last finished batch, above the list.
#[component]
fn OptimizeSummaryStrip() -> Element {
    let state = use_context::<Signal<AppState>>();
    let Some(sum) = state.read().optimize_summary.clone() else {
        return rsx! {};
    };
    let saved = sum.saved_bytes();
    let saved_label = format!("{} saved ({:.1}%)", human_bytes(saved), sum.saved_pct());
    let mut parts = vec![plural(sum.files, "file")];
    if sum.skipped > 0 {
        parts.push(format!("{} had nothing to gain", sum.skipped));
    }
    if sum.errors > 0 {
        parts.push(plural(sum.errors, "error"));
    }
    let line = parts.join(" · ");
    let sizes = format!("{} → {}", human_bytes(sum.start_bytes), human_bytes(sum.output_bytes));
    rsx! {
        div { class: "num flex shrink-0 flex-wrap items-baseline gap-x-4 gap-y-1 border-b border-border bg-success/5 px-5 py-3",
            span { class: "text-[13px] font-semibold text-foreground", "Last run" }
            span { class: if saved > 0 { "text-[13px] font-semibold text-success" } else { "text-[13px] font-semibold text-muted-foreground" }, "{saved_label}" }
            span { class: "text-xs text-muted-foreground", "{sizes}" }
            span { class: if sum.errors > 0 { "text-xs text-destructive" } else { "text-xs text-muted-foreground" }, "{line}" }
        }
    }
}

const OPT_ROW_H: usize = 40;
const OPT_ROWS_VISIBLE: usize = 24;

#[component]
fn OptimizeList() -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let mut top = use_signal(|| 0usize);
    use_effect(move || {
        if state.read().optimize_files.is_empty() && *top.peek() != 0 {
            top.set(0);
        }
    });
    let s = state.read();
    let total = s.optimize_files.len();
    let executing = s.optimize_executing;
    let locked = executing || s.optimize_queued.is_some();
    let win = crate::list_window(total, top(), OPT_ROWS_VISIBLE, OPT_ROW_H);
    let rows: Vec<(usize, state::OptimizeItem)> = (win.start..win.end)
        .map(|i| (i, s.optimize_files[i].clone()))
        .collect();
    drop(s);
    rsx! {
        div { class: "flex h-8 shrink-0 items-center gap-4 border-b border-border px-5 text-xs text-faint",
            span { class: "min-w-0 flex-1", "Name" }
            span { class: "w-14", "Type" }
            span { class: "w-20 text-right", "Size" }
            span { class: "w-40", "Result" }
            span { class: "w-6" }
        }
        div {
            id: "optimize-files",
            class: "min-h-0 flex-1 overflow-y-auto",
            onscroll: move |_| {
                crate::spawn_coalesced_eval(
                    &crate::OPT_SCROLL_EVAL,
                    &crate::OPT_SCROLL_PENDING,
                    50,
                    move || async move {
                        let script = format!(
                            "const el = document.getElementById('optimize-files'); \
                             if (!el) {{ dioxus.send(0); }} else {{ \
                             dioxus.send(Math.floor(el.scrollTop / {OPT_ROW_H})); }}"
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
                    let (result, tone) = if f.done && !f.no_gain && f.output_bytes > 0 {
                        (format!("{} → {}", pct_change(f.bytes, f.output_bytes), human_bytes(f.output_bytes)), "text-success")
                    } else {
                        let tone = if f.failed {
                            "text-destructive"
                        } else if f.done && !f.no_gain {
                            "text-success"
                        } else if f.frac > 0.0 {
                            "text-foreground"
                        } else {
                            "text-muted-foreground"
                        };
                        (f.status_text(executing), tone)
                    };
                    rsx! {
                        div {
                            key: "{f.path.display()}",
                            class: "flex items-center gap-4 border-b border-border/50 px-5",
                            style: "height: {OPT_ROW_H}px",
                            title: "{f.path.display()}",
                            span { class: "min-w-0 flex-1 truncate text-[13px] text-foreground", "{f.name()}" }
                            span { class: "w-14 shrink-0 text-xs text-muted-foreground", "{f.kind_label()}" }
                            span { class: "num w-20 shrink-0 text-right text-xs text-muted-foreground", "{human_bytes(f.bytes)}" }
                            span { class: "num w-40 shrink-0 truncate text-xs {tone}", "{result}" }
                            button {
                                class: ROW_BTN_CLS,
                                title: "Remove from the list",
                                disabled: locked,
                                onclick: move |_| {
                                    let mut w = state.write();
                                    if !w.optimize_executing && w.optimize_queued.is_none() && i < w.optimize_files.len() {
                                        w.optimize_files.remove(i);
                                    }
                                },
                                X { class: "size-3.5" }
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
fn OptimizeSettings() -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let s = state.read();
    let locked = s.optimize_executing || s.optimize_queued.is_some();
    let pdf = s.optimize_pdf_preset;
    let level = s.optimize_image_level;
    let replace = s.optimize_replace;
    let originals_hint = replace
        .then(|| "Each original is replaced only after the new file is verified.".to_string());
    let empty = s.optimize_files.is_empty();
    let has_pdf = s.optimize_files.iter().any(|f| f.kind == state::OptimizeKind::Pdf);
    let has_image = s.optimize_files.iter().any(|f| f.kind == state::OptimizeKind::Image);
    drop(s);
    let pdf_hint = match pdf {
        PdfPreset::Lossless => "Cleans up the file's structure. Pages and images are untouched.",
        PdfPreset::Balanced => "Also downsamples large images to about 200 dpi (JPEG quality 80).",
        PdfPreset::Small => "Stronger image downsampling (JPEG quality 66) for the smallest file.",
    };
    let image_hint = match level {
        OptimizeLevel::Balanced => "Lossless: every pixel stays the same.",
        OptimizeLevel::Max => "Still lossless, but tries harder — noticeably slower on big PNGs.",
    };
    rsx! {
        if empty || has_pdf {
            PanelSection { title: "PDFs",
                Field { label: "Compression", hint: pdf_hint,
                    div { class: "flex gap-0.5 rounded-md bg-secondary p-0.5",
                        for p in [PdfPreset::Lossless, PdfPreset::Balanced, PdfPreset::Small] {
                            button {
                                key: "{p.label()}",
                                class: seg_cls(pdf == p),
                                disabled: locked,
                                onclick: move |_| state.write().optimize_pdf_preset = p,
                                "{p.label()}"
                            }
                        }
                    }
                }
            }
        }
        if empty || has_image {
            PanelSection { title: "PNG and JPEG",
                Field { label: "Effort", hint: image_hint,
                    div { class: "flex gap-0.5 rounded-md bg-secondary p-0.5",
                        button { class: seg_cls(level == OptimizeLevel::Balanced), disabled: locked, onclick: move |_| state.write().optimize_image_level = OptimizeLevel::Balanced, "Balanced" }
                        button { class: seg_cls(level == OptimizeLevel::Max), disabled: locked, onclick: move |_| state.write().optimize_image_level = OptimizeLevel::Max, "Maximum" }
                    }
                }
            }
        }
        PanelSection { title: "Output",
            Field {
                label: "Originals",
                hint: originals_hint,
                div { class: "flex gap-0.5 rounded-md bg-secondary p-0.5",
                    button { class: seg_cls(!replace), disabled: locked, onclick: move |_| state.write().optimize_replace = false, "Keep" }
                    button { class: seg_cls(replace), disabled: locked, onclick: move |_| state.write().optimize_replace = true, "Replace" }
                }
            }
            if !replace {
                OutputDirField { target: OutputDirTarget::Optimize, disabled: locked }
            }
            if locked {
                p { class: "text-xs text-faint", "Settings are locked while this batch is queued or running." }
            }
        }
    }
}

#[component]
fn OptimizeActionBar() -> Element {
    let state = use_context::<Signal<AppState>>();
    let s = state.read();
    let executing = s.optimize_executing;
    let paused = s.optimize_paused;
    let done = s.optimize_done;
    let run_total = s.optimize_run.len();
    let queued = s.optimize_queued.as_ref().map(|b| b.indices.len());
    let ready = s.optimize_files.iter().filter(|f| f.runnable()).count();
    let total = s.optimize_files.len();
    let shrink_running = s.executing;
    drop(s);
    if executing {
        let frac = done as f64 / run_total.max(1) as f64;
        let headline = if paused {
            format!("Paused · {done} of {run_total} done")
        } else {
            format!("Optimizing · {done} of {run_total} done")
        };
        let pct = format!("{:.0}%", frac * 100.0);
        return rsx! {
            ActionBar {
                div { class: "flex min-w-0 flex-1 flex-col gap-2",
                    div { class: "num flex items-baseline gap-3 text-[13px]",
                        span { class: "font-semibold text-foreground", "{headline}" }
                        span { class: "font-semibold text-primary", "{pct}" }
                    }
                    RunMeter { frac, paused }
                }
                Button {
                    variant: ButtonVariant::Secondary,
                    class: "h-10 px-4",
                    onclick: move |_| crate::jobs::pause_optimize_exec(state),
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
                    onclick: move |_| crate::jobs::cancel_optimize(state),
                    Square { class: "size-3.5" }
                    "Stop"
                }
            }
        };
    }
    if let Some(n) = queued {
        let line = format!("{} queued — starts when the Shrink run finishes.", plural(n, "file"));
        return rsx! {
            ActionBar {
                p { class: "flex flex-1 items-center gap-2 text-[13px] text-muted-foreground",
                    Spinner { class: "size-4" }
                    "{line}"
                }
                Button {
                    variant: ButtonVariant::Outline,
                    class: "h-10 px-4",
                    onclick: move |_| crate::jobs::cancel_queued_optimize(state),
                    "Don't run"
                }
            }
        };
    }
    let label = if ready == 0 {
        "Optimize".to_string()
    } else if shrink_running {
        format!("Queue {}", plural(ready, "file"))
    } else {
        format!("Optimize {}", plural(ready, "file"))
    };
    let line = if total == 0 {
        "Add files to begin.".to_string()
    } else if shrink_running {
        "Shrink is running — these files will start when it finishes.".to_string()
    } else if ready == 0 {
        "Every file here has been processed. Add more, or clear the list.".to_string()
    } else {
        format!("{ready} of {total} ready")
    };
    rsx! {
        ActionBar {
            p { class: "num flex-1 text-[13px] text-muted-foreground", "{line}" }
            Button {
                variant: ButtonVariant::Default,
                class: "h-10 min-w-40 px-5 text-[14px] font-semibold",
                disabled: ready == 0,
                onclick: move |_| crate::optimize_clicked(state, crate::pump_tx(&state)),
                "{label}"
            }
        }
    }
}
