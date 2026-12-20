//! Shared UI state for the Dioxus frontend: worker threads in `jobs`
//! mutate this through a `Signal<AppState>` (signals are thread-safe).

use shrinkr_core::bench::BenchRow;
use shrinkr_core::convert::MediaKind;
use shrinkr_core::hw::HwCaps;
use shrinkr_core::log::{LevelFilter, LogEntry};
use shrinkr_core::media::MediaFile;
use shrinkr_core::pipeline::{
    estimate_file, preflight_auto_with, EstParams, NvencPreset, Preflight, ScalePolicy,
    ThresholdPolicy, VideoBackend,
};
use std::collections::HashSet;
use std::path::PathBuf;

/// The three video goals on the single speed↔size axis. The names state
/// the trade-off; position on the axis (Fastest → Balanced → Smallest)
/// is the explanation. Resolution is capability-driven: each goal maps
/// to the best encoder this machine can actually run, like Auto does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Goal {
    Fastest,
    Balanced,
    Smallest,
}

impl Goal {
    pub const ALL: [Goal; 3] = [Goal::Fastest, Goal::Balanced, Goal::Smallest];

    pub fn label(&self) -> &'static str {
        match self {
            Goal::Fastest => "Fastest",
            Goal::Balanced => "Balanced",
            Goal::Smallest => "Smallest",
        }
    }

    /// One-line description under the goal's name: the trade-off in
    /// words, so the list reads without knowing the encoder behind it.
    pub fn subtitle(&self) -> &'static str {
        match self {
            Goal::Fastest => "Quickest encode, least shrink",
            Goal::Balanced => "Recommended middle ground",
            Goal::Smallest => "Smallest files, slowest encode",
        }
    }

    /// `(backend, nvenc preset, shared CQ)` this goal runs as on this
    /// machine. The values are calibrated against real encodes, not just
    /// labels: Fastest is the quickest GPU path that still saves a
    /// meaningful slice (P4 CQ 30); Balanced buys a smaller file with a
    /// slower preset and/or a higher CQ — AV1 NVENC CQ 30 where the trial
    /// encode passed (RTX 40/50: same speed class as HEVC NVENC, but
    /// smaller), HEVC P5 CQ 32 anywhere else. Smallest means smallest
    /// output, period: SVT-AV1 preset 6 at shared CQ 32, which maps to
    /// CRF 44 on SVT's stricter scale and is the most compression-efficient
    /// path in the toolbox (software, so much slower — that's the cost the
    /// name admits). Without SVT, the hardware AV1/HEVC encoders take
    /// CQ 34 so the ladder stays monotonic.
    pub fn resolve(&self, caps: &HwCaps) -> (VideoBackend, NvencPreset, u32) {
        match self {
            Goal::Fastest => (VideoBackend::Auto, NvencPreset::P4, 30),
            Goal::Balanced => {
                if caps.av1_nvenc_usable {
                    (VideoBackend::Av1Nvenc, NvencPreset::P5, 30)
                } else {
                    (VideoBackend::Auto, NvencPreset::P5, 32)
                }
            }
            Goal::Smallest => {
                if caps.svt_av1 {
                    (VideoBackend::CpuAv1, NvencPreset::P7, 32)
                } else if caps.av1_nvenc_usable {
                    (VideoBackend::Av1Nvenc, NvencPreset::P6, 34)
                } else if caps.hevc_nvenc {
                    (VideoBackend::HevcNvenc, NvencPreset::P6, 34)
                } else if caps.vt_hevc {
                    (VideoBackend::VtHevc, NvencPreset::P5, 34)
                } else if caps.qsv_hevc {
                    (VideoBackend::QsvHevc, NvencPreset::P5, 34)
                } else if caps.amf_hevc {
                    (VideoBackend::AmfHevc, NvencPreset::P5, 34)
                } else {
                    (VideoBackend::Auto, NvencPreset::P6, 34)
                }
            }
        }
    }

    /// Whether the current settings triple sits on this goal's spot.
    /// The preset knob now maps onto every encoder family (NVENC P-series,
    /// Quick Sync named presets, SVT presets), so it is always part of the
    /// match; everything must match exactly, so manual knob edits read as
    /// custom settings with no segment highlighted.
    pub fn matches(
        &self,
        backend: VideoBackend,
        preset: NvencPreset,
        cq: u32,
        caps: &HwCaps,
    ) -> bool {
        let (b, p, c) = self.resolve(caps);
        backend == b && preset == p && cq == c
    }

    /// [`Goal::matches`] for a Preserve quality batch: the quality value is pinned
    /// by the checkbox, so segments match on encoder + preset alone and the
    /// axis keeps working as the speed↔size control it is there.
    pub fn matches_preserve_quality(
        &self,
        backend: VideoBackend,
        preset: NvencPreset,
        caps: &HwCaps,
    ) -> bool {
        let (b, p, _) = self.resolve(caps);
        backend == b && preset == p
    }
}

/// Conservative fallback quality for a Preserve quality batch. The job
/// samples stronger settings per file and uses this only when the search
/// cannot run or its choice misses the full-file gate.
pub const PRESERVE_QUALITY_CQ: u32 = shrinkr_core::quality::VIDEO_CQ;

/// Single-stream encoder rate at the 1080p reference area. These are
/// engine-throughput numbers, not per-worker rates: one NVENC engine is
/// shared by every worker, and a CPU encode already spreads across all
/// cores. Conservative on purpose — an ETA that finishes early is worse
/// than one that finishes a little late.
fn backend_fps(backend: VideoBackend) -> f64 {
    match backend {
        VideoBackend::CpuX264 => 90.0,
        // x265 runs its fixed `slow` preset: ~18 fps measured at 1080p on
        // a laptop Ryzen. The old 45 fps was a medium-preset number.
        VideoBackend::CpuX265 => 18.0,
        // SVT-AV1 preset 8 measured 80–82 fps at 1080p here; slower
        // presets are handled by `preset_factor`.
        VideoBackend::CpuAv1 => 80.0,
        // One session of HEVC NVENC measured ~470 fps at 1080p; AV1
        // hardware is the same speed class on the dies that have it.
        VideoBackend::Av1Nvenc
        | VideoBackend::QsvAv1
        | VideoBackend::AmfAv1
        | VideoBackend::HevcNvenc
        | VideoBackend::H264Nvenc
        | VideoBackend::VtHevc
        | VideoBackend::QsvHevc
        | VideoBackend::AmfHevc => 470.0,
        // Audio-only pass: video is stream-copied, so wall time is
        // remux-bound (~1000 fps measured) rather than encoder-bound.
        VideoBackend::CopyVideo => 1000.0,
        // Auto resolves through `resolve_backend` before this is called;
        // an unresolved Auto (caps not probed yet) assumes hardware.
        VideoBackend::Auto => 470.0,
    }
}

/// Relative speed of the preset knob inside one encoder family. The
/// x264/x265 paths pin their own preset (medium/slow), while SVT and
/// NVENC move with the shared P knob.
fn preset_factor(backend: VideoBackend, preset: NvencPreset) -> f64 {
    match backend {
        // SVT roughly doubles in speed every two presets; 8 is the
        // reference the 80 fps table entry was measured at.
        VideoBackend::CpuAv1 => match preset.svt() {
            10 => 2.0,
            9 => 1.4,
            8 => 1.0,
            7 => 0.70,
            6 => 0.50,
            5 => 0.35,
            _ => 0.25,
        },
        VideoBackend::CpuX264 | VideoBackend::CpuX265 => 1.0,
        // NVENC's P knobs move the rate by roughly 15% per step.
        _ => match preset {
            NvencPreset::P3 => 1.30,
            NvencPreset::P4 => 1.15,
            NvencPreset::P5 => 1.0,
            NvencPreset::P6 => 0.85,
            NvencPreset::P7 | NvencPreset::P8 | NvencPreset::P9 => 0.80,
        },
    }
}

/// Area the fps table is calibrated at (1920×1080).
const FPS_REF_PIXELS: f64 = 1920.0 * 1080.0;

/// Full-file SSIM check rate at 1080p: ffmpeg decodes both files, scales
/// the source to the output size and compares every frame (~213 fps
/// measured). Slower than the encode on fast hardware encoders, so it
/// must be in the estimate — Preserve quality runs it on every file.
const VERIFY_FPS_1080P: f64 = 200.0;

/// Encoder work for one still image. Stills encode in well under a
/// second; the frames-per-second table doesn't apply to a single frame.
/// Shared by the plan estimate and the live queue ETA.
const IMAGE_WORK_SECS: f64 = 0.35;

/// Output frame area for a file under `p`, in pixels.
fn output_pixels(f: &MediaFile, p: &EstParams) -> f64 {
    let (w, h) = shrinkr_core::pipeline::effective_scale_target(f, p.scale)
        .unwrap_or_else(|| f.display_dims());
    f64::from(w.max(2)) * f64::from(h.max(2))
}

/// Throughput multiplier for a larger-than-1080p frame. Hardware
/// sessions cap frame rate before they cap pixels, so smaller outputs
/// don't get a speed-up; above 1080p the per-frame cost grows with area.
fn area_factor(pixels: f64) -> f64 {
    if pixels <= FPS_REF_PIXELS {
        1.0
    } else {
        (FPS_REF_PIXELS / pixels).max(0.05)
    }
}

/// Seconds the full-file SSIM gate adds to one file under Preserve
/// quality. The comparison decodes `max(source, output)` resolution, so
/// a 4K source downscaled to 720p still pays the 4K decode.
fn verify_secs(f: &MediaFile, p: &EstParams) -> f64 {
    if !p.preserve_quality
        || p.backend == VideoBackend::CopyVideo
        || shrinkr_core::images::is_shrinkable_image(&f.path)
    {
        return 0.0;
    }
    let (sw, sh) = f.display_dims();
    let source_px = f64::from(sw.max(2)) * f64::from(sh.max(2));
    let pixels = source_px.max(output_pixels(f, p));
    f.total_frames() / (VERIFY_FPS_1080P * area_factor(pixels))
}

/// Seconds the Preserve-quality CQ search adds before the real encode:
/// up to five probes, each encoding and scoring the same short sample
/// windows, plus an ffmpeg launch per probe.
fn search_secs(f: &MediaFile, p: &EstParams, backend: VideoBackend) -> f64 {
    if !p.preserve_quality || p.backend == VideoBackend::CopyVideo || f.duration_s < 4.0 {
        return 0.0;
    }
    let len = (f.duration_s / 12.0)
        .clamp(1.5, 3.0)
        .min(f.duration_s / 2.0);
    let windows = if f.duration_s >= len * 4.0 { 3.0 } else { 1.0 };
    let source_fps = f.total_frames() / f.duration_s;
    let sample_frames = len * windows * source_fps;
    let (sw, sh) = f.display_dims();
    let source_px = f64::from(sw.max(2)) * f64::from(sh.max(2));
    let pixels = source_px.max(output_pixels(f, p));
    let fps = backend_fps(backend) * preset_factor(backend, p.preset) * area_factor(pixels);
    // Five probe encodes + five SSIM comparisons of the same windows.
    let per_probe = sample_frames / fps + sample_frames / (VERIFY_FPS_1080P * area_factor(pixels));
    5.0 * (per_probe + 0.35)
}

/// Wall-time speed-up from `parallel` workers. Extra workers overlap
/// I/O and quality checking, but they do not multiply encoder throughput:
/// NVENC has one shared engine (4 workers measured ~1.25× one session),
/// and each CPU encode already uses all cores. Linear scaling was the
/// reason the old ETA ran 2–4× short.
fn parallel_gain(parallel: usize) -> f64 {
    if parallel <= 1 {
        1.0
    } else {
        (1.0 + 0.08 * (parallel - 1) as f64).min(1.25)
    }
}

/// Speed-up for quality checks (SSIM + CQ search), which are CPU-bound.
/// Four concurrent full-file checks measured ~2.1× one check on a
/// laptop Ryzen, so these overlap much better than encoder sessions.
fn verify_gain(parallel: usize) -> f64 {
    if parallel <= 1 {
        1.0
    } else {
        (1.0 + 0.35 * (parallel - 1) as f64).min(2.2)
    }
}

/// `Auto` resolved the way the encoder ladder resolves it: HEVC NVENC
/// first, then the other hardware families, then x264.
fn resolve_backend(backend: VideoBackend, caps: Option<&HwCaps>) -> VideoBackend {
    if backend != VideoBackend::Auto {
        return backend;
    }
    let Some(caps) = caps else {
        return VideoBackend::Auto;
    };
    if caps.hevc_nvenc {
        VideoBackend::HevcNvenc
    } else if caps.h264_nvenc {
        VideoBackend::H264Nvenc
    } else if caps.vt_hevc {
        VideoBackend::VtHevc
    } else if caps.qsv_hevc {
        VideoBackend::QsvHevc
    } else if caps.amf_hevc {
        VideoBackend::AmfHevc
    } else {
        VideoBackend::CpuX264
    }
}

/// Seconds the encoder alone needs for one video at the single-stream
/// rate: table fps × preset factor × output-area factor.
fn encode_secs(f: &MediaFile, p: &EstParams, backend: VideoBackend) -> f64 {
    let fps =
        backend_fps(backend) * preset_factor(backend, p.preset) * area_factor(output_pixels(f, p));
    f.total_frames() / fps
}

/// `(encoder seconds, quality-check seconds)` for one file under the
/// single-stream assumptions: the encoder and the Preserve-quality search
/// plus full-file SSIM gate run serially on a worker, but compete for
/// different resources across workers, so the ETA divides each by its own
/// measured gain. Stills keep the flat per-image cost.
fn file_work_parts(f: &MediaFile, p: &EstParams, backend: VideoBackend) -> (f64, f64) {
    if shrinkr_core::images::is_shrinkable_image(&f.path) {
        return (IMAGE_WORK_SECS, 0.0);
    }
    let checks = search_secs(f, p, backend) + verify_secs(f, p);
    (encode_secs(f, p, backend), checks)
}

/// Estimated `(source_bytes, output_bytes)` for one file under `params`.
/// Exactly the model behind the plan's `50 GB → 38 GB` headline — video
/// through [`estimate_file`], stills through the image estimator — so the
/// run panel's live queue numbers stay consistent with the plan.
fn file_size_estimate(f: &MediaFile, p: &EstParams) -> (u64, u64) {
    if shrinkr_core::images::is_shrinkable_image(&f.path) {
        (
            f.bytes,
            shrinkr_core::images::estimate_image_bytes(
                f,
                p.image_cq,
                p.image_scale,
                p.image_preserve_format,
            ),
        )
    } else {
        (f.bytes, estimate_file(f, p).new_bytes)
    }
}

