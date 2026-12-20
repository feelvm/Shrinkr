//! Building blocks shared by every page: importing files (dialogs, drops,
//! launch arguments), the empty-state drop target, settings-panel rows,
//! the switch and segmented controls, and the meters in the action bar.

use crate::components::ui::{Button, ButtonVariant};
use crate::jobs::JobMsg;
use crate::state::{AppState, OutputDirTarget};
use dioxus::prelude::*;
use icons::{FolderPlus, Plus, X};
use std::path::PathBuf;

/// Which pipeline an import feeds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ImportMode {
    Shrink,
    Convert,
    Optimize,
}

impl ImportMode {
    /// What the page accepts, in the words of someone holding files.
    fn accepts(self) -> &'static str {
        match self {
            ImportMode::Shrink => "videos and photos",
            ImportMode::Convert => "videos, audio, images, subtitles and documents",
            ImportMode::Optimize => "PDFs, PNGs and JPEGs",
        }
    }

    fn verb(self) -> &'static str {
        match self {
            ImportMode::Shrink => "Shrink",
            ImportMode::Convert => "Convert",
            ImportMode::Optimize => "Optimize",
        }
    }
}

/// Whether a page currently refuses new files (its batch owns the list).
pub fn import_locked(s: &AppState, mode: ImportMode) -> bool {
    match mode {
        // Shrink always accepts: files added mid-run are staged for an
        // explicit "Queue" click instead of joining silently.
        ImportMode::Shrink => false,
        // The convert worker runs on row indices; new rows mid-run would
        // shift what it writes back.
        ImportMode::Convert => s.convert_executing,
        ImportMode::Optimize => s.optimize_executing || s.optimize_queued.is_some(),
    }
}

/// Send paths into a page's pipeline. Used by drops; the dialog buttons
/// call [`send_paths`] from their worker thread.
pub fn import_paths(state: Signal<AppState>, mode: ImportMode, paths: Vec<PathBuf>) {
    if paths.is_empty() || import_locked(&state.read(), mode) {
        return;
    }
    send_paths(crate::pump_tx(&state), mode, paths);
}

/// Thread-safe half of an import: only needs the pump sender.
fn send_paths(
    tx: futures_channel::mpsc::UnboundedSender<JobMsg>,
    mode: ImportMode,
    paths: Vec<PathBuf>,
) {
    match mode {
        ImportMode::Shrink => {
            let _ = tx.unbounded_send(JobMsg::TargetsAdded(paths));
        }
        ImportMode::Convert => crate::jobs::start_convert_scan(tx, paths),
        ImportMode::Optimize => crate::jobs::start_optimize_scan(tx, paths),
    }
}

/// Every extension the Shrink dialog should show by default: videos *and*
/// stills. (Separate "media"/"images" filters used to make the first one
/// the default, hiding every photo until the filter was switched.)
fn shrink_exts() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = shrinkr_core::media::MEDIA_EXTS.to_vec();
    for e in shrinkr_core::images::IMAGE_SHRINK_EXTS {
        if !v.contains(e) {
            v.push(e);
        }
    }
    v
}

