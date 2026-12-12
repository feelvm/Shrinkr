//! History page: everything Shrink has processed since installation, and
//! the space it gave back. The list is also what "Skip files already
//! processed" checks against, so the page says so.

use super::common::plural;
use crate::components::ui::{Button, ButtonVariant};
use crate::state::AppState;
use dioxus::document;
use dioxus::prelude::*;
use icons::Trash2;
use shrinkr_core::media::human_bytes;

const HISTORY_ROW_H: usize = 40;
const HISTORY_ROWS_VISIBLE: usize = 24;

#[component]
pub fn HistoryPage() -> Element {
    let state = use_context::<Signal<AppState>>();
    let revision = state.read().history_revision;
    let skip_processed = state.read().skip_processed;
    let mut entries = use_signal(crate::persist::history_entries);
    let mut seen_revision = use_signal(|| revision);
    let mut top = use_signal(|| 0usize);
    // Two clicks to clear: the ledger is the only record of what was
    // already shrunk, and losing it re-exposes files to a second lossy pass.
    let mut confirm = use_signal(|| false);
    use_effect(move || {
        let revision = state.read().history_revision;
        if revision != *seen_revision.peek() {
            seen_revision.set(revision);
            entries.set(crate::persist::history_entries());
        }
    });
    use_effect(move || {
        if entries.read().is_empty() && *top.peek() != 0 {
            top.set(0);
        }
    });
    let all = entries.read();
    let total = all.len();
    let saved = crate::persist::history_saved_bytes();
    let win = crate::list_window(total, top(), HISTORY_ROWS_VISIBLE, HISTORY_ROW_H);
    let now = crate::now_ms();
    let rows: Vec<(String, String, String, u64, String)> = (win.start..win.end)
        .map(|i| {
            let e = &all[i];
            let path = std::path::Path::new(&e.path);
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(e.path.as_str())
                .to_string();
            let folder = path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            let tip = format!("{}\n{}", e.path, crate::utc_stamp(e.processed_at_ms));
            (name, folder, tip, e.size, crate::age_label(e.processed_at_ms, now))
        })
        .collect();
    drop(all);
    let count_label = plural(total, "file");
    let saved_label = human_bytes(saved);
    let skip_note = if skip_processed {
        "Adding one of these files to Shrink again skips it while it's unchanged."
    } else {
        "Files here are not skipped right now — “Already processed by Shrinkr” is off in Shrink settings."
    };
    rsx! {
        div { class: "flex min-h-0 flex-1 flex-col",
            div { class: "flex shrink-0 flex-wrap items-end gap-x-10 gap-y-4 border-b border-border px-8 pb-6 pt-7",
                div { class: "flex flex-col gap-1",
                    span { class: "text-xs text-muted-foreground", "Space saved since installation" }
                    span { class: "num text-[40px] font-semibold leading-none tracking-tight text-success", "{saved_label}" }
                }
                div { class: "flex flex-col gap-1 pb-1",
                    span { class: "text-xs text-muted-foreground", "Files shrunk" }
                    span { class: "num text-xl font-semibold leading-none text-foreground", "{total}" }
                }
                div { class: "ml-auto flex max-w-sm flex-col items-end gap-2 pb-1",
                    p { class: "text-right text-xs leading-snug text-faint", "{skip_note}" }
                    if total > 0 {
                        if confirm() {
                            div { class: "flex items-center gap-2",
                                span { class: "text-xs text-muted-foreground", "Forget {count_label}?" }
                                Button {
                                    variant: ButtonVariant::Ghost,
                                    class: "h-8 px-3",
                                    onclick: move |_| confirm.set(false),
                                    "Keep"
                                }
                                Button {
                                    variant: ButtonVariant::Destructive,
                                    class: "h-8 px-3",
                                    onclick: move |_| {
                                        confirm.set(false);
                                        crate::clear_history_clicked(state);
                                    },
                                    "Clear history"
                                }
                            }
                        } else {
                            Button {
                                variant: ButtonVariant::Ghost,
                                class: "h-8 px-3 text-muted-foreground",
                                title: "Forget processed files (the files themselves aren't touched)",
                                onclick: move |_| confirm.set(true),
                                Trash2 { class: "size-4" }
                                "Clear history…"
                            }
                        }
                    }
                }
            }
            if total == 0 {
                div { class: "flex flex-1 flex-col items-center justify-center gap-2 text-center",
                    p { class: "text-base font-medium text-foreground", "Nothing shrunk yet" }
                    p { class: "max-w-sm text-sm text-muted-foreground",
                        "Files you shrink show up here with how much space they gave back."
                    }
                }
            } else {
                div { class: "flex h-8 shrink-0 items-center gap-4 border-b border-border px-8 text-xs text-faint",
                    span { class: "min-w-0 flex-1", "Name" }
                    span { class: "hidden w-72 lg:block", "Folder" }
                    span { class: "w-20 text-right", "Size" }
                    span { class: "w-24 text-right", "Shrunk" }
                }
                div {
                    id: "history-list",
                    class: "selectable min-h-0 flex-1 overflow-y-auto",
                    onscroll: move |_| {
                        crate::spawn_coalesced_eval(
                            &crate::HIST_SCROLL_EVAL,
                            &crate::HIST_SCROLL_PENDING,
                            50,
                            move || async move {
                                let script = format!(
                                    "const el = document.getElementById('history-list'); \
                                     if (!el) {{ dioxus.send(0); }} else {{ \
                                     dioxus.send(Math.floor(el.scrollTop / {HISTORY_ROW_H})); }}"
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
                    for (name , folder , tip , size , age) in rows {
                        div {
                            key: "{tip}",
                            class: "flex items-center gap-4 border-b border-border/50 px-8",
                            style: "height: {HISTORY_ROW_H}px",
                            title: "{tip}",
                            span { class: "min-w-0 flex-1 truncate text-[13px] text-foreground", "{name}" }
                            span { class: "hidden w-72 truncate text-xs text-faint lg:block", "{folder}" }
                            span { class: "num w-20 text-right text-xs text-muted-foreground", "{human_bytes(size)}" }
                            span { class: "num w-24 text-right text-xs text-faint", "{age}" }
                        }
                    }
                    div { style: "height: {win.pad_bottom}px" }
                }
            }
        }
    }
}