/// Per-goal estimate over the video library: `estimate_file` is
/// analytical, so three of these cost about as much as the one batch
/// estimate and can run inline on every render.
#[derive(Clone, Copy, Debug, Default)]
pub struct GoalEstimate {
    pub total_b: u64,
    pub new_b: u64,
    pub secs: f64,
    /// Videos this goal would actually re-encode to a smaller file.
    /// Goals pass the threshold gate differently, so segment times
    /// differ even at equal savings — the count makes that visible.
    pub files: usize,
    /// Warn-verdict videos: below-threshold (often growing) estimates
    /// the goal would encode anyway and discard if the result comes out
    /// larger — they can't grow the kept output, only burn time, so
    /// they stay out of the shrink math and surface as a count on the
    /// segment line.
    pub warned: usize,
    /// Warn sizes, so tests can still compare a capped run's estimates
    /// against a released one (Preserve quality pins CQ away).
    pub warned_total_b: u64,
    pub warned_new_b: u64,
}

impl GoalEstimate {
    /// Net change of the *shrinking* subset as a fraction of its bytes
    /// (positive would mean growth; not reachable with the Shrink gate
    /// today, but never clamped in case the model shifts). Warn verdicts
    /// don't enter this — they can only grow, and the placement guard
    /// keeps their originals. `None` when nothing shrinks.
    pub fn saving_frac(&self) -> Option<f64> {
        if self.total_b == 0 {
            None
        } else {
            Some((self.new_b as f64 - self.total_b as f64) / self.total_b as f64)
        }
    }
}
use std::sync::{atomic::AtomicBool, Arc, Mutex};

/// Encode settings snapshot for chained batches: files queued mid-run
/// re-run with exactly what the finished batch used.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ExecCfg {
    pub params: EstParams,
    pub keep_subs: bool,
    pub parallel: usize,
    pub replace: bool,
    /// Destination folder for kept-originals batches. `None` saves next
    /// to each input; old queue snapshots default to that.
    #[serde(default)]
    pub out_dir: Option<PathBuf>,
    pub threshold: f64,
    pub threshold_policy: ThresholdPolicy,
    pub extra_args: Vec<String>,
}

/// One mid-run queue addition: a group of files plus the settings they
/// run with. Each segment becomes its own chained batch when the current
/// one drains, so two additions picked with different sidebar settings
/// keep their own — the queue-time settings, not one shared snapshot.
#[derive(Clone, Debug)]
pub struct PendingSegment {
    pub files: Vec<MediaFile>,
    pub cfg: ExecCfg,
    /// Explicit queue clicks let below-threshold files join on purpose
    /// (ThresholdPolicy::Warn); the no-gain guard keeps originals safe.
    pub warn: bool,
}

/// Pop the next pending segment that still has files to run, counting
/// skipped files out of the way. A file the user skipped while it waited
/// (its path sits in the run's skip set) is dropped from its segment and
/// stays in the library, unrun; segments emptied by the drop are unsurfaced
/// too. `(None, 0)` when nothing runnable remains. The chain start uses
/// this instead of a plain front-pop so a skip beats the chain.
pub fn pop_next_segment(
    pending: &mut Vec<PendingSegment>,
    skips: &HashSet<PathBuf>,
) -> (Option<PendingSegment>, usize) {
    let mut dropped = 0usize;
    while !pending.is_empty() {
        let mut seg = pending.remove(0);
        let before = seg.files.len();
        seg.files.retain(|f| !skips.contains(&f.path));
        dropped += before - seg.files.len();
        if !seg.files.is_empty() {
            return (Some(seg), dropped);
        }
    }
    (None, dropped)
}

/// Which page's keep-originals destination folder is being picked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutputDirTarget {
    Shrink,
    Convert,
    Optimize,
}

/// Per-file encode progress. The group bar is the mean of these, so it
/// can never jump backwards no matter how workers interleave.
#[derive(Clone, Debug)]
pub struct ExecItem {
    pub name: String,
    /// Source path, so queue-anyway logic can tell which library files
    /// are already part of the running batch (names can collide).
    pub path: PathBuf,
    /// Source resolution ("1920x1080"; "?" when the file has no
    /// dimensions, e.g. audio).
    pub res: String,
    pub frac: f64,
    pub fps: f64,
    pub checking_quality: bool,
    pub done: bool,
    pub failed: bool,
    /// Deleted from the queue before its turn: the row is hidden from
    /// the run panel, and the worker skips the file when it reaches it.
    /// Cleared again if the encode turns out to already be running
    /// (progress arrives) — the row comes back at its real position.
    pub removed: bool,
}

impl ExecItem {
    pub fn new(name: String, path: PathBuf, res: String) -> Self {
        Self {
            name,
            path,
            res,
            frac: 0.0,
            fps: 0.0,
            checking_quality: false,
            done: false,
            failed: false,
            removed: false,
        }
    }

    pub fn status_text(&self) -> String {
        let base = if self.failed {
            "failed".to_string()
        } else if self.done {
            "done".to_string()
        } else if self.checking_quality {
            "checking quality".to_string()
        } else if self.frac > 0.0 {
            format!("{:.0}%", self.frac * 100.0)
        } else {
            "queued".to_string()
        };
        base + &fps_suffix(self.fps)
    }
}

fn fps_suffix(fps: f64) -> String {
    if fps > 0.5 {
        format!(" · {fps:.0} fps")
    } else {
        String::new()
    }
}

pub struct AppState {
    pub targets: Vec<PathBuf>,
    pub files: Vec<MediaFile>,
    /// Codec types unchecked in the Library card (the round checkboxes).
    /// A muted codec's files stay in the library — greyed out — but never
    /// pass to the queue: `eligible`/`queueable` drop them, mid-run
    /// staging skips them, and the plan rows say so. Keyed by codec name
    /// and sticky across scans, so a re-scan of the same folder keeps the
    /// choice visible on the greyed rows; files already queued keep
    /// running (the mute governs what gets queued next).
    pub muted_codecs: HashSet<String>,
    pub scanning: bool,
    pub probing: bool,
    pub probe_done: usize,
    pub probe_total: usize,
    /// Monotonic token stamped onto every scan/probe job message. Clear
    /// bumps it so results from a scan that was already walking the disk
    /// land nowhere — the selection stays cleared instead of refilling.
    pub scan_gen: u64,
    /// Checked by default: conservative video quality, no synthetic grain,
    /// all audio/subtitle tracks kept, audio bitrate reduction capped at 10%.
    /// Resolution stays user-controlled. Only smaller, verified results land.
    pub preserve_quality: bool,
    pub backend: VideoBackend,
    /// Backend to restore when Audio-only is switched off (checked state
    /// is derived from `backend == CopyVideo`).
    pub last_video_backend: VideoBackend,
    pub nvenc_preset: NvencPreset,
    pub cq: u32,
    pub scale: ScalePolicy,
    /// Image-only quality/resolution, separate from the video knobs
    /// above: an image batch never shows NVENC/audio controls, and
    /// moving the video quality slider must not re-quality images.
    pub image_cq: u32,
    pub image_scale: ScalePolicy,
    pub image_preserve_format: bool,
    /// SVT-AV1 film-grain synthesis (grainy sources only; the control is
    /// shown when the ffmpeg build has SVT). Default on: actual-frame
    /// analysis and trial encodes choose the strength, and only grainy
    /// sources keep it. The regenerated grain is statistically similar, not
    /// identical, which is why this remains a visible switch.
    pub film_grain: bool,
    /// Keep subtitle tracks. Default true; Preserve quality forces it.
    pub keep_subs: bool,
    pub min_saving_pct: f64,
    pub skip_efficient: bool,
    /// Skip inputs whose path, size and modified time match the
    /// processed-file ledger. Prevents re-running a lossy encode on files
    /// that were already handled; the toggle is the explicit opt-out.
    pub skip_processed: bool,
    /// Processed-file ledger entries (display only; the ledger lives in
    /// the app-data folder).
    pub history_count: usize,
    /// Bumped whenever the ledger changes (a file finished, or history
    /// was cleared). Transient: `history.json` holds the data; this only
    /// tells the History tab to re-read it.
    pub history_revision: u64,
    /// Files omitted by the history check during the current scan.
    pub history_skipped: usize,
    /// True while the startup worker is probing paths from a saved queue.
    pub queue_restoring: bool,
    /// Keep every audio track. Default true; Preserve quality forces it.
    pub all_audio: bool,
    pub parallel: usize,
    /// Replace originals after a verified encode. Default false: outputs
    /// land beside the source, matching the README's safe-by-default rule.
    pub replace: bool,
    /// Destination folder when originals are kept (`None` = beside each
    /// source). Ignored while `replace` is on.
    pub shrink_out_dir: Option<PathBuf>,
    /// Opus target in bps for re-encoded audio (`None` = Off: keep all
    /// audio tracks as-is). Drives plan, estimate and encode together.
    pub opus_bps: Option<u32>,
    /// Raw advanced free-text ffmpeg flags (parsed + validated at Process).
    pub extra_args: String,
    /// Raw target-size text for the solver (e.g. "400MB", "2x").
    pub target_text: String,
    pub target_solving: bool,
    /// Cancel handle for the in-flight Fit-to-size solver (the Cancel
    /// button resolves it; the solver shares the flag with every probe
    /// encode).
    pub target_cancel: Option<Arc<AtomicBool>>,
    pub executing: bool,
    pub exec_items: Vec<ExecItem>,
    /// The files behind `exec_items`, index-aligned. The worker owns the
    /// batch, but state keeps light clones so per-index events (failures)
    /// can resolve back to full media metadata — that's what retry runs on.
    pub exec_files: Vec<MediaFile>,
    /// Files that failed this run, full records captured at failure time.
    /// A failed encode placed nothing, so the snapshot's metadata is still
    /// what should run again. Accumulates across chained batches; cleared
    /// when a fresh Process run starts (Retry is not a reset — a retry's
    /// failures stay retryable).
    pub failed_files: Vec<MediaFile>,
    pub exec_total: usize,
    /// Files in this batch whose encode finished but produced a result that
    /// wasn't smaller than the source (discarded, original kept). Reported
    /// in the batch summary so "finished but nothing was written" explains
    /// itself.
    pub exec_discarded: usize,
    pub cancel: Option<Arc<AtomicBool>>,
    /// True while the run is paused: in-flight encodes are suspended
    /// (mirrors the core-level pause flag; flipped by the Pause button,
    /// cleared at batch start and ExecDone). UI label only — no worker
    /// decisions read this field.
    pub paused: bool,
    /// Mid-run queue additions, each with the settings picked when it was
    /// queued. Drained front-to-back into chained batches at ExecDone;
    /// discarded back to the library on cancel.
    pub pending: Vec<PendingSegment>,
    /// Paths the user skipped or deleted from the queue while the run is
    /// going. Shared with the running batch's workers, who check it
    /// before starting each claimed file, so a skip beats the
    /// work-stealing queue; queued-behind-batch files are filtered by it
    /// when their chain leg starts. Cleared when the run ends — a fresh
    /// run starts with an empty set.
    pub exec_skips: Option<Arc<Mutex<HashSet<PathBuf>>>>,
    /// Mid-run scan results waiting for the explicit "Add to queue"
    /// click. They live in the library already; staging is just the
    /// commit gate for the queue.
    pub staged: Vec<MediaFile>,
    /// Settings snapshot of the running batch, for chained batches.
    pub exec_cfg: Option<ExecCfg>,
    /// Pump sender, stored so job handlers can start chained batches.
    pub job_tx: Option<futures_channel::mpsc::UnboundedSender<crate::jobs::JobMsg>>,
    /// All log lines (capped ring), Arc-shared so the rendered window
    /// clones by refcount, not by string.
    pub log: Vec<std::sync::Arc<LogEntry>>,
    /// The filtered, size-capped window the Log panel actually renders.
    /// Maintained by `push_log`/`refresh_log_visible` so a live progress
    /// tick costs an Arc bump per row instead of a filter+clone of 200.
    pub log_visible: Vec<std::sync::Arc<LogEntry>>,
    pub log_filter: LevelFilter,
    pub bench_running: bool,
    /// Cancel handle for the running benchmark matrix.
    pub bench_cancel: Option<Arc<AtomicBool>>,
    pub bench_rows: Vec<BenchRow>,
    pub bench_note: String,
    pub ffmpeg_ok: bool,
    pub ffprobe_ok: bool,
    // ── One-click ffmpeg fetch (header, when ffmpeg is missing) ──
    pub ffmpeg_fetching: bool,
    pub ffmpeg_fetch_pct: f64,
    // ── Convert tab ──
    pub convert_files: Vec<ConvertItem>,
    pub convert_scanning: bool,
    pub convert_executing: bool,
    pub convert_replace: bool,
    /// Destination folder for kept-originals conversions (`None` = beside
    /// each source). Ignored while `convert_replace` is on.
    pub convert_out_dir: Option<PathBuf>,
    pub convert_cancel: Option<Arc<AtomicBool>>,
    pub convert_done: usize,
    // ── Optimize tab ──
    pub optimize_files: Vec<OptimizeItem>,
    pub optimize_scanning: bool,
    pub optimize_executing: bool,
    pub optimize_replace: bool,
    /// Destination folder for kept-originals optimize batches (`None` =
    /// beside each source). Ignored while `optimize_replace` is on.
    pub optimize_out_dir: Option<PathBuf>,
    pub optimize_cancel: Option<Arc<AtomicBool>>,
    pub optimize_done: usize,
    /// Pause flag shared with the optimize workers: set, they stop
    /// claiming files until it clears (in-flight library calls finish).
    pub optimize_pause: Option<Arc<AtomicBool>>,
    pub optimize_paused: bool,
    /// Indices of the batch currently handed to the worker, kept so the
    /// completion message can snapshot exactly what ran.
    pub optimize_run: Vec<usize>,
    /// Result of the last completed batch; None while a run is going.
    pub optimize_summary: Option<OptimizeSummary>,
    /// Batch queued behind the running shrink run; it starts when the
    /// shrink queue drains.
    pub optimize_queued: Option<OptimizeBatch>,
    pub optimize_pdf_preset: shrinkr_core::pdf::PdfPreset,
    pub optimize_image_level: shrinkr_core::optimize::OptimizeLevel,
    // ── Self-update (GitHub Releases) ──
    pub update_checking: bool,
    pub update_available: Option<shrinkr_core::update::AvailableUpdate>,
    pub update_installing: bool,
    /// Installed version waiting for restart (on-disk exe already swapped).
    pub update_ready: Option<String>,
    pub update_error: Option<String>,
    pub update_checked_once: bool,
    /// Hardware capability detection, populated off the UI thread and
    /// handed over once ready (`&'static` from the core OnceLock — the
    /// UI must never block on the trial-encode detection itself).
    pub caps: Option<&'static shrinkr_core::hw::HwCaps>,
    /// Convert capability detection (includes a `soffice --version`
    /// spawn that can take seconds) — cards read capabilities only
    /// once this flips true.
    pub convert_caps_ready: bool,
    /// Paths currently in the library, mirroring `files`. `apply_msg`
    /// uses it for O(1) re-scan dedupe instead of a linear scan per
    /// probed file.
    pub file_set: HashSet<PathBuf>,
    /// Plan computations (eligible/estimates/goal segments), keyed on a
    /// fingerprint of the settings + library they read. Progress ticks
    /// change neither, so the O(library) preflight passes run once per
    /// settings change instead of once per render.
    pub est_cache: std::sync::Mutex<Option<std::sync::Arc<EstCache>>>,
}