/// "Add files…" + "Add folders…": the same two native dialogs on every
/// page, filtered to what that page accepts.
#[component]
pub fn ImportButtons(mode: ImportMode, #[props(default)] disabled: bool) -> Element {
    let state = use_context::<Signal<AppState>>();
    let parent = crate::dialog::DialogParent::capture(&dioxus::desktop::use_window());
    rsx! {
        div { class: "flex items-center gap-2",
            Button {
                variant: ButtonVariant::Outline,
                class: "h-8 px-3",
                disabled,
                onclick: move |_| {
                    let tx = crate::pump_tx(&state);
                    std::thread::spawn(move || {
                        let mut dlg = rfd::FileDialog::new();
                        if let Some(p) = &parent {
                            dlg = dlg.set_parent(p);
                        }
                        dlg = match mode {
                            ImportMode::Shrink => dlg
                                .add_filter("Videos and photos", &shrink_exts())
                                .add_filter("Videos", shrinkr_core::media::MEDIA_EXTS)
                                .add_filter("Photos", shrinkr_core::images::IMAGE_SHRINK_EXTS),
                            ImportMode::Convert => dlg
                                .add_filter("Convertible files", shrinkr_core::convert::CONVERT_EXTS),
                            ImportMode::Optimize => dlg
                                .add_filter("PDFs and images", &["pdf", "png", "jpg", "jpeg"]),
                        };
                        if let Some(paths) = dlg.pick_files() {
                            send_paths(tx, mode, paths);
                        }
                    });
                },
                Plus { class: "size-4" }
                "Add files"
            }
            Button {
                variant: ButtonVariant::Outline,
                class: "h-8 px-3",
                disabled,
                onclick: move |_| {
                    let tx = crate::pump_tx(&state);
                    std::thread::spawn(move || {
                        let mut dlg = rfd::FileDialog::new();
                        if let Some(p) = &parent {
                            dlg = dlg.set_parent(p);
                        }
                        if let Some(paths) = dlg.pick_folders() {
                            send_paths(tx, mode, paths);
                        }
                    });
                },
                FolderPlus { class: "size-4" }
                "Add folder"
            }
        }
    }
}

/// A region that takes OS file drops for one page. While something is
/// dragged over it, an outline and a one-line caption say where the files
/// will go — the whole files column is the target, not a small strip.
#[component]
pub fn DropSurface(
    mode: ImportMode,
    #[props(into, default)] class: String,
    children: Element,
) -> Element {
    let state = use_context::<Signal<AppState>>();
    let mut over = use_signal(|| false);
    let locked = import_locked(&state.read(), mode);
    rsx! {
        div {
            class: "relative {class}",
            ondragenter: move |_| over.set(true),
            ondragleave: move |_| over.set(false),
            ondragover: move |evt| {
                evt.prevent_default();
                if !over() {
                    over.set(true);
                }
            },
            ondrop: move |evt| {
                evt.prevent_default();
                over.set(false);
                import_paths(state, mode, crate::dropped_paths(&evt));
            },
            {children}
            if over() {
                div { class: "pointer-events-none absolute inset-2 z-20 flex items-center justify-center rounded-xl border-2 border-dashed border-primary bg-background/80",
                    p { class: "text-base font-medium text-foreground",
                        if locked {
                            "Wait for the current batch to finish"
                        } else {
                            "Drop to add to {mode.verb()}"
                        }
                    }
                }
            }
        }
    }
}

/// The empty files column: one large, explicit target with the same two
/// buttons the header carries.
#[component]
pub fn EmptyDrop(mode: ImportMode, #[props(into)] title: String) -> Element {
    rsx! {
        div { class: "flex flex-1 items-center justify-center p-8",
            div { class: "flex w-full max-w-lg flex-col items-center gap-4 rounded-2xl border-2 border-dashed border-input px-8 py-14 text-center",
                p { class: "text-lg font-semibold text-foreground", "{title}" }
                p { class: "max-w-sm text-sm text-muted-foreground",
                    "Drag {mode.accepts()} onto this window, or pick them. Folders are searched, including subfolders."
                }
                ImportButtons { mode }
            }
        }
    }
}

/// Page title row above the files column.
#[component]
pub fn PageHeader(
    #[props(into)] title: String,
    #[props(into)] summary: String,
    children: Element,
) -> Element {
    rsx! {
        div { class: "flex min-h-14 shrink-0 flex-wrap items-center gap-x-4 gap-y-2 border-b border-border px-5 py-2.5",
            div { class: "flex min-w-0 flex-col",
                h1 { class: "text-base font-semibold leading-tight", "{title}" }
                p { class: "num truncate text-xs text-muted-foreground", "{summary}" }
            }
            div { class: "ml-auto flex items-center gap-2", {children} }
        }
    }
}

/// A titled block in a settings panel.
#[component]
pub fn PanelSection(
    #[props(into)] title: String,
    #[props(into, default)] note: Option<String>,
    children: Element,
) -> Element {
    rsx! {
        section { class: "flex flex-col gap-3 border-b border-border px-5 py-4",
            div { class: "flex flex-col gap-0.5",
                h2 { class: "text-[13px] font-semibold text-foreground", "{title}" }
                if let Some(n) = note {
                    p { class: "text-xs leading-snug text-muted-foreground", "{n}" }
                }
            }
            {children}
        }
    }
}