/// Normalized extension for same-format checks: core treats `.jpeg` and
/// `.jpg` as one image format, so a bulk pick of `jpg` leaves `.jpeg`
/// sources alone too.
fn normalized_ext(ext: &str) -> String {
    let ext = ext.to_lowercase();
    if ext == "jpeg" {
        "jpg".to_string()
    } else {
        ext
    }
}

/// One file in the Convert tab.
#[derive(Clone, Debug)]
pub struct ConvertItem {
    pub path: PathBuf,
    pub bytes: u64,
    pub kind: MediaKind,
    pub src_ext: String,
    /// Probed media (None until the worker probes it).
    pub media: Option<MediaFile>,
    /// Chosen output extension. Equals the source format when a bulk pick
    /// leaves the file as it is (see `left_out`).
    pub target_ext: String,
    /// Why a bulk pick left this file out of the queue: it already has the
    /// chosen format, or cannot produce it (e.g. extracting audio from a
    /// silent video). Cleared when the row picks a target or a new bulk
    /// pick applies.
    pub left_out: Option<String>,
    pub frac: f64,
    pub done: bool,
    pub failed: bool,
    pub detail: String,
}

impl ConvertItem {
    pub fn new(path: PathBuf, bytes: u64, kind: MediaKind, src_ext: String) -> Self {
        Self {
            path,
            bytes,
            kind,
            src_ext,
            media: None,
            target_ext: String::new(),
            left_out: None,
            frac: 0.0,
            done: false,
            failed: false,
            detail: String::new(),
        }
    }

    pub fn name(&self) -> String {
        self.path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .to_string()
    }

    /// Feasible output extensions for this file with the current build.
    /// Purely capability-driven (same list before/after probing, so the
    /// dropdown never shifts under the user; documents narrow to their
    /// sub-family inside `feasible_targets`). Video files include audio
    /// extraction targets; silent videos hide them once probed.
    pub fn feasible_options(&self) -> Vec<shrinkr_core::convert::ConvertTarget> {
        let caps = shrinkr_core::convert::caps();
        shrinkr_core::convert::feasible_targets(self.kind, &self.src_ext, caps)
            .into_iter()
            .filter(|t| {
                if shrinkr_core::convert::is_audio_extract(self.kind, t.ext) {
                    match &self.media {
                        Some(m) => m.audio_stream_count > 0,
                        // Unprobed: offer extraction (probe arrives in ~ms
                        // and narrows the list if the video is silent).
                        None => true,
                    }
                } else {
                    true
                }
            })
            .collect()
    }

    pub fn feasible_exts(&self) -> Vec<String> {
        self.feasible_options()
            .into_iter()
            .map(|t| t.ext.to_string())
            .collect()
    }

    /// Whether `ext` is the file's own format (converting to it is a
    /// no-op). `.jpeg` and `.jpg` count as the same format.
    pub fn is_source_format(&self, ext: &str) -> bool {
        normalized_ext(&self.src_ext) == ext.to_lowercase()
    }

    /// `→ 12.1 MB (−8%)` estimate label, or a probing placeholder.
    /// Documents carry no probe (ffprobe can't read them) — their
    /// estimate comes from the byte count alone.
    pub fn estimate_text(&self) -> String {
        if self.left_out.is_some() {
            return "No change".to_string();
        }
        if self.target_ext.is_empty() {
            return "probing…".to_string();
        }
        match &self.media {
            Some(m) => shrinkr_core::convert::estimate_label(m, self.kind, &self.target_ext),
            None => shrinkr_core::convert::estimate_label_for_bytes(
                self.bytes,
                self.kind,
                &self.target_ext,
            ),
        }
    }

    /// Ready to run: a feasible target picked, not left out/done/failed,
    /// and — for ffmpeg kinds — probed. Documents need no probe
    /// (ffprobe cannot read them; LibreOffice does the work).
    pub fn runnable(&self) -> bool {
        !self.target_ext.is_empty()
            && self.left_out.is_none()
            && !self.done
            && !self.failed
            && (self.media.is_some() || self.kind == MediaKind::Document)
    }

    /// Row status. Idle rows say nothing — "queued" on a file nobody
    /// queued read as if a run were pending. `running` is whether the
    /// convert batch is executing.
    pub fn status_text(&self, running: bool) -> String {
        if self.failed {
            "Failed — see Activity".to_string()
        } else if self.done {
            "Done".to_string()
        } else if let Some(reason) = &self.left_out {
            reason.clone()
        } else if self.frac > 0.0 {
            format!("{:.0}%", self.frac * 100.0)
        } else if running && self.runnable() {
            "Waiting".to_string()
        } else {
            String::new()
        }
    }
}

/// Which pending rows a bulk output pick applies to. Documents split by
/// family so Word, spreadsheet and presentation targets never cross.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConvertBulkKind {
    Video,
    Audio,
    Image,
    Subtitle,
    Documents,
    Spreadsheets,
    Presentations,
}

impl ConvertBulkKind {
    const ALL: [ConvertBulkKind; 7] = [
        ConvertBulkKind::Video,
        ConvertBulkKind::Audio,
        ConvertBulkKind::Image,
        ConvertBulkKind::Subtitle,
        ConvertBulkKind::Documents,
        ConvertBulkKind::Spreadsheets,
        ConvertBulkKind::Presentations,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ConvertBulkKind::Video => "Videos",
            ConvertBulkKind::Audio => "Audio",
            ConvertBulkKind::Image => "Images",
            ConvertBulkKind::Subtitle => "Subtitles",
            ConvertBulkKind::Documents => "Documents",
            ConvertBulkKind::Spreadsheets => "Spreadsheets",
            ConvertBulkKind::Presentations => "Presentations",
        }
    }

    fn of(item: &ConvertItem) -> Self {
        match item.kind {
            MediaKind::Video => ConvertBulkKind::Video,
            MediaKind::Audio => ConvertBulkKind::Audio,
            MediaKind::Image => ConvertBulkKind::Image,
            MediaKind::Subtitle => ConvertBulkKind::Subtitle,
            MediaKind::Document => {
                match shrinkr_core::convert::doc_family(&normalized_ext(&item.src_ext)) {
                    Some(shrinkr_core::convert::DocFamily::Calc) => ConvertBulkKind::Spreadsheets,
                    Some(shrinkr_core::convert::DocFamily::Impress) => {
                        ConvertBulkKind::Presentations
                    }
                    _ => ConvertBulkKind::Documents,
                }
            }
        }
    }

    fn pool(self) -> Vec<shrinkr_core::convert::ConvertTarget> {
        use shrinkr_core::convert::{
            audio_targets, doc_targets, targets_for, DocFamily, MediaKind as Kind,
        };
        match self {
            ConvertBulkKind::Video => {
                let mut pool = targets_for(Kind::Video);
                pool.extend(audio_targets());
                pool
            }
            ConvertBulkKind::Audio => audio_targets(),
            ConvertBulkKind::Image => targets_for(Kind::Image),
            ConvertBulkKind::Subtitle => targets_for(Kind::Subtitle),
            ConvertBulkKind::Documents => doc_targets(DocFamily::Word),
            ConvertBulkKind::Spreadsheets => doc_targets(DocFamily::Calc),
            ConvertBulkKind::Presentations => doc_targets(DocFamily::Impress),
        }
    }
}

/// One output type offered by a bulk-convert select.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvertBulkOption {
    pub ext: String,
    pub label: String,
}

/// The pending files of one kind in the Convert list, with every output
/// type at least one of them can produce and the extension they currently
/// share (`None` when mixed).
#[derive(Clone, Debug)]
pub struct ConvertBulkGroup {
    pub kind: ConvertBulkKind,
    pub indices: Vec<usize>,
    pub options: Vec<ConvertBulkOption>,
    pub current: Option<String>,
}

/// Per-file wall-time model for the Convert batch ETA. Mirrors the
/// copy-first strategy: remuxes are size-bound, re-encoded videos follow
/// the target codec's throughput, audio-only passes are much faster than
/// realtime, and stills/subtitles/documents use flat per-file costs.
fn convert_file_secs(item: &ConvertItem) -> f64 {
    use shrinkr_core::convert::{copy_compatible, is_audio_extract, MediaKind as Kind};
    if item.target_ext.is_empty() {
        return 0.0;
    }
    match item.kind {
        Kind::Image => 0.35,
        Kind::Subtitle => 0.2,
        Kind::Document => 3.0 + item.bytes as f64 / (25.0 * 1024.0 * 1024.0),
        Kind::Video | Kind::Audio => {
            let Some(m) = &item.media else {
                return 1.5;
            };
            if copy_compatible(m, item.kind, &item.target_ext) {
                // Stream-copy remuxes are mostly disk I/O.
                0.2 + m.bytes as f64 / (250.0 * 1024.0 * 1024.0)
            } else if item.kind == Kind::Video && is_audio_extract(item.kind, &item.target_ext) {
                0.3 + m.duration_s.max(0.0) / 80.0
            } else if item.kind == Kind::Audio {
                0.3 + m.duration_s.max(0.0) / 60.0
            } else {
                let (w, h) = m.display_dims();
                let pixels = f64::from(w.max(2)) * f64::from(h.max(2));
                let fps_1080p = if item.target_ext == "webm" {
                    8.0
                } else {
                    120.0
                };
                let fps = fps_1080p * area_factor(pixels);
                0.5 + m.total_frames().max(1.0) / fps
            }
        }
    }
}

/// Remaining Convert work in wall seconds. `use_progress` subtracts each
/// running row's reported fraction; the idle estimate passes `false`.
fn convert_queue_secs(files: &[ConvertItem], use_progress: bool) -> Option<f64> {
    let mut pending = 0usize;
    let mut work = 0.0;
    for f in files.iter().filter(|f| f.runnable()) {
        pending += 1;
        let frac = if use_progress {
            f.frac.clamp(0.0, 1.0)
        } else {
            0.0
        };
        work += (convert_file_secs(f) * (1.0 - frac)).max(0.0);
    }
    if pending == 0 {
        return None;
    }
    // Convert runs at most two workers; reuse the shared-engine gain used
    // by the Shrink ETA instead of assuming perfect two-times scaling.
    Some(work / parallel_gain(2.min(pending)))
}

/// One file in the Optimize tab: a PDF or a losslessly optimizable image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptimizeKind {
    Pdf,
    Image,
}

#[derive(Clone, Debug)]
pub struct OptimizeItem {
    pub path: PathBuf,
    pub bytes: u64,
    pub kind: OptimizeKind,
    pub frac: f64,
    pub done: bool,
    pub failed: bool,
    /// Finished with no size win; original kept.
    pub no_gain: bool,
    /// Placed output size (0 until a file finishes with a gain).
    pub output_bytes: u64,
}

impl OptimizeItem {
    pub fn new(path: PathBuf, bytes: u64, kind: OptimizeKind) -> Self {
        Self {
            path,
            bytes,
            kind,
            frac: 0.0,
            done: false,
            failed: false,
            no_gain: false,
            output_bytes: 0,
        }
    }

    pub fn name(&self) -> String {
        self.path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .to_string()
    }

    pub fn kind_label(&self) -> &'static str {
        match self.kind {
            OptimizeKind::Pdf => "PDF",
            OptimizeKind::Image => match shrinkr_core::optimize::ext_of(&self.path).as_str() {
                "png" => "PNG",
                _ => "JPEG",
            },
        }
    }

    pub fn runnable(&self) -> bool {
        !self.done && !self.failed
    }

    /// Row status (see [`ConvertItem::status_text`]); `running` is
    /// whether the optimize batch is executing.
    pub fn status_text(&self, running: bool) -> String {
        if self.failed {
            "Failed — see Activity".to_string()
        } else if self.done {
            if self.no_gain {
                "Already optimal".to_string()
            } else {
                "Done".to_string()
            }
        } else if self.frac > 0.0 {
            "Working…".to_string()
        } else if running {
            "Waiting".to_string()
        } else {
            String::new()
        }
    }
}

/// One optimize batch waiting for the running shrink queue to drain.
/// Holds the settings picked when the user pressed Optimize, like the
/// shrink queue's per-segment settings snapshots.
#[derive(Clone, Debug)]
pub struct OptimizeBatch {
    pub indices: Vec<usize>,
    pub replace: bool,
    pub out_dir: Option<PathBuf>,
    pub pdf_preset: shrinkr_core::pdf::PdfPreset,
    pub level: shrinkr_core::optimize::OptimizeLevel,
}

/// Result of one finished Optimize batch, snapshotted when the worker
/// reports completion so later edits to the file list do not rewrite it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OptimizeSummary {
    /// Files in the batch.
    pub files: usize,
    /// Finished with a size win (output placed).
    pub optimized: usize,
    /// Finished with no win; the original stays.
    pub skipped: usize,
    /// Could not be optimized; the original stays.
    pub errors: usize,
    /// Sum of the inputs.
    pub start_bytes: u64,
    /// Sum of what sits on disk afterwards (originals count for skipped
    /// and failed files).
    pub output_bytes: u64,
}

impl OptimizeSummary {
    /// Aggregate the batch's indices. Files that never reported a result
    /// (e.g. a cancellation surfacing as Done) keep their original size.
    pub fn from_run(items: &[OptimizeItem], run: &[usize]) -> Self {
        let mut summary = Self {
            files: run.len(),
            ..Self::default()
        };
        for &i in run {
            let Some(item) = items.get(i) else { continue };
            summary.start_bytes += item.bytes;
            if item.failed {
                summary.errors += 1;
                summary.output_bytes += item.bytes;
            } else if item.done && item.no_gain {
                summary.skipped += 1;
                summary.output_bytes += item.bytes;
            } else if item.done {
                summary.optimized += 1;
                summary.output_bytes += item.output_bytes;
            } else {
                summary.output_bytes += item.bytes;
            }
        }
        summary
    }

    pub fn saved_bytes(&self) -> u64 {
        self.start_bytes.saturating_sub(self.output_bytes)
    }

    /// Share of the starting size removed, in percent.
    pub fn saved_pct(&self) -> f64 {
        if self.start_bytes == 0 {
            0.0
        } else {
            self.saved_bytes() as f64 / self.start_bytes as f64 * 100.0
        }
    }