/// Label + control (+ optional hint below). The label sits above so long
/// names never squeeze the control.
#[component]
pub fn Field(
    #[props(into)] label: String,
    #[props(into, default)] value: Option<String>,
    #[props(into, default)] hint: Option<String>,
    children: Element,
) -> Element {
    rsx! {
        div { class: "flex flex-col gap-1.5",
            div { class: "flex items-baseline justify-between gap-2",
                span { class: "text-xs font-medium text-muted-foreground", "{label}" }
                if let Some(v) = value {
                    span { class: "num text-xs font-medium text-foreground", "{v}" }
                }
            }
            {children}
            if let Some(h) = hint {
                p { class: "text-xs leading-snug text-faint", "{h}" }
            }
        }
    }
}

/// Destination folder control for keep-originals batches. Shows the
/// current folder (or "Next to originals"), opens a native folder picker
/// on click, and offers a clear button once a folder is chosen.
#[component]
pub fn OutputDirField(#[props(default)] disabled: bool, target: OutputDirTarget) -> Element {
    let mut state = use_context::<Signal<AppState>>();
    let parent = crate::dialog::DialogParent::capture(&dioxus::desktop::use_window());
    let dir = state
        .read()
        .output_dir(target)
        .map(std::path::Path::to_path_buf);
    let text = dir
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "Next to originals".to_string());
    let has_dir = dir.is_some();
    let start = dir.clone();
    rsx! {
        Field { label: "Save to",
            div { class: "flex min-w-0 items-center gap-1.5",
                span {
                    class: "min-w-0 flex-1 truncate text-xs text-muted-foreground",
                    title: "{text}",
                    "{text}"
                }
                button {
                    r#type: "button",
                    class: "inline-flex h-8 shrink-0 items-center rounded-md border border-input bg-secondary px-2.5 text-xs font-medium text-foreground outline-none hover:bg-accent focus-visible:ring-2 focus-visible:ring-ring/60 disabled:pointer-events-none disabled:opacity-50",
                    disabled,
                    "aria-label": "Choose output folder",
                    onclick: move |_| {
                        let tx = crate::pump_tx(&state);
                        let start = start.clone();
                        std::thread::spawn(move || {
                            let mut dlg = rfd::FileDialog::new();
                            if let Some(p) = &parent {
                                dlg = dlg.set_parent(p);
                            }
                            if let Some(s) = &start {
                                if s.is_dir() {
                                    dlg = dlg.set_directory(s);
                                }
                            }
                            if let Some(path) = dlg.pick_folder() {
                                let _ = tx.unbounded_send(JobMsg::OutputDirPicked { target, dir: path });
                            }
                        });
                    },
                    if has_dir { "Change" } else { "Choose" }
                }
                if has_dir {
                    button {
                        r#type: "button",
                        class: "inline-flex h-8 w-8 shrink-0 items-center justify-center rounded-md border border-input bg-secondary text-muted-foreground outline-none hover:bg-accent hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring/60 disabled:pointer-events-none disabled:opacity-50",
                        disabled,
                        "aria-label": "Save next to originals",
                        onclick: move |_| state.write().set_output_dir(target, None),
                        X { class: "size-3.5" }
                    }
                }
            }
        }
    }
}