    /// Whether the batch reported at least one per-file outcome.
    pub fn has_outcomes(&self) -> bool {
        self.optimized + self.skipped + self.errors > 0
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            targets: vec![],
            files: vec![],
            muted_codecs: HashSet::new(),
            scanning: false,
            probing: false,
            probe_done: 0,
            probe_total: 0,
            scan_gen: 0,
            preserve_quality: true,
            backend: VideoBackend::Auto,
            last_video_backend: VideoBackend::Auto,
            nvenc_preset: NvencPreset::P5,
            cq: 28,
            scale: ScalePolicy::Preserve,
            image_cq: 28,
            image_scale: ScalePolicy::Preserve,
            image_preserve_format: true,
            film_grain: true,
            keep_subs: true,
            all_audio: true,
            opus_bps: None,
            min_saving_pct: 10.0,
            skip_efficient: true,
            skip_processed: true,
            history_count: 0,
            history_revision: 0,
            history_skipped: 0,
            queue_restoring: false,
            parallel: 2,
            replace: false,
            shrink_out_dir: None,
            extra_args: String::new(),
            target_text: "2x".into(),
            target_solving: false,
            target_cancel: None,
            executing: false,
            exec_items: vec![],
            exec_files: vec![],
            failed_files: vec![],
            exec_total: 0,
            exec_discarded: 0,
            cancel: None,
            paused: false,
            pending: vec![],
            exec_skips: None,
            staged: vec![],
            exec_cfg: None,
            job_tx: None,
            log: vec![std::sync::Arc::new(LogEntry::new(
                "Add folders and/or files — they scan automatically.".into(),
            ))],
            log_visible: vec![std::sync::Arc::new(LogEntry::new(
                "Add folders and/or files — they scan automatically.".into(),
            ))],
            log_filter: LevelFilter::all(),
            bench_running: false,
            bench_cancel: None,
            bench_rows: vec![],
            bench_note: String::new(),
            // Optimistic until the background warmup reports (running
            // two blocking `ffmpeg -version` spawns here froze the first
            // paint for hundreds of ms). A missing tool corrects the
            // flags within a second via JobMsg::ToolsChecked.
            ffmpeg_ok: true,
            ffprobe_ok: true,
            ffmpeg_fetching: false,
            ffmpeg_fetch_pct: 0.0,
            convert_files: vec![],
            convert_scanning: false,
            convert_executing: false,
            convert_replace: false,
            convert_out_dir: None,
            convert_cancel: None,
            convert_done: 0,
            optimize_files: vec![],
            optimize_scanning: false,
            optimize_executing: false,
            optimize_replace: false,
            optimize_out_dir: None,
            optimize_cancel: None,
            optimize_done: 0,
            optimize_pause: None,
            optimize_paused: false,
            optimize_run: vec![],
            optimize_summary: None,
            optimize_queued: None,
            optimize_pdf_preset: shrinkr_core::pdf::PdfPreset::Balanced,
            optimize_image_level: shrinkr_core::optimize::OptimizeLevel::Balanced,
            update_checking: false,
            update_available: None,
            update_installing: false,
            update_ready: None,
            update_error: None,
            update_checked_once: false,
            caps: None,
            convert_caps_ready: false,
            file_set: HashSet::new(),
            est_cache: std::sync::Mutex::new(None),
        }
    }
}

pub fn tool_ok(prog: &str) -> bool {
    shrinkr_core::process::cmd(prog)
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Cached plan computations: everything derived from (settings, library,
/// capabilities) that every render used to recompute over the whole
/// library while a batch streamed progress into the same signal. Keyed on
/// fingerprints, so any knob or library change recomputes once; progress
/// ticks change neither and hit the cache.
pub(crate) struct EstCache {
    /// `(settings fingerprint, library fingerprint, caps known, queue
    /// fingerprint)`.
    key: (u64, u64, bool, u64),
    /// Eligible (shrink-verdict) library indices.
    pub eligible: Arc<Vec<usize>>,
    /// `(shrink, warned, skipped)` over the probed library.
    pub plan_counts: (usize, usize, usize),
    /// Per-file verdict rows for the plan list.
    pub preflight_rows: Arc<Vec<(String, String, Preflight)>>,
    /// Estimated output bytes per library file (index-aligned with
    /// `files`) under the current settings, so each file row can show
    /// its own source → output pair.
    pub file_out: Arc<Vec<u64>>,
    /// `(eligible_input_bytes, new_bytes, byte delta, est_seconds)`.
    pub estimate: (u64, u64, i64, f64),
    /// Per-goal segment estimates (`Fastest/Balanced/Smallest`), `None`
    /// until GPU detection lands (goal resolution reads caps).
    pub goals: Option<[GoalEstimate; 3]>,
    /// Library files still addable to the running batch — same verdict
    /// `queueable()` used to recompute per render over the whole library
    /// (O(files) preflights × ~7 renders/s mid-run).
    pub queueable: Arc<Vec<usize>>,
}

impl AppState {
    /// The configured minimum-saving percentage. With
    /// [`Self::threshold_policy`] set to [`ThresholdPolicy::Warn`] this
    /// is advisory (plan warnings); with `Skip` it removes files.
    pub fn threshold(&self) -> f64 {
        self.min_saving_pct
    }

    /// Checked "Skip already-efficient files" removes below-threshold
    /// files; unchecked keeps them in the run and only warns.
    pub fn threshold_policy(&self) -> ThresholdPolicy {
        if self.skip_efficient {
            ThresholdPolicy::Skip
        } else {
            ThresholdPolicy::Warn
        }
    }

    /// `(shrink, warned, skipped)` over the probed library. Muted codecs
    /// sit outside every bucket — they are not part of the run at all.
    /// Cached with the rest of the plan.
    pub fn plan_counts(&self) -> (usize, usize, usize) {
        self.cached().plan_counts
    }

    /// Clear the library selection: every added file leaves the view, and
    /// any scan still walking the disk is invalidated so its results do
    /// not refill the cleared list. The running batch and its waiting
    /// queue are independent snapshots — Clear governs only what this
    /// selection would add next, so they keep going. Settings are not
    /// touched. Returns how many probed files were dropped.
    pub fn clear_selection(&mut self) -> usize {
        let dropped = self.files.len();
        self.scan_gen = self.scan_gen.wrapping_add(1);
        self.targets.clear();
        self.files.clear();
        self.file_set.clear();
        self.staged.clear();
        self.bench_rows.clear();
        self.bench_note.clear();
        self.scanning = false;
        self.probing = false;
        self.probe_done = 0;
        self.probe_total = 0;
        dropped
    }

    /// Keep-originals destination folder for one page (`None` = beside
    /// each source).
    pub fn output_dir(&self, target: OutputDirTarget) -> Option<&std::path::Path> {
        match target {
            OutputDirTarget::Shrink => self.shrink_out_dir.as_deref(),
            OutputDirTarget::Convert => self.convert_out_dir.as_deref(),
            OutputDirTarget::Optimize => self.optimize_out_dir.as_deref(),
        }
    }

    /// Set or clear one page's keep-originals destination folder.
    pub fn set_output_dir(&mut self, target: OutputDirTarget, dir: Option<PathBuf>) {
        match target {
            OutputDirTarget::Shrink => self.shrink_out_dir = dir,
            OutputDirTarget::Convert => self.convert_out_dir = dir,
            OutputDirTarget::Optimize => self.optimize_out_dir = dir,
        }
    }

    /// Pending Convert rows grouped by kind for the sidebar's bulk output
    /// selects. Done and failed rows are left out; each group lists the
    /// union of its rows' feasible outputs in canonical order, plus a
    /// no-change option when every row shares one source format.
    pub fn convert_bulk_groups(&self) -> Vec<ConvertBulkGroup> {
        let caps = shrinkr_core::convert::caps();
        let mut groups = Vec::new();
        for kind in ConvertBulkKind::ALL {
            let indices: Vec<usize> = self
                .convert_files
                .iter()
                .enumerate()
                .filter(|(_, f)| !f.done && !f.failed && ConvertBulkKind::of(f) == kind)
                .map(|(i, _)| i)
                .collect();
            if indices.is_empty() {
                continue;
            }
            let pool = kind.pool();
            let mut options: Vec<ConvertBulkOption> = Vec::new();
            let first_src = normalized_ext(&self.convert_files[indices[0]].src_ext);
            let same_source = indices
                .iter()
                .all(|&i| normalized_ext(&self.convert_files[i].src_ext) == first_src);
            if same_source {
                options.push(ConvertBulkOption {
                    ext: first_src.clone(),
                    label: format!("No change (.{first_src})"),
                });
            }
            for t in &pool {
                if !(caps.has_muxer(t.muxer) && caps.has_encoder(t.encoder)) {
                    continue;
                }
                let reachable = indices.iter().any(|&i| {
                    let f = &self.convert_files[i];
                    let has_audio = !f.media.as_ref().is_some_and(|m| m.audio_stream_count == 0);
                    !f.is_source_format(t.ext)
                        && (!shrinkr_core::convert::is_audio_extract(f.kind, t.ext) || has_audio)
                });
                if reachable && !options.iter().any(|o| o.ext == t.ext) {
                    options.push(ConvertBulkOption {
                        ext: t.ext.to_string(),
                        label: format!("{} (.{})", t.label, t.ext),
                    });
                }
            }
            let first_target = self.convert_files[indices[0]].target_ext.to_lowercase();
            let current = if !first_target.is_empty()
                && indices.iter().all(|&i| {
                    self.convert_files[i]
                        .target_ext
                        .eq_ignore_ascii_case(&first_target)
                }) {
                Some(first_target)
            } else {
                None
            };
            if let Some(c) = &current {
                if !options.iter().any(|o| &o.ext == c) {
                    let label = pool
                        .iter()
                        .find(|t| t.ext == c.as_str())
                        .map(|t| format!("{} (.{})", t.label, t.ext))
                        .unwrap_or_else(|| c.to_uppercase());
                    options.push(ConvertBulkOption {
                        ext: c.clone(),
                        label,
                    });
                }
            }
            groups.push(ConvertBulkGroup {
                kind,
                indices,
                options,
                current,
            });
        }
        groups
    }

    /// Apply one output extension to every pending Convert row of `kind`.
    /// Rows already in that format stay out of the queue; rows that cannot
    /// produce it are also left out with a reason instead of running with a
    /// stale target.
    pub fn apply_convert_bulk(&mut self, kind: ConvertBulkKind, target_ext: &str) {
        let ext = target_ext.to_lowercase();
        if ext.is_empty() {
            return;
        }
        for item in &mut self.convert_files {
            if item.done || item.failed || ConvertBulkKind::of(item) != kind {
                continue;
            }
            if item.is_source_format(&ext) {
                item.target_ext = ext.clone();
                item.left_out = Some(format!("Already .{ext}"));
            } else if item.feasible_exts().iter().any(|e| e == &ext) {
                item.target_ext = ext.clone();
                item.left_out = None;
            } else if item.kind == MediaKind::Video
                && shrinkr_core::convert::is_audio_extract(item.kind, &ext)
                && item
                    .media
                    .as_ref()
                    .is_some_and(|m| m.audio_stream_count == 0)
            {
                item.target_ext = ext.clone();
                item.left_out = Some("No audio to extract".to_string());
            } else {
                item.target_ext = ext.clone();
                item.left_out = Some(format!("Can't convert to .{ext}"));
            }
        }
    }

    /// Estimated wall seconds left in the running Convert batch. `None`
    /// when no conversion is running or nothing runnable remains.
    pub fn convert_remaining_secs(&self) -> Option<f64> {
        if !self.convert_executing {
            return None;
        }
        convert_queue_secs(&self.convert_files, true)
    }

    /// Estimated wall seconds for every ready Convert row before a run
    /// starts, shown in the idle action bar.
    pub fn convert_estimate_secs(&self) -> Option<f64> {
        convert_queue_secs(&self.convert_files, false)
    }

    /// Quality protection leaves resolution and the requested audio target
    /// editable. The target is checked per file by EstParams::for_media.
    /// The pinned CQ is the estimator baseline and the full-encode retry
    /// value; the job searches stronger settings from short samples.
    fn apply_preserve_quality(&self, p: &mut EstParams) {
        if !self.preserve_quality {
            return;
        }
        p.cq = PRESERVE_QUALITY_CQ;
        p.all_audio = true;
        p.film_grain = false;
    }

    /// The CQ/CRF the video actually encodes at (Preserve quality pins it).
    pub fn effective_cq(&self) -> u32 {
        if self.preserve_quality {
            PRESERVE_QUALITY_CQ
        } else {
            self.cq
        }
    }

    /// The resolution policy the video actually runs with.
    pub fn effective_scale(&self) -> ScalePolicy {
        self.scale
    }

    /// The audio target the video actually runs with (`None` = Off).
    pub fn effective_opus(&self) -> Option<u32> {
        self.opus_bps
    }

    pub fn effective_keep_subs(&self) -> bool {
        self.preserve_quality || self.keep_subs
    }

    pub fn effective_extra_args(&self) -> &str {
        if self.preserve_quality {
            ""
        } else {
            &self.extra_args
        }
    }

    pub fn est_params(&self) -> EstParams {
        let mut p = EstParams {
            preserve_quality: self.preserve_quality,
            backend: self.backend,
            preset: self.nvenc_preset,
            cq: self.cq,
            scale: self.scale,
            opus_bps: self.opus_bps,
            all_audio: self.all_audio,
            image_cq: self.image_cq,
            image_scale: self.image_scale,
            image_preserve_format: self.image_preserve_format,
            film_grain: self.film_grain,
        };
        self.apply_preserve_quality(&mut p);
        p
    }

    /// Any still image in the library — drives which Pipeline settings
    /// sections are shown (image knobs appear only when they matter).
    pub fn has_images(&self) -> bool {
        self.files
            .iter()
            .any(|f| shrinkr_core::images::is_shrinkable_image(&f.path))
    }

    /// Any non-image (video) file in the library.
    pub fn has_videos(&self) -> bool {
        self.files
            .iter()
            .any(|f| !shrinkr_core::images::is_shrinkable_image(&f.path))
    }

    pub fn eligible(&self) -> Arc<Vec<usize>> {
        Arc::clone(&self.cached().eligible)
    }

    /// Library files still addable to a running batch via the mid-run
    /// Queue button. Warn policy, so below-threshold files count too —
    /// the user pressed this deliberately; the no-gain guard keeps
    /// originals safe when the estimate was optimistic. Estimates use
    /// the running batch's settings snapshot (the chained batch encodes
    /// with it), so a mid-run slider change can't smuggle a file in that
    /// the chain's preflight would then reject for a different reason.
    /// Files already queued, staged for the queue, or already in the
    /// running batch are excluded by path. Cached with the rest of the
    /// plan: this used to re-run a full-library preflight on every
    /// render while a batch streamed progress.
    pub fn queueable(&self) -> Arc<Vec<usize>> {
        Arc::clone(&self.cached().queueable)
    }

    /// Total files waiting across queue segments — the number the run
    /// panel's "(+N waiting)" label and cancel summaries report.
    pub fn pending_len(&self) -> usize {
        self.pending.iter().map(|seg| seg.files.len()).sum()
    }

    /// (eligible_input_bytes, new_bytes, byte delta, est_seconds). The
    /// delta is signed: positive means the estimate grows, negative means
    /// it shrinks — never clamped, so a growing plan reports its real
    /// increase instead of a misleading 0%. Skipped files count toward
    /// neither input nor output — the headline describes exactly the bytes
    /// Process will touch. Images use their own size model and a flat
    /// per-file time (they encode in well under a second; the
    /// frames-per-second model doesn't apply to single frames).
    pub fn estimate(&self) -> (u64, u64, i64, f64) {
        self.cached().estimate
    }

    /// Per-goal estimate over the video library: the goal's encoder and
    /// quality substituted into the current settings, everything else
    /// (resolution, audio, images) as configured. These numbers are what
    /// the Goal segments display, so the speed↔size trade-off is stated
    /// in the batch's own bytes and minutes. Under Preserve quality the goal's CQ
    /// is overridden right back — all three segments share the pinned
    /// quality and differ only in encoder speed and efficiency.
    ///
    /// Only shrinking files enter the percentage: warn verdicts (below
    /// threshold, often growing at a pinned CQ 18) would otherwise read
    /// "+38%" on a shrink axis although the run discards those results
    /// and keeps the originals — they surface as a warned count instead.
    pub fn goal_estimate(&self, goal: Goal) -> GoalEstimate {
        let cache = self.cached();
        match &cache.goals {
            Some(goals) => goals[goal as usize],
            // Capabilities not detected yet — an empty segment beats
            // blocking the UI thread on the trial-encode detection.
            None => GoalEstimate::default(),
        }
    }

    /// (filename, resolution, verdict) rows for the plan list. Resolution
    /// is "?" when the file has no dimensions. `Preflight::Warn` rows are
    /// part of the run but flagged for the user. Muted-codec files come
    /// back as `Preflight::Skip` with a mute reason — they never run, and
    /// the plan list must say why instead of showing their threshold
    /// verdict (which would imply they are queued).
    pub fn preflight_rows(&self) -> Arc<Vec<(String, String, Preflight)>> {
        Arc::clone(&self.cached().preflight_rows)
    }

    /// Estimated output size per library file (index-aligned).
    pub fn file_estimates(&self) -> Arc<Vec<u64>> {
        Arc::clone(&self.cached().file_out)
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.bytes).sum()
    }

    /// Finished items (done or failed).
    pub fn exec_done(&self) -> usize {
        self.exec_items
            .iter()
            .filter(|i| i.done || i.failed)
            .count()
    }

    /// Files that failed this run — leveraged straight out of the run's
    /// own records (`failed_files`): a failed encode placed nothing, so
    /// the snapshot's metadata is exactly what should run again.
    /// Accumulates across chained batches (their ExecDone swaps
    /// `exec_items`, but failures from the previous leg are counted here
    /// until a fresh Process resets the run).
    pub fn retry_files(&self) -> &[MediaFile] {
        &self.failed_files
    }

    /// Group progress: mean of per-file fractions. Monotonic by
    /// construction — per-file fractions only move forward.
    pub fn exec_overall(&self) -> f64 {
        if self.exec_items.is_empty() {
            0.0
        } else {
            self.exec_items.iter().map(|i| i.frac).sum::<f64>() / self.exec_items.len() as f64
        }
    }

    /// Estimated wall seconds left before the whole queue drains: the
    /// running batch's unfinished work plus every file waiting in
    /// `pending`, with each segment costed under the settings it will run
    /// with. Recomputed on every render, so a mid-run Queue / Add to
    /// queue click raises it immediately and progress lowers the current
    /// batch's share. Rows already done, failed, removed or skipped
    /// contribute nothing. `None` when no batch is running.
    ///
    /// Work is counted at the *single-stream* rate and divided only by
    /// [`parallel_gain`], not by the worker count: workers share one
    /// encoder engine, so four workers do not encode four times as fast.
    /// Started files additionally report their own measured encode rate;
    /// that rate already includes contention, so it becomes a floor, not
    /// something to divide again.
    pub fn queue_remaining_secs(&self) -> Option<f64> {
        if !self.executing {
            return None;
        }
        let cfg = self.exec_cfg.as_ref();
        let params = cfg.map(|c| c.params).unwrap_or_else(|| self.est_params());
        let backend = resolve_backend(params.backend, self.caps);
        let parallel = cfg.map(|c| c.parallel).unwrap_or(self.parallel).max(1);
        // Skip/delete decisions beat the queue: a skipped row stays
        // visible (it proves the choice), but it will not encode, so it
        // must not inflate the time left.
        let skips = self.exec_skips.as_ref().and_then(|m| m.lock().ok());
        let skipped = |p: &std::path::Path| skips.as_ref().is_some_and(|g| g.contains(p));
        let mut encode_work = 0.0;
        let mut check_work = 0.0;
        let mut floor = 0.0f64;
        for (i, item) in self.exec_items.iter().enumerate() {
            if item.done || item.failed || item.removed || skipped(&item.path) {
                continue;
            }
            let Some(f) = self.exec_files.get(i) else {
                continue;
            };
            let frac = item.frac.clamp(0.0, 1.0);
            if shrinkr_core::images::is_shrinkable_image(&f.path) {
                let left = IMAGE_WORK_SECS * (1.0 - frac);
                encode_work += left;
                floor = floor.max(left);
                continue;
            }
            // The search runs before the first progress tick, so a file
            // whose encode has started no longer pays for it. The SSIM
            // check runs after the encode and is therefore always ahead.
            let search_left = if frac > 0.0 {
                0.0
            } else {
                search_secs(f, &params, backend)
            };
            let verify_left = verify_secs(f, &params);
            let encode_left = encode_secs(f, &params, backend) * (1.0 - frac);
            encode_work += encode_left;
            check_work += search_left + verify_left;
            // A started file already occupies a worker slot and its fps
            // is the rate this machine actually sustains under the
            // current queue. An unstarted file is a single-stream lower
            // bound: when it is the last one left, the shared-engine gain
            // no longer applies to it.
            if frac > 0.0 && item.fps > 0.5 {
                floor = floor.max(f.total_frames() * (1.0 - frac) / item.fps + verify_left);
            } else {
                floor = floor.max(encode_left + search_left + verify_left);
            }
        }
        let mut eta = encode_work / parallel_gain(parallel) + check_work / verify_gain(parallel);
        eta = eta.max(floor);
        // Waiting segments run one after another, each with its own
        // frozen settings (parallelism included), so their wall time is
        // added per segment rather than mixed into the current batch.
        for seg in &self.pending {
            let seg_backend = resolve_backend(seg.cfg.params.backend, self.caps);
            let seg_parallel = seg.cfg.parallel.max(1);
            let mut seg_encode = 0.0;
            let mut seg_checks = 0.0;
            let mut seg_longest = 0.0f64;
            for f in seg.files.iter().filter(|f| !skipped(&f.path)) {
                let (encode, checks) = file_work_parts(f, &seg.cfg.params, seg_backend);
                seg_encode += encode;
                seg_checks += checks;
                seg_longest = seg_longest.max(encode + checks);
            }
            let wall =
                seg_encode / parallel_gain(seg_parallel) + seg_checks / verify_gain(seg_parallel);
            eta += wall.max(seg_longest);
        }
        Some(eta)
    }

    /// Estimated `(source_bytes, output_bytes)` for the whole queue:
    /// every file in the running batch plus each waiting segment, costed
    /// under the settings it runs with. The run panel renders this as
    /// `50 GB → 38 GB (-24%)`. Recomputed on every render like the ETA,
    /// so a mid-run Queue / Add to queue click raises both totals
    /// immediately. Rows that failed, were removed or were skipped are
    /// excluded — they place nothing — while done rows stay in, so the
    /// pair describes the batch's whole shrink rather than only the part
    /// still to run. `None` when no batch is running.
    pub fn queue_size_estimate(&self) -> Option<(u64, u64)> {
        if !self.executing {
            return None;
        }
        let skips = self.exec_skips.as_ref().and_then(|m| m.lock().ok());
        let skipped = |p: &std::path::Path| skips.as_ref().is_some_and(|g| g.contains(p));
        let mut src = 0u64;
        let mut out = 0u64;
        if let Some(cfg) = self.exec_cfg.as_ref() {
            for (i, f) in self.exec_files.iter().enumerate() {
                if skipped(&f.path)
                    || self
                        .exec_items
                        .get(i)
                        .is_some_and(|item| item.failed || item.removed)
                {
                    continue;
                }
                let (s, o) = file_size_estimate(f, &cfg.params);
                src += s;
                out += o;
            }
        }
        for seg in &self.pending {
            for f in &seg.files {
                if skipped(&f.path) {
                    continue;
                }
                let (s, o) = file_size_estimate(f, &seg.cfg.params);
                src += s;
                out += o;
            }
        }
        Some((src, out))
    }

    pub fn push_log(&mut self, line: String) {
        self.log.push(std::sync::Arc::new(LogEntry::new(line)));
        if self.log.len() > 300 {
            let excess = self.log.len() - 300;
            self.log.drain(..excess);
        }
        self.refresh_log_visible();
    }

    /// Rebuild the rendered window after a log-filter change (push_log
    /// keeps it fresh otherwise).
    pub fn refresh_log_visible(&mut self) {
        let n = self.log.len();
        let start = n.saturating_sub(200);
        self.log_visible = self.log[start..]
            .iter()
            .filter(|e| self.log_filter.visible(e.level))
            .cloned()
            .collect();
    }

    // ── Plan cache ──────────────────────────────────────────────────

    /// Fingerprint over every setting the plan computations read. Any
    /// knob change flips the key and invalidates the cache; progress
    /// ticks touch none of these, so mid-run renders hit.
    fn settings_fp(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.preserve_quality.hash(&mut h);
        self.backend.hash(&mut h);
        self.nvenc_preset.hash(&mut h);
        self.cq.hash(&mut h);
        self.scale.hash(&mut h);
        self.opus_bps.hash(&mut h);
        self.all_audio.hash(&mut h);
        self.film_grain.hash(&mut h);
        self.image_cq.hash(&mut h);
        self.image_scale.hash(&mut h);
        self.image_preserve_format.hash(&mut h);
        self.min_saving_pct.to_bits().hash(&mut h);
        self.skip_efficient.hash(&mut h);
        let mut muted: Vec<&String> = self.muted_codecs.iter().collect();
        muted.sort();
        for c in muted {
            c.hash(&mut h);
        }
        h.finish()
    }

    /// Fingerprint over the library itself. Files are only ever appended
    /// (probes) or wiped (Clear), so count + total bytes + the last path
    /// distinguishes every real change.
    fn files_fp(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.files.len().hash(&mut h);
        self.files.iter().map(|f| f.bytes).sum::<u64>().hash(&mut h);
        if let Some(last) = self.files.last() {
            last.path.hash(&mut h);
        }
        h.finish()
    }

    /// The cached plan (recomputed when its key moved).
    fn cached(&self) -> std::sync::Arc<EstCache> {
        let key = (
            self.settings_fp(),
            self.files_fp(),
            self.caps.is_some(),
            self.queue_fp(),
        );
        let mut slot = self.est_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = slot.as_ref() {
            if c.key == key {
                return std::sync::Arc::clone(c);
            }
        }
        let cache = std::sync::Arc::new(self.compute_est_cache(key));
        *slot = Some(std::sync::Arc::clone(&cache));
        cache
    }

    /// Fingerprint over what `queueable` reads beyond the plan inputs:
    /// the running batch's frozen settings (they decide which files
    /// would join) and the shape of everything already queued (running
    /// rows, pending segments, staged picks). Progress ticks change none
    /// of this; every real queue action changes a count, and the last
    /// paths break length-coincidence ties the same way `files_fp`
    /// does.
    fn queue_fp(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        match self.exec_cfg.as_ref() {
            Some(cfg) => {
                true.hash(&mut h);
                cfg.params.hash(&mut h);
                cfg.threshold.to_bits().hash(&mut h);
                cfg.threshold_policy.hash(&mut h);
            }
            None => false.hash(&mut h),
        }
        self.exec_items.len().hash(&mut h);
        self.pending.len().hash(&mut h);
        for seg in &self.pending {
            seg.files.len().hash(&mut h);
        }
        self.staged.len().hash(&mut h);
        if let Some(last) = self.exec_items.last() {
            last.path.hash(&mut h);
        }
        if let Some(last) = self.staged.last() {
            last.path.hash(&mut h);
        }
        h.finish()
    }

    fn compute_est_cache(&self, key: (u64, u64, bool, u64)) -> EstCache {
        let p = self.est_params();
        let t = self.threshold();
        let policy = self.threshold_policy();
        let eligible: Arc<Vec<usize>> = Arc::new(
            self.files
                .iter()
                .enumerate()
                .filter(|(_, f)| !self.muted_codecs.contains(&f.vcodec))
                .filter(|(_, f)| preflight_auto_with(f, &p, t, policy).will_shrink())
                .map(|(i, _)| i)
                .collect(),
        );
        let plan_counts = {
            let mut counts = (0, 0, 0);
            for f in &self.files {
                if self.muted_codecs.contains(&f.vcodec) {
                    continue;
                }
                match preflight_auto_with(f, &p, t, policy) {
                    Preflight::Shrink { .. } => counts.0 += 1,
                    Preflight::Warn { .. } => counts.1 += 1,
                    Preflight::Skip { .. } => counts.2 += 1,
                }
            }
            counts
        };
        let preflight_rows: Arc<Vec<(String, String, Preflight)>> = Arc::new(
            self.files
                .iter()
                .map(|f| {
                    let name = f
                        .path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("?")
                        .to_string();
                    if self.muted_codecs.contains(&f.vcodec) {
                        let reason = format!("{} muted in Library — not queued", f.vcodec);
                        return (name, f.res_label(), Preflight::Skip { reason });
                    }
                    (name, f.res_label(), preflight_auto_with(f, &p, t, policy))
                })
                .collect(),
        );
        let file_out: Arc<Vec<u64>> = Arc::new(
            self.files
                .iter()
                .map(|f| file_size_estimate(f, &p).1)
                .collect(),
        );
        // Cached shape of the mid-run Queue button: files still addable
        // to the running batch. Warn policy (the click is explicit), the
        // running batch's frozen settings, minus everything already
        // queued, staged or running by path.
        let queueable: Arc<Vec<usize>> = Arc::new({
            let (qp, qt) = match self.exec_cfg.as_ref() {
                Some(cfg) => (cfg.params, cfg.threshold),
                None => (p, t),
            };
            let queued: std::collections::HashSet<&std::path::Path> = self
                .pending
                .iter()
                .flat_map(|seg| seg.files.iter().map(|f| f.path.as_path()))
                .chain(self.staged.iter().map(|f| f.path.as_path()))
                .chain(self.exec_items.iter().map(|i| i.path.as_path()))
                .collect();
            self.files
                .iter()
                .enumerate()
                .filter(|(_, f)| {
                    !self.muted_codecs.contains(&f.vcodec) && !queued.contains(f.path.as_path())
                })
                .filter(|(_, f)| {
                    preflight_auto_with(f, &qp, qt, ThresholdPolicy::Warn).will_shrink()
                })
                .map(|(i, _)| i)
                .collect()
        });
        let estimate = {
            let mut new_b = 0u64;
            let mut encode_work = 0.0;
            let mut check_work = 0.0;
            let backend = resolve_backend(p.backend, self.caps);
            for &i in eligible.iter() {
                let f = &self.files[i];
                if shrinkr_core::images::is_shrinkable_image(&f.path) {
                    new_b += file_size_estimate(f, &p).1;
                } else {
                    new_b += estimate_file(f, &p).new_bytes;
                }
                let (encode, checks) = file_work_parts(f, &p, backend);
                encode_work += encode;
                check_work += checks;
            }
            let total_b: u64 = eligible.iter().map(|&i| self.files[i].bytes).sum();
            let saved = new_b as i64 - total_b as i64;
            let parallel = self.parallel.max(1);
            let secs = encode_work / parallel_gain(parallel) + check_work / verify_gain(parallel);
            (total_b, new_b, saved, secs)
        };
        // Goal segments resolve through hardware capabilities, which land
        // asynchronously; until then they render without estimates.
        let goals = self.caps.map(|caps| {
            let mut arr = [GoalEstimate::default(); 3];
            for (gi, goal) in Goal::ALL.iter().enumerate() {
                let (backend, preset, cq) = goal.resolve(caps);
                let backend = resolve_backend(backend, Some(caps));
                let mut gp = self.est_params();
                gp.backend = backend;
                gp.preset = preset;
                gp.cq = cq;
                self.apply_preserve_quality(&mut gp);
                let mut est = GoalEstimate::default();
                let mut encode_work = 0.0;
                let mut check_work = 0.0;
                for f in &self.files {
                    if shrinkr_core::images::is_shrinkable_image(&f.path) {
                        // Images don't differ across goals — they'd dilute
                        // the segment contrast with three identical numbers.
                        continue;
                    }
                    // Muted codecs are not part of any goal's run either.
                    if self.muted_codecs.contains(&f.vcodec) {
                        continue;
                    }
                    let verdict = preflight_auto_with(f, &gp, t, policy);
                    if !verdict.will_shrink() {
                        continue;
                    }
                    let (encode, checks) = file_work_parts(f, &gp, backend);
                    encode_work += encode;
                    check_work += checks;
                    if verdict.is_warn() {
                        est.warned += 1;
                        est.warned_total_b += f.bytes;
                        est.warned_new_b += estimate_file(f, &gp).new_bytes;
                    } else {
                        est.total_b += f.bytes;
                        est.new_b += estimate_file(f, &gp).new_bytes;
                        est.files += 1;
                    }
                }
                let parallel = self.parallel.max(1);
                est.secs =
                    encode_work / parallel_gain(parallel) + check_work / verify_gain(parallel);
                arr[gi] = est;
            }
            arr
        });
        EstCache {
            key,
            eligible,
            plan_counts,
            preflight_rows,
            file_out,
            estimate,
            goals,
            queueable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shrinkr_core::media::AudioTrack;

    fn app() -> AppState {
        // Quality protection is on by default; use non-pinned raw knobs so
        // the tests prove the override (and that the knobs survive it).
        AppState {
            cq: 32,
            scale: ScalePolicy::Force720p,
            opus_bps: Some(96_000),
            ..Default::default()
        }
    }

    fn video() -> MediaFile {
        MediaFile {
            path: std::path::PathBuf::from("t.mp4"),
            bytes: 1_000_000_000,
            vcodec: "h264".into(),
            width: 1920,
            height: 1080,
            fps: 30.0,
            pix_fmt: "yuv420p".into(),
            bit_depth: 8,
            color_space: String::new(),
            color_primaries: String::new(),
            color_transfer: String::new(),
            color_range: String::new(),
            vbitrate: Some(12_000_000),
            format_bitrate: None,
            duration_s: 600.0,
            audio: vec![AudioTrack {
                codec: "aac".into(),
                bitrate: Some(384_000),
                channels: 2,
                layout: "stereo".into(),
                sample_rate: Some(48000),
            }],
            acodec: "aac".into(),
            rotation_deg: 0,
            video_stream_count: 1,
            audio_stream_count: 1,
            sub_count: 0,
            attach_count: 0,
            has_chapters: false,
        }
    }

    #[test]
    fn preserve_quality_pins_quality_but_allows_resolution_and_safe_audio() {
        let s = app();
        let p = s.est_params();
        assert_eq!(p.cq, PRESERVE_QUALITY_CQ);
        assert!(p.preserve_quality);
        assert_eq!(p.scale, ScalePolicy::Force720p);
        assert_eq!(p.opus_bps, Some(96_000));
        assert!(p.all_audio);
        assert!(!p.film_grain);
        assert!(s.effective_keep_subs());
        assert_eq!(s.effective_scale(), ScalePolicy::Force720p);
        assert_eq!(p.for_media(&video()).opus_bps, None);
        // The raw knobs survive, so unchecking restores them exactly.
        assert_eq!(s.cq, 32);
        assert_eq!(s.scale, ScalePolicy::Force720p);
        assert_eq!(s.opus_bps, Some(96_000));
    }

    #[test]
    fn unchecking_preserve_quality_releases_the_pins() {
        let mut s = app();
        s.preserve_quality = false;
        let p = s.est_params();
        assert_eq!(p.cq, 32);
        assert_eq!(p.scale, ScalePolicy::Force720p);
        assert_eq!(p.opus_bps, Some(96_000));
    }

    #[test]
    fn preserve_quality_goal_estimates_share_the_pinned_quality() {
        // goal_estimate substitutes the goal's own CQ after est_params —
        // it must re-apply the pin, or the segments would silently
        // estimate (and the axis promise) quality the run won't deliver.
        // Thresholds off: a cq18 estimate on a dense source may grow, and
        // the default skip policy would drop the file from the estimate
        // before the two plans could be compared.
        let mut s = app();
        s.scale = ScalePolicy::Preserve;
        s.min_saving_pct = 0.0;
        s.skip_efficient = false;
        s.files.push(video());
        // Goal segments resolve through hardware capabilities; production
        // receives them from the warmup message, tests detect directly.
        s.caps = Some(shrinkr_core::hw::caps());
        let pinned = s.goal_estimate(Goal::Fastest);
        let released = {
            s.preserve_quality = false;
            s.goal_estimate(Goal::Fastest)
        };
        // Growth estimates surface in the warn bucket, not the shrink
        // sum — the pinned run's file lands there; the released (goal CQ)
        // run shrinks it. Compare the per-file output sizes to keep the
        // original inequality: cq18 must estimate bigger.
        assert_eq!(pinned.warned, 1);
        assert_eq!(pinned.files, 0);
        assert!(released.files == 1 && released.warned == 0);
        assert!(
            pinned.warned_new_b > released.new_b,
            "cq{} estimate {} should exceed the goal plan {}",
            PRESERVE_QUALITY_CQ,
            pinned.warned_new_b,
            released.new_b
        );
    }

    #[test]
    fn goal_segments_hide_growth_and_say_no_gain() {
        // The reason for the warn bucket: a pinned CQ 18 run over
        // already-tight sources once read "+38%" on a shrink axis. Growth
        // can never reach the displayed percentage (the run would discard
        // those results and keep the originals anyway).
        let mut s = app();
        s.scale = ScalePolicy::Preserve;
        s.min_saving_pct = 0.0;
        s.skip_efficient = false;
        s.files.push(video());
        // Goal segments resolve through hardware capabilities; production
        // receives them from the warmup message, tests detect directly.
        s.caps = Some(shrinkr_core::hw::caps());
        let est = s.goal_estimate(Goal::Fastest);
        assert_eq!(est.warned_total_b, video().bytes);
        assert!(est.total_b == 0 && est.new_b == 0);
        assert!(est.saving_frac().is_none());
    }

    #[test]
    fn preserve_quality_goal_matching_ignores_the_pinned_cq() {
        let caps = shrinkr_core::hw::HwCaps {
            cuda_hwaccel: true,
            hevc_nvenc: true,
            h264_nvenc: true,
            av1_nvenc_listed: false,
            av1_nvenc_usable: false,
            nvenc_b_ref_mode: false,
            vt_h264: false,
            vt_hevc: false,
            qsv_h264: false,
            qsv_hevc: false,
            qsv_av1_listed: false,
            qsv_av1_usable: false,
            amf_h264: false,
            amf_hevc: false,
            amf_av1_listed: false,
            amf_av1_usable: false,
            svt_av1: true,
            cuvid_decoders: vec![],
            gpu_label: "test".into(),
            hwaccels: vec![],
        };
        // Full matches() demands the goal's CQ (30), which Preserve quality
        // pins away — the segment would never highlight. matches_preserve_quality
        // compares encoder + preset only.
        assert!(!Goal::Fastest.matches(
            VideoBackend::Auto,
            NvencPreset::P4,
            PRESERVE_QUALITY_CQ,
            &caps
        ));
        assert!(Goal::Fastest.matches_preserve_quality(VideoBackend::Auto, NvencPreset::P4, &caps));
        assert!(!Goal::Balanced.matches_preserve_quality(
            VideoBackend::Auto,
            NvencPreset::P4,
            &caps
        ));
        assert!(!Goal::Fastest.matches_preserve_quality(
            VideoBackend::CpuAv1,
            NvencPreset::P4,
            &caps
        ));
    }

    #[test]
    fn goals_resolve_per_hardware() {
        let mut nv40 = shrinkr_core::hw::HwCaps {
            cuda_hwaccel: true,
            hevc_nvenc: true,
            h264_nvenc: true,
            av1_nvenc_listed: true,
            av1_nvenc_usable: true,
            nvenc_b_ref_mode: true,
            vt_h264: false,
            vt_hevc: false,
            qsv_h264: false,
            qsv_hevc: false,
            qsv_av1_listed: false,
            qsv_av1_usable: false,
            amf_h264: false,
            amf_hevc: false,
            amf_av1_listed: false,
            amf_av1_usable: false,
            svt_av1: true,
            cuvid_decoders: vec![],
            gpu_label: "RTX test".into(),
            hwaccels: vec!["cuda".into()],
        };
        // RTX 40: Balanced is the free-savings AV1 NVENC ride, Smallest
        // stays CPU SVT (the name promises minimum bytes, not speed).
        assert_eq!(
            Goal::Balanced.resolve(&nv40),
            (VideoBackend::Av1Nvenc, NvencPreset::P5, 30)
        );
        assert_eq!(
            Goal::Smallest.resolve(&nv40),
            (VideoBackend::CpuAv1, NvencPreset::P7, 32)
        );
        // The resolved values must actually produce a monotonic size
        // ladder on the size model, not just look ordered as numbers.
        let mut size_state = app();
        size_state.preserve_quality = false;
        size_state.scale = ScalePolicy::Preserve;
        let sample = video();
        let estimate = |goal: Goal| {
            let (backend, preset, cq) = goal.resolve(&nv40);
            let mut params = size_state.est_params();
            params.backend = backend;
            params.preset = preset;
            params.cq = cq;
            shrinkr_core::pipeline::estimate_file(&sample, &params).new_bytes
        };
        let fastest_b = estimate(Goal::Fastest);
        let balanced_b = estimate(Goal::Balanced);
        let smallest_b = estimate(Goal::Smallest);
        assert!(
            fastest_b > balanced_b && balanced_b > smallest_b,
            "goal sizes must step down: fastest {fastest_b}, balanced {balanced_b}, smallest {smallest_b}"
        );
        // Same box without SVT in the build: Smallest takes AV1 NVENC at
        // CQ 34, one rung above Balanced's CQ 30.
        nv40.svt_av1 = false;
        assert_eq!(
            Goal::Smallest.resolve(&nv40),
            (VideoBackend::Av1Nvenc, NvencPreset::P6, 34)
        );
        // A Mac: Balanced falls back to Auto (→ VideoToolbox HEVC inside
        // the ladder), Smallest resolves VideoToolbox when SVT is missing
        // or CPU SVT when present.
        let mut mac = shrinkr_core::hw::HwCaps {
            cuda_hwaccel: false,
            hevc_nvenc: false,
            h264_nvenc: false,
            av1_nvenc_listed: false,
            av1_nvenc_usable: false,
            nvenc_b_ref_mode: false,
            vt_h264: true,
            vt_hevc: true,
            qsv_h264: false,
            qsv_hevc: false,
            qsv_av1_listed: false,
            qsv_av1_usable: false,
            amf_h264: false,
            amf_hevc: false,
            amf_av1_listed: false,
            amf_av1_usable: false,
            svt_av1: false,
            cuvid_decoders: vec![],
            gpu_label: "Apple test".into(),
            hwaccels: vec!["videotoolbox".into()],
        };
        assert_eq!(
            Goal::Balanced.resolve(&mac),
            (VideoBackend::Auto, NvencPreset::P5, 32)
        );
        assert_eq!(
            Goal::Smallest.resolve(&mac),
            (VideoBackend::VtHevc, NvencPreset::P5, 34)
        );
        mac.svt_av1 = true;
        assert_eq!(
            Goal::Smallest.resolve(&mac),
            (VideoBackend::CpuAv1, NvencPreset::P7, 32)
        );
    }

    #[test]
    fn time_model_uses_shared_engine_rates_and_resolves_auto() {
        // A CPU-only box must resolve Auto to x264, not inherit the
        // hardware table (the old fallback made it look ~6x faster).
        let cpu = shrinkr_core::hw::HwCaps {
            cuda_hwaccel: false,
            hevc_nvenc: false,
            h264_nvenc: false,
            av1_nvenc_listed: false,
            av1_nvenc_usable: false,
            nvenc_b_ref_mode: false,
            vt_h264: false,
            vt_hevc: false,
            qsv_h264: false,
            qsv_hevc: false,
            qsv_av1_listed: false,
            qsv_av1_usable: false,
            amf_h264: false,
            amf_hevc: false,
            amf_av1_listed: false,
            amf_av1_usable: false,
            svt_av1: false,
            cuvid_decoders: vec![],
            gpu_label: "CPU test".into(),
            hwaccels: vec![],
        };
        assert_eq!(
            resolve_backend(VideoBackend::Auto, Some(&cpu)),
            VideoBackend::CpuX264
        );
        // x265's fixed `slow` preset is ~5x slower than the old table.
        assert!(backend_fps(VideoBackend::CpuX265) < backend_fps(VideoBackend::CpuX264));
        // SVT presets move by roughly 2x per two steps; NVENC's do not.
        assert!(preset_factor(VideoBackend::CpuAv1, NvencPreset::P7) < 0.6);
        assert!(preset_factor(VideoBackend::CpuAv1, NvencPreset::P3) > 1.5);
        assert!(preset_factor(VideoBackend::HevcNvenc, NvencPreset::P3) < 1.5);
        // Bigger frames cost proportionally more; smaller frames do not
        // pretend hardware runs faster (it caps frame rate before pixels).
        assert_eq!(area_factor(FPS_REF_PIXELS), 1.0);
        assert!(area_factor(3840.0 * 2160.0) < 0.3);
        assert_eq!(area_factor(1280.0 * 720.0), 1.0);
    }

    #[test]
    fn preserve_quality_protects_audio_only_runs_too() {
        let mut s = app();
        s.backend = VideoBackend::CopyVideo;
        s.opus_bps = Some(192_000);
        assert_eq!(s.effective_opus(), Some(192_000));
        let p = s.est_params().for_media(&video());
        assert_eq!(p.opus_bps, None, "50% audio cut must become a copy");
        assert!(p.preserve_quality, "size and quality gates still apply");
    }

    #[test]
    fn queueable_counts_below_threshold_files_the_skip_policy_would_drop() {
        // A high threshold puts every file with any estimated saving
        // below it: the skip policy drops it from a run, but the mid-run
        // Queue button is a deliberate click, so warn policy counts it.
        let mut s = app();
        s.preserve_quality = false;
        s.min_saving_pct = 99.0;
        s.files.push(video());
        assert!(s.eligible().is_empty());
        assert_eq!(s.queueable().len(), 1);
    }

    #[test]
    fn muted_codec_stays_in_library_but_never_reaches_the_queue() {
        // Unchecking a codec circle in the Library greys the row out and
        // drops its files from every gate: Process (eligible), the mid-run
        // Queue button (queueable), the headline estimate, the plan rows
        // and the Goal segments. The plan row says "muted", not the
        // threshold verdict — the file isn't queued at all.
        let mut s = app();
        s.preserve_quality = false;
        s.min_saving_pct = 0.0;
        s.skip_efficient = false;
        // Goal segments resolve through hardware capabilities; production
        // receives them from the warmup message, tests detect directly.
        s.caps = Some(shrinkr_core::hw::caps());
        let mut hevc = video();
        hevc.vcodec = "hevc".into();
        hevc.path = std::path::PathBuf::from("h.mkv");
        s.files = vec![video(), hevc];
        s.muted_codecs.insert("h264".into());
        // Both run gates drop the muted codec.
        assert_eq!(*s.eligible(), vec![1]);
        assert_eq!(*s.queueable(), vec![1]);
        // The headline estimate covers exactly the unmuted bytes.
        let (total_b, _, _, _) = s.estimate();
        assert_eq!(total_b, s.files[1].bytes);
        // The plan row explains the skip as a mute; the other file runs.
        let rows = s.preflight_rows();
        assert!(matches!(
            &rows[0].2,
            Preflight::Skip { reason } if reason.contains("muted")
        ));
        assert!(rows[1].2.will_shrink());
        // plan_counts keeps the muted file out of every bucket.
        assert_eq!(s.plan_counts(), (1, 0, 0));
        // Goal segments don't count it either.
        assert_eq!(s.goal_estimate(Goal::Fastest).files, 1);
        // Un-muting puts everything back.
        s.muted_codecs.clear();
        assert_eq!(s.eligible().len(), 2);
    }

    #[test]
    fn queueable_excludes_pending_and_running_files() {
        let mut s = app();
        s.preserve_quality = false;
        s.min_saving_pct = 99.0;
        let mut second = video();
        second.path = std::path::PathBuf::from("t2.mp4");
        let mut third = video();
        third.path = std::path::PathBuf::from("t3.mp4");
        s.files = vec![video(), second.clone(), third];
        s.executing = true;
        s.exec_cfg = Some(ExecCfg {
            params: s.est_params(),
            keep_subs: true,
            parallel: 2,
            replace: true,
            out_dir: None,
            threshold: 99.0,
            threshold_policy: ThresholdPolicy::Skip,
            extra_args: vec![],
        });
        // One file queued behind the batch (a mid-run addition segment),
        // one pending in the queue.
        s.pending.push(PendingSegment {
            files: vec![second.clone()],
            cfg: s.exec_cfg.clone().unwrap(),
            warn: true,
        });
        // The first video is the file currently encoding.
        s.exec_items.push(ExecItem::new(
            "t.mp4".into(),
            s.files[0].path.clone(),
            "1920x1080".into(),
        ));
        s.exec_items.push(ExecItem::new(
            "t2.mp4".into(),
            second.path,
            "1920x1080".into(),
        ));
        // Only the untouched third file is addable.
        assert_eq!(*s.queueable(), vec![2]);
    }

    #[test]
    fn queueable_excludes_staged_files() {
        // Staged mid-run scan results aren't queued yet, but queueing
        // them via the Queue button would double up — the Add to queue
        // click is their commit gate, so the excluded block covers it.
        let mut s = app();
        s.preserve_quality = false;
        s.min_saving_pct = 99.0;
        let mut second = video();
        second.path = std::path::PathBuf::from("t2.mp4");
        let mut third = video();
        third.path = std::path::PathBuf::from("t3.mp4");
        s.files = vec![video(), second.clone(), third];
        s.executing = true;
        s.exec_cfg = Some(ExecCfg {
            params: s.est_params(),
            keep_subs: true,
            parallel: 2,
            replace: true,
            out_dir: None,
            threshold: 99.0,
            threshold_policy: ThresholdPolicy::Skip,
            extra_args: vec![],
        });
        s.staged.push(second);
        // The staged file drops out; the untouched first and third files
        // stay addable via the Queue button.
        assert_eq!(*s.queueable(), vec![0, 2]);
    }

    #[test]
    fn pending_len_counts_files_across_segments() {
        // The waiting count flattens segments: two additions with 1 and
        // 2 files read as 3 files waiting behind the batch.
        let mut s = app();
        let params = s.est_params();
        let seg = move |files: Vec<MediaFile>| PendingSegment {
            files,
            cfg: ExecCfg {
                params: params.clone(),
                keep_subs: true,
                parallel: 2,
                replace: true,
                out_dir: None,
                threshold: 10.0,
                threshold_policy: ThresholdPolicy::Warn,
                extra_args: vec![],
            },
            warn: false,
        };
        s.pending.push(seg(vec![video()]));
        s.pending.push(seg(vec![video(), video()]));
        assert_eq!(s.pending_len(), 3);
    }

    #[test]
    fn clear_selection_drops_library_and_invalidates_inflight_scan_but_keeps_the_queue() {
        // Clear is a selection action: it removes probed rows, waiting
        // targets and mid-run staging, and bumps the scan token so an
        // in-flight probe cannot refill the list. The running batch and
        // its pending queue are independent snapshots and keep going;
        // settings survive untouched.
        let mut s = app();
        s.executing = true;
        s.files = vec![video(), video()];
        s.targets = vec![PathBuf::from("picked-folder")];
        s.staged = vec![video()];
        s.scanning = true;
        s.probing = true;
        s.probe_done = 1;
        s.probe_total = 3;
        s.bench_note = "measured".into();
        let cfg = ExecCfg {
            params: s.est_params(),
            keep_subs: true,
            parallel: 2,
            replace: true,
            out_dir: None,
            threshold: 10.0,
            threshold_policy: ThresholdPolicy::Warn,
            extra_args: vec![],
        };
        s.exec_cfg = Some(cfg.clone());
        s.exec_files = vec![video()];
        s.pending.push(PendingSegment {
            files: vec![video()],
            cfg,
            warn: true,
        });
        let gen_before = s.scan_gen;
        let cq_before = s.cq;

        let dropped = s.clear_selection();

        assert_eq!(dropped, 2);
        assert!(s.files.is_empty());
        assert!(s.targets.is_empty());
        assert!(s.staged.is_empty());
        assert!(s.bench_note.is_empty());
        assert!(!s.scanning && !s.probing);
        assert_eq!((s.probe_done, s.probe_total), (0, 0));
        assert_eq!(s.scan_gen, gen_before + 1);
        // The run and everything queued behind it are untouched.
        assert_eq!(s.exec_files.len(), 1);
        assert_eq!(s.pending_len(), 1);
        // Settings are not part of the selection.
        assert_eq!(s.cq, cq_before);
    }

    #[test]
    fn queue_eta_covers_running_and_waiting_files_and_grows_with_queue_additions() {
        // The run panel's "left in the queue" number: unfinished rows of
        // the running batch plus each pending segment's wall time, under
        // the settings that segment will run with. Adding a segment
        // mid-run must raise the ETA on the next render.
        let mut s = app();
        s.preserve_quality = false;
        s.backend = VideoBackend::HevcNvenc;
        s.executing = true;
        let cfg = ExecCfg {
            params: s.est_params(),
            keep_subs: true,
            parallel: 2,
            replace: true,
            out_dir: None,
            threshold: 10.0,
            threshold_policy: ThresholdPolicy::Warn,
            extra_args: vec![],
        };
        s.exec_cfg = Some(cfg.clone());
        // 600 s at 30 fps = 18 000 frames. Each video costs the single-
        // stream rate; two workers do not double encoder throughput, they
        // only add `parallel_gain(2)`.
        let per_file = 18_000.0 / backend_fps(VideoBackend::HevcNvenc);
        let gain = parallel_gain(2);
        let mut files = Vec::new();
        for name in ["a.mp4", "b.mp4", "c.mp4", "d.mp4"] {
            let mut f = video();
            f.path = PathBuf::from(name);
            files.push(f);
        }
        s.exec_items = files
            .iter()
            .map(|f| {
                ExecItem::new(
                    f.path.file_name().unwrap().to_string_lossy().into_owned(),
                    f.path.clone(),
                    "1920x1080".into(),
                )
            })
            .collect();
        s.exec_files = files;
        s.exec_total = 4;
        // Four unstarted videos: four single-stream costs over the shared
        // engine's measured 2-worker gain.
        let batch_only = s.queue_remaining_secs().expect("batch is running");
        let batch = |n: f64| n * per_file / gain;
        // A waiting segment with one file cannot be divided by a gain —
        // it will run alone once its turn comes.
        let single = per_file;
        assert!((batch_only - batch(4.0)).abs() < 0.01, "{batch_only}");
        // Each queued-behind-batch video adds one more file's cost.
        let mut queued_one = video();
        queued_one.path = PathBuf::from("q1.mp4");
        s.pending.push(PendingSegment {
            files: vec![queued_one],
            cfg: cfg.clone(),
            warn: true,
        });
        let with_one = s.queue_remaining_secs().unwrap();
        assert!(
            (with_one - (batch(4.0) + single)).abs() < 0.01,
            "{with_one}"
        );
        // A second addition raises it again — the update the UI promises.
        let mut queued_two = video();
        queued_two.path = PathBuf::from("q2.mp4");
        s.pending.push(PendingSegment {
            files: vec![queued_two],
            cfg,
            warn: true,
        });
        let with_two = s.queue_remaining_secs().unwrap();
        assert!(
            (with_two - (batch(4.0) + 2.0 * single)).abs() < 0.01,
            "{with_two}"
        );
        assert!(with_two > with_one);
        // Two current files finishing leaves two running + two waiting.
        s.exec_items[0].done = true;
        s.exec_items[0].frac = 1.0;
        s.exec_items[1].done = true;
        s.exec_items[1].frac = 1.0;
        let after_progress = s.queue_remaining_secs().unwrap();
        assert!(
            (after_progress - (batch(2.0) + 2.0 * single)).abs() < 0.01,
            "{after_progress}"
        );
        // Skipping a waiting file takes it back out of the estimate while
        // its row stays in the segment.
        let skipped_path = s.pending[0].files[0].path.clone();
        s.exec_skips = Some(Arc::new(Mutex::new(HashSet::from([skipped_path]))));
        let after_skip = s.queue_remaining_secs().unwrap();
        assert!(
            (after_skip - (batch(2.0) + single)).abs() < 0.01,
            "{after_skip}"
        );
        // Nothing runs when the batch ends.
        s.executing = false;
        assert_eq!(s.queue_remaining_secs(), None);
    }

    #[test]
    fn queue_eta_never_divides_by_the_raw_worker_count() {
        // Four NVENC workers share one engine. The old model divided the
        // 600 fps table by 4; the live ETA must not shrink by 4x when the
        // slider moves 1 → 4.
        assert_eq!(parallel_gain(1), 1.0);
        assert!(parallel_gain(4) > 1.0 && parallel_gain(4) < 1.5);
        assert_eq!(parallel_gain(64), 1.25);
    }

    #[test]
    fn nvenc_four_worker_eta_matches_the_measured_batch() {
        // Measured on an RTX 3060 laptop: four 22-minute 1080p episodes at
        // parallel=4 finish in ~200 s each (≈150 fps per stream, ≈600 fps
        // aggregate). The old /parallel model predicted ~52 s per group.
        let mut s = app();
        s.preserve_quality = false;
        s.backend = VideoBackend::HevcNvenc;
        s.scale = ScalePolicy::Preserve;
        s.parallel = 4;
        s.executing = true;
        s.exec_cfg = Some(ExecCfg {
            params: s.est_params(),
            keep_subs: true,
            parallel: 4,
            replace: true,
            out_dir: None,
            threshold: 10.0,
            threshold_policy: ThresholdPolicy::Warn,
            extra_args: vec![],
        });
        let mut files = Vec::new();
        for name in ["a.mkv", "b.mkv", "c.mkv", "d.mkv"] {
            let mut f = video();
            f.path = PathBuf::from(name);
            f.duration_s = 22.0 * 60.0;
            f.fps = 500.0 / 21.0;
            files.push(f);
        }
        s.exec_items = files
            .iter()
            .map(|f| {
                ExecItem::new(
                    f.path.file_name().unwrap().to_string_lossy().into_owned(),
                    f.path.clone(),
                    "1920x1080".into(),
                )
            })
            .collect();
        s.exec_files = files;
        s.exec_total = 4;
        let eta = s.queue_remaining_secs().expect("batch is running");
        assert!(
            (180.0..=260.0).contains(&eta),
            "measured batch ≈200s, model {eta}"
        );
    }

    #[test]
    fn preserve_quality_eta_includes_search_and_full_file_ssim() {
        let mut s = app();
        s.backend = VideoBackend::HevcNvenc;
        s.preserve_quality = false;
        s.executing = true;
        let cfg = ExecCfg {
            params: s.est_params(),
            keep_subs: true,
            parallel: 1,
            replace: true,
            out_dir: None,
            threshold: 10.0,
            threshold_policy: ThresholdPolicy::Warn,
            extra_args: vec![],
        };
        s.exec_cfg = Some(cfg);
        let f = video();
        s.exec_items = vec![ExecItem::new(
            "t.mp4".into(),
            f.path.clone(),
            "1920x1080".into(),
        )];
        s.exec_files = vec![f.clone()];
        s.exec_total = 1;
        let plain = s.queue_remaining_secs().unwrap();
        // The default mode searches CQ from samples and then SSIM-checks
        // the complete file; both run on the worker after the encode and
        // must show up in the ETA.
        s.preserve_quality = true;
        s.exec_cfg = Some(ExecCfg {
            params: s.est_params(),
            keep_subs: true,
            parallel: 1,
            replace: true,
            out_dir: None,
            threshold: 10.0,
            threshold_policy: ThresholdPolicy::Warn,
            extra_args: vec![],
        });
        let guarded = s.queue_remaining_secs().unwrap();
        assert!(guarded > plain * 1.5, "plain {plain}, guarded {guarded}");
    }

    #[test]
    fn queue_size_estimate_covers_running_and_waiting_files_and_grows_with_queue_additions() {
        // The run panel's source → estimated-output line uses the same
        // model as the plan: the running batch's files plus every waiting
        // segment, each under its own settings. A queue addition must
        // raise both totals on the next render.
        let mut s = app();
        s.preserve_quality = false;
        s.executing = true;
        let cfg = ExecCfg {
            params: s.est_params(),
            keep_subs: true,
            parallel: 2,
            replace: true,
            out_dir: None,
            threshold: 10.0,
            threshold_policy: ThresholdPolicy::Warn,
            extra_args: vec![],
        };
        s.exec_cfg = Some(cfg.clone());
        let a = video();
        let mut b = video();
        b.path = PathBuf::from("b.mp4");
        s.exec_items = vec![
            ExecItem::new("t.mp4".into(), a.path.clone(), "1920x1080".into()),
            ExecItem::new("b.mp4".into(), b.path.clone(), "1920x1080".into()),
        ];
        s.exec_files = vec![a.clone(), b.clone()];
        let (src, out) = s.queue_size_estimate().expect("batch is running");
        assert_eq!(src, a.bytes + b.bytes);
        let expected_out =
            file_size_estimate(&a, &cfg.params).1 + file_size_estimate(&b, &cfg.params).1;
        assert_eq!(out, expected_out);
        // A queued-behind-batch file joins both totals immediately.
        let mut queued = video();
        queued.path = PathBuf::from("q.mp4");
        let queued_out = file_size_estimate(&queued, &cfg.params).1;
        s.pending.push(PendingSegment {
            files: vec![queued.clone()],
            cfg,
            warn: true,
        });
        let (src2, out2) = s.queue_size_estimate().unwrap();
        assert_eq!(src2, src + queued.bytes);
        assert_eq!(out2, out + queued_out);
        assert!(src2 > src && out2 > out);
        // Skipping a waiting file takes it back out of the totals (the
        // row stays visible, but nothing will be written for it).
        s.exec_skips = Some(Arc::new(Mutex::new(HashSet::from([queued.path.clone()]))));
        assert_eq!(s.queue_size_estimate().unwrap(), (src, out));
        // Nothing runs when the batch ends.
        s.executing = false;
        assert_eq!(s.queue_size_estimate(), None);
    }

    #[test]
    fn pop_next_segment_drops_skipped_files_and_emptied_segments() {
        // A skipped waiting file must not run when its chain leg starts:
        // pop_next_segment filters it out, counts it in `dropped`, and
        // skips segments it emptied without surfacing them.
        let mut s = app();
        let params = s.est_params();
        let seg = move |files: Vec<MediaFile>| PendingSegment {
            files,
            cfg: ExecCfg {
                params: params.clone(),
                keep_subs: true,
                parallel: 2,
                replace: true,
                out_dir: None,
                threshold: 10.0,
                threshold_policy: ThresholdPolicy::Warn,
                extra_args: vec![],
            },
            warn: false,
        };
        let mut second = video();
        second.path = std::path::PathBuf::from("t2.mp4");
        s.pending.push(seg(vec![video()]));
        s.pending.push(seg(vec![video(), second.clone()]));
        // Only the default path ("t.mp4") is skipped: the first segment
        // empties and dies, the second keeps its second file.
        let mut skips = HashSet::new();
        skips.insert(video().path);
        let (seg, dropped) = pop_next_segment(&mut s.pending, &skips);
        // Every skipped file is accounted for: 1 (segment emptied) + 1.
        assert_eq!(dropped, 2);
        // The surviving segment holds only the untouched second file:
        // both skipped videos were dropped with their segments/peers.
        let seg = seg.expect("second segment has a runnable file");
        assert_eq!(seg.files.len(), 1);
        assert_eq!(seg.files[0].path, second.path);
        assert!(s.pending.is_empty());
        // Nothing runnable left: None arrives with no further drops.
        let (none, dropped) = pop_next_segment(&mut s.pending, &skips);
        assert!(none.is_none());
        assert_eq!(dropped, 0);
    }

    #[test]
    fn bulk_convert_updates_pending_rows_and_leaves_matching_format_out() {
        let caps = shrinkr_core::convert::caps();
        if !(caps.has_muxer("mp4") && caps.has_encoder("libx264")) {
            return;
        }
        let mut s = app();
        let item = |name: &str, ext: &str, target: &str| {
            let mut it = ConvertItem::new(PathBuf::from(name), 1_000, MediaKind::Video, ext.into());
            it.media = Some(video());
            it.target_ext = target.into();
            it
        };
        let mut finished = item("done.avi", "avi", "webm");
        finished.done = true;
        s.convert_files = vec![
            item("a.mov", "mov", "mp4"),
            item("b.mp4", "mp4", "mkv"),
            item("c.mkv", "mkv", "mp4"),
            finished,
        ];
        assert!(s.convert_files[1].runnable());
        let groups = s.convert_bulk_groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].kind, ConvertBulkKind::Video);
        assert_eq!(groups[0].indices, vec![0, 1, 2]);
        assert!(groups[0].current.is_none());
        assert!(groups[0].options.iter().any(|o| o.ext == "mp4"));

        s.apply_convert_bulk(ConvertBulkKind::Video, "mp4");
        assert_eq!(s.convert_files[0].target_ext, "mp4");
        assert!(s.convert_files[0].left_out.is_none());
        assert_eq!(s.convert_files[1].target_ext, "mp4");
        assert_eq!(s.convert_files[1].left_out.as_deref(), Some("Already .mp4"));
        assert_eq!(s.convert_files[1].status_text(false), "Already .mp4");
        assert!(!s.convert_files[1].runnable());
        assert_eq!(s.convert_files[2].target_ext, "mp4");
        assert!(s.convert_files[2].left_out.is_none());
        assert_eq!(s.convert_files[3].target_ext, "webm");

        let groups = s.convert_bulk_groups();
        assert_eq!(groups[0].current.as_deref(), Some("mp4"));
        assert!(groups[0].options.iter().any(|o| o.ext == "mp4"));
    }

    #[test]
    fn bulk_convert_offers_no_change_when_every_row_shares_a_source_format() {
        let mut s = app();
        let mut a = ConvertItem::new(
            PathBuf::from("a.mp4"),
            1_000,
            MediaKind::Video,
            "mp4".into(),
        );
        a.target_ext = "mkv".into();
        let mut b = a.clone();
        b.path = PathBuf::from("b.mp4");
        s.convert_files = vec![a, b];
        let groups = s.convert_bulk_groups();
        assert_eq!(groups[0].current.as_deref(), Some("mkv"));
        assert!(groups[0]
            .options
            .iter()
            .any(|o| o.ext == "mp4" && o.label == "No change (.mp4)"));
        s.apply_convert_bulk(ConvertBulkKind::Video, "mp4");
        assert!(s
            .convert_files
            .iter()
            .all(|f| f.left_out.as_deref() == Some("Already .mp4")));
        let groups = s.convert_bulk_groups();
        assert_eq!(groups[0].current.as_deref(), Some("mp4"));
        assert!(groups[0].options.iter().any(|o| o.ext == "mp4"));
    }

    #[test]
    fn bulk_convert_leaves_out_silent_video_for_audio_extraction() {
        let caps = shrinkr_core::convert::caps();
        if !(caps.has_muxer("mp3") && caps.has_encoder("libmp3lame")) {
            return;
        }
        let mut s = app();
        let mut silent_media = video();
        silent_media.audio_stream_count = 0;
        let mut silent = ConvertItem::new(
            PathBuf::from("silent.mp4"),
            1_000,
            MediaKind::Video,
            "mp4".into(),
        );
        silent.media = Some(silent_media);
        silent.target_ext = "mkv".into();
        let mut sound = ConvertItem::new(
            PathBuf::from("sound.mkv"),
            1_000,
            MediaKind::Video,
            "mkv".into(),
        );
        sound.media = Some(video());
        sound.target_ext = "mp4".into();
        s.convert_files = vec![silent, sound];
        let groups = s.convert_bulk_groups();
        assert!(groups[0].options.iter().any(|o| o.ext == "mp3"));
        s.apply_convert_bulk(ConvertBulkKind::Video, "mp3");
        assert_eq!(s.convert_files[0].target_ext, "mp3");
        assert_eq!(
            s.convert_files[0].left_out.as_deref(),
            Some("No audio to extract")
        );
        assert!(!s.convert_files[0].runnable());
        assert_eq!(s.convert_files[1].target_ext, "mp3");
        assert!(s.convert_files[1].left_out.is_none());
        assert!(s.convert_files[1].runnable());
    }

    #[test]
    fn bulk_convert_groups_documents_by_family() {
        let mut s = app();
        let doc = |name: &str, ext: &str| {
            let mut item =
                ConvertItem::new(PathBuf::from(name), 1_000, MediaKind::Document, ext.into());
            item.target_ext = "pdf".into();
            item
        };
        s.convert_files = vec![
            doc("a.docx", "docx"),
            doc("b.xlsx", "xlsx"),
            doc("c.pptx", "pptx"),
            doc("d.odt", "odt"),
        ];
        let groups = s.convert_bulk_groups();
        let kinds: Vec<ConvertBulkKind> = groups.iter().map(|g| g.kind).collect();
        assert_eq!(
            kinds,
            vec![
                ConvertBulkKind::Documents,
                ConvertBulkKind::Spreadsheets,
                ConvertBulkKind::Presentations
            ]
        );
        assert_eq!(groups[0].indices, vec![0, 3]);
        assert_eq!(groups[1].indices, vec![1]);
        assert_eq!(groups[2].indices, vec![2]);
        s.apply_convert_bulk(ConvertBulkKind::Spreadsheets, "xlsx");
        assert_eq!(s.convert_files[1].target_ext, "xlsx");
        assert_eq!(
            s.convert_files[1].left_out.as_deref(),
            Some("Already .xlsx")
        );
        assert_eq!(s.convert_files[0].target_ext, "pdf");
    }

    #[test]
    fn convert_eta_tracks_ready_rows_progress_and_target() {
        let mut s = app();
        let make = |name: &str, ext: &str, target: &str| {
            let mut it =
                ConvertItem::new(PathBuf::from(name), 1_000_000, MediaKind::Video, ext.into());
            it.media = Some(video());
            it.target_ext = target.into();
            it
        };
        let mut single = app();
        single.convert_files = vec![make("a.mkv", "mkv", "mp4")];
        let one = single.convert_estimate_secs().unwrap();
        assert!(one > 0.0);
        assert_eq!(single.convert_remaining_secs(), None);

        s.convert_files = vec![make("a.mkv", "mkv", "mp4"), make("b.mkv", "mkv", "mp4")];
        let two = s.convert_estimate_secs().unwrap();
        assert!(two > one && two < one * 2.0);
        s.convert_files[0].done = true;
        assert_eq!(s.convert_estimate_secs(), Some(one));
        s.convert_files[1].left_out = Some("Already .mp4".into());
        assert_eq!(s.convert_estimate_secs(), None);
        s.convert_files[1].left_out = None;

        s.convert_executing = true;
        assert_eq!(s.convert_remaining_secs(), Some(one));
        s.convert_files[1].frac = 0.5;
        let halfway = s.convert_remaining_secs().unwrap();
        assert!(
            (halfway - one * 0.5).abs() < 1e-6,
            "one={one}, halfway={halfway}"
        );

        // Re-encoding WebM is much slower than remuxing to MP4.
        let mut webm = app();
        webm.convert_files = vec![make("a.mkv", "mkv", "webm")];
        let slow = webm.convert_estimate_secs().unwrap();
        assert!(slow > one * 5.0, "webm={slow}, mp4={one}");
    }

    #[test]
    fn output_dir_targets_are_independent() {
        let mut s = app();
        for target in [
            OutputDirTarget::Shrink,
            OutputDirTarget::Convert,
            OutputDirTarget::Optimize,
        ] {
            assert_eq!(s.output_dir(target), None);
        }
        s.set_output_dir(OutputDirTarget::Convert, Some(PathBuf::from("out")));
        assert_eq!(
            s.output_dir(OutputDirTarget::Convert),
            Some(std::path::Path::new("out"))
        );
        assert_eq!(s.output_dir(OutputDirTarget::Shrink), None);
        assert_eq!(s.output_dir(OutputDirTarget::Optimize), None);
        s.set_output_dir(OutputDirTarget::Convert, None);
        assert_eq!(s.output_dir(OutputDirTarget::Convert), None);
    }

    #[test]
    fn default_settings_are_safe_and_match_the_readme() {
        let s = AppState::default();
        // Preserve quality is the GUI default...
        assert!(s.preserve_quality);
        // ...and the stored defaults already keep every track, so turning
        // the mode off does not silently drop subtitles or extra audio.
        assert!(s.keep_subs);
        assert!(s.all_audio);
        assert!(s.skip_processed);
        // Originals are kept unless the user explicitly opts into replace.
        assert!(!s.replace);
        assert!(!s.convert_replace);
        assert!(!s.optimize_replace);
    }

    #[test]
    fn optimize_item_status_tracks_work_and_no_gain() {
        let mut item = OptimizeItem::new(
            std::path::PathBuf::from("report.pdf"),
            4096,
            OptimizeKind::Pdf,
        );
        // Idle rows stay quiet; "Waiting" only while a batch runs.
        assert_eq!(item.status_text(false), "");
        assert_eq!(item.status_text(true), "Waiting");
        assert!(item.runnable());
        item.frac = 0.05;
        assert_eq!(item.status_text(true), "Working…");
        item.done = true;
        item.frac = 1.0;
        item.no_gain = true;
        assert_eq!(item.status_text(false), "Already optimal");
        assert!(!item.runnable());
    }

    #[test]
    fn optimize_summary_counts_outcomes_and_savings() {
        let mut placed = OptimizeItem::new(
            std::path::PathBuf::from("a.png"),
            1_000,
            OptimizeKind::Image,
        );
        placed.done = true;
        placed.output_bytes = 600;
        let mut skipped = OptimizeItem::new(
            std::path::PathBuf::from("b.png"),
            2_000,
            OptimizeKind::Image,
        );
        skipped.done = true;
        skipped.no_gain = true;
        let mut failed =
            OptimizeItem::new(std::path::PathBuf::from("c.pdf"), 3_000, OptimizeKind::Pdf);
        failed.failed = true;
        let untouched = OptimizeItem::new(
            std::path::PathBuf::from("d.png"),
            4_000,
            OptimizeKind::Image,
        );
        let items = vec![placed, skipped, failed, untouched];
        let summary = OptimizeSummary::from_run(&items, &[0, 1, 2, 3]);
        assert_eq!(summary.files, 4);
        assert_eq!(summary.optimized, 1);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.errors, 1);
        assert_eq!(summary.start_bytes, 10_000);
        // 600 placed + 2_000 + 3_000 + 4_000 kept originals.
        assert_eq!(summary.output_bytes, 9_600);
        assert_eq!(summary.saved_bytes(), 400);
        assert_eq!(summary.saved_pct(), 4.0);
        assert!(summary.has_outcomes());
    }

    #[test]
    fn optimize_summary_only_covers_the_batch_indices() {
        let mut placed = OptimizeItem::new(
            std::path::PathBuf::from("a.png"),
            1_000,
            OptimizeKind::Image,
        );
        placed.done = true;
        placed.output_bytes = 500;
        let untouched = OptimizeItem::new(
            std::path::PathBuf::from("b.png"),
            2_000,
            OptimizeKind::Image,
        );
        let summary = OptimizeSummary::from_run(&[placed, untouched], &[1]);
        assert_eq!(summary.files, 1);
        assert_eq!(summary.start_bytes, 2_000);
        assert_eq!(summary.output_bytes, 2_000);
        assert_eq!(summary.saved_bytes(), 0);
        assert_eq!(summary.saved_pct(), 0.0);
        // No per-file outcome: the card stays hidden for a failed hand-off.
        assert!(!summary.has_outcomes());

        let empty = OptimizeSummary::from_run(&[], &[]);
        assert_eq!(empty.files, 0);
        assert_eq!(empty.saved_pct(), 0.0);
    }
}