/// A whole-row switch: the label says what turning it on does, the hint
/// says the consequence. Clicking anywhere on the row toggles it.
#[component]
pub fn Toggle(
    #[props(into)] label: String,
    checked: bool,
    #[props(default)] disabled: bool,
    #[props(into, default)] hint: Option<String>,
    on_change: EventHandler<bool>,
) -> Element {
    let track = if checked {
        "bg-primary"
    } else {
        "bg-input"
    };
    let knob = if checked {
        "translate-x-4 bg-primary-foreground"
    } else {
        "translate-x-0 bg-foreground/80"
    };
    let row = if disabled {
        "cursor-not-allowed opacity-45"
    } else {
        "cursor-pointer"
    };
    rsx! {
        button {
            r#type: "button",
            role: "switch",
            "aria-checked": "{checked}",
            disabled,
            class: "group flex w-full items-start gap-3 rounded-md text-left outline-none focus-visible:ring-2 focus-visible:ring-ring/60 {row}",
            onclick: move |_| {
                if !disabled {
                    on_change.call(!checked);
                }
            },
            div { class: "flex min-w-0 flex-1 flex-col gap-0.5",
                span { class: "text-[13px] leading-snug text-foreground", "{label}" }
                if let Some(h) = hint {
                    span { class: "text-xs leading-snug text-faint", "{h}" }
                }
            }
            span { class: "mt-0.5 inline-flex h-5 w-9 shrink-0 items-center rounded-full p-0.5 transition-colors {track}",
                span { class: "size-4 rounded-full shadow transition-transform {knob}" }
            }
        }
    }
}

/// Classes for one option of a segmented control.
pub fn seg_cls(active: bool) -> &'static str {
    if active {
        "flex-1 rounded-[5px] bg-primary px-2 py-1.5 text-xs font-semibold text-primary-foreground"
    } else {
        "flex-1 rounded-[5px] px-2 py-1.5 text-xs font-medium text-muted-foreground hover:bg-accent hover:text-foreground"
    }
}

/// Shared native `select` styling.
pub const SELECT_CLS: &str = "h-8 w-full rounded-md border border-input bg-secondary px-2 text-[13px] text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring/60 disabled:cursor-not-allowed disabled:opacity-50";

/// Shared text-input styling.
pub const INPUT_CLS: &str = "h-8 w-full rounded-md border border-input bg-secondary px-2 text-[13px] text-foreground placeholder:text-faint outline-none focus-visible:ring-2 focus-visible:ring-ring/60 disabled:cursor-not-allowed disabled:opacity-50";

/// Small square icon button for row actions (remove, skip…).
pub const ROW_BTN_CLS: &str = "inline-flex h-6 shrink-0 items-center justify-center rounded px-1.5 text-xs text-muted-foreground hover:bg-accent hover:text-foreground disabled:pointer-events-none disabled:opacity-40";

/// The bottom bar of every page.
#[component]
pub fn ActionBar(children: Element) -> Element {
    rsx! {
        div { class: "flex min-h-[68px] shrink-0 items-center gap-5 border-t border-border bg-card px-5 py-3",
            {children}
        }
    }
}

/// Source → output as one bar: the track is the source size, the solid
/// fill the estimated output, the hatched stretch the space given back.
/// Growth fills the whole track in orange with a tick at the source size.
#[component]
pub fn ShrinkMeter(src: u64, out: u64) -> Element {
    let grows = out > src;
    let max = src.max(out).max(1) as f64;
    let out_pct = (out as f64 / max * 100.0).clamp(0.0, 100.0);
    let src_pct = (src as f64 / max * 100.0).clamp(0.0, 100.0);
    rsx! {
        div { class: "relative h-2.5 w-full overflow-hidden rounded-full bg-secondary",
            if grows {
                div { class: "absolute inset-y-0 left-0 rounded-full bg-warning", style: "width: {out_pct}%" }
                div { class: "absolute inset-y-0 w-0.5 bg-background", style: "left: calc({src_pct}% - 1px)" }
            } else {
                div { class: "meter-saved absolute inset-y-0 left-0 w-full" }
                div { class: "absolute inset-y-0 left-0 rounded-full bg-primary transition-[width] duration-300", style: "width: {out_pct}%" }
            }
        }
    }
}

/// Run progress bar (0..=1). Paused runs dim the fill.
#[component]
pub fn RunMeter(frac: f64, #[props(default)] paused: bool) -> Element {
    let pct = (frac * 100.0).clamp(0.0, 100.0);
    let fill = if paused {
        "bg-muted-foreground"
    } else {
        "bg-primary"
    };
    rsx! {
        div {
            role: "progressbar",
            "aria-valuemin": "0",
            "aria-valuemax": "100",
            "aria-valuenow": "{pct:.0}",
            class: "relative h-2.5 w-full overflow-hidden rounded-full bg-secondary",
            div { class: "absolute inset-y-0 left-0 rounded-full transition-[width] duration-300 {fill}", style: "width: {pct}%" }
        }
    }
}

/// Thin per-row progress line.
#[component]
pub fn RowProgress(frac: f64, #[props(into, default)] tone: Option<String>) -> Element {
    let pct = (frac * 100.0).clamp(0.0, 100.0);
    let tone = tone.unwrap_or_else(|| "bg-primary".to_string());
    rsx! {
        div { class: "relative h-1 w-full overflow-hidden rounded-full bg-secondary",
            div { class: "absolute inset-y-0 left-0 rounded-full {tone}", style: "width: {pct}%" }
        }
    }
}

/// "1 file" / "3 files".
pub fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// Signed change with a real minus sign: "−33%", "+12%", "±0%".
pub fn pct_change(src: u64, out: u64) -> String {
    if src == 0 || src == out {
        return "±0%".to_string();
    }
    let pct = (out as f64 - src as f64) / src as f64 * 100.0;
    if pct.abs() < 0.5 {
        if pct < 0.0 {
            "−<1%".to_string()
        } else {
            "+<1%".to_string()
        }
    } else if pct < 0.0 {
        format!("−{:.0}%", -pct)
    } else {
        format!("+{pct:.0}%")
    }
}

/// Plain-language duration for estimates: "under a minute", "about
/// 4 min", "about 2.5 h".
pub fn about_time(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        "moments".to_string()
    } else if secs < 60.0 {
        "under a minute".to_string()
    } else if secs < 5400.0 {
        format!("about {:.0} min", (secs / 60.0).round().max(1.0))
    } else {
        format!("about {:.1} h", secs / 3600.0)
    }
}

/// Friendly codec / format names for the type filter chips.
pub fn codec_label(codec: &str) -> String {
    match codec {
        "h264" => "H.264".into(),
        "hevc" => "HEVC".into(),
        "av1" => "AV1".into(),
        "vp9" => "VP9".into(),
        "vp8" => "VP8".into(),
        "mpeg4" => "MPEG-4".into(),
        "mpeg2video" => "MPEG-2".into(),
        "mpeg1video" => "MPEG-1".into(),
        "msmpeg4v3" | "msmpeg4v2" => "MS MPEG-4".into(),
        "wmv3" | "wmv2" | "wmv1" => "WMV".into(),
        "vc1" => "VC-1".into(),
        "prores" => "ProRes".into(),
        "mjpeg" => "JPEG".into(),
        "png" => "PNG".into(),
        "webp" => "WebP".into(),
        "bmp" => "BMP".into(),
        "tiff" => "TIFF".into(),
        "none" | "" => "No video".into(),
        other => other.to_uppercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plural_reads_naturally() {
        assert_eq!(plural(1, "file"), "1 file");
        assert_eq!(plural(0, "file"), "0 files");
        assert_eq!(plural(12, "file"), "12 files");
    }

    #[test]
    fn pct_change_signs_and_rounds() {
        assert_eq!(pct_change(100, 67), "−33%");
        assert_eq!(pct_change(100, 112), "+12%");
        assert_eq!(pct_change(100, 100), "±0%");
        assert_eq!(pct_change(1000, 999), "−<1%");
        assert_eq!(pct_change(0, 50), "±0%");
    }

    #[test]
    fn about_time_picks_a_readable_unit() {
        assert_eq!(about_time(0.0), "moments");
        assert_eq!(about_time(30.0), "under a minute");
        assert_eq!(about_time(150.0), "about 3 min");
        assert_eq!(about_time(7200.0), "about 2.0 h");
    }

    #[test]
    fn codec_labels_are_human() {
        assert_eq!(codec_label("h264"), "H.264");
        assert_eq!(codec_label("mjpeg"), "JPEG");
        assert_eq!(codec_label("weird"), "WEIRD");
    }
}
