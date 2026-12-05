//! Benchmark mode: same source(s) through x264 CRF28 (baseline A), HEVC
//! NVENC CQ28 at P3–P6 (B–E), plus AV1 NVENC P5 (F) and SVT-AV1 preset 8
//! (G) when this machine can run them — recording size/time/fps/
//! realtime/GPU per row. The shared CQ 28 maps to SVT CRF 40; the CSV
//! reports the CRF the encoder actually received.
//!
//! Every successful row also feeds the estimate calibration
//! (`crate::calib`): measured size vs the model's prediction becomes a
//! per-encoder correction factor, persisted and applied to future
//! estimates. Benchmarking once makes the Goal-segment numbers measured
//! on this GPU instead of from a generic table.
//!
//! Usable two ways:
//!
//! * CLI: `shrinkr-cli --benchmark <file|dir> [--bench-full] [--bench-out DIR] [--cq 28] [--dry-run]`
//! * GUI: "Benchmark" section on the main window (runs the first eligible
//!   file, shows the table, offers CSV save).

use crate::ffmpeg::{EncodeBackend, FfmpegBackend};
use crate::media::{human_bytes, MediaFile};
use crate::pipeline::{EstParams, Level, NvencPreset, ScalePolicy, VideoBackend};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct BenchItem {
    pub tag: String, // "A:x264", "B:P3", ...
    pub backend: VideoBackend,
    pub preset: NvencPreset, // ignored for x264
    pub cq: u32,
}

/// Rows are capability-gated: a machine that can't run an encoder never
/// sees (or waits through) its row.
pub fn matrix(cq: u32, caps: &crate::hw::HwCaps) -> Vec<BenchItem> {
    let mut v = vec![BenchItem {
        tag: "A:x264-crf28".into(),
        backend: VideoBackend::CpuX264,
        preset: NvencPreset::P5,
        cq: 28, // baseline stays pinned; the other rows sweep `cq`
    }];
    if caps.hevc_nvenc {
        for (p, tag) in [
            (NvencPreset::P3, "B:nvenc-p3"),
            (NvencPreset::P4, "C:nvenc-p4"),
            (NvencPreset::P5, "D:nvenc-p5"),
            (NvencPreset::P6, "E:nvenc-p6"),
        ] {
            v.push(BenchItem {
                tag: tag.into(),
                backend: VideoBackend::HevcNvenc,
                preset: p,
                cq,
            });
        }
    }
    if caps.av1_nvenc_usable {
        v.push(BenchItem {
            tag: "F:av1-nvenc-p5".into(),
            backend: VideoBackend::Av1Nvenc,
            preset: NvencPreset::P5,
            cq,
        });
    }
    if caps.svt_av1 {
        v.push(BenchItem {
            tag: "G:svt-av1-p8".into(),
            backend: VideoBackend::CpuAv1,
            preset: NvencPreset::P5, // P5 maps to SVT preset 8
            cq,
        });
    }
    v
}

#[derive(Clone, Debug)]
pub struct BenchRow {
    pub tag: String,
    pub source: String,
    pub src_bytes: u64,
    pub src_dur: f64,
    pub src_res: String,
    pub src_vcodec: String,
    pub encoder: String,
    pub preset: String,
    pub quality: String,
    pub out_bytes: i64, // -1 on failure/skip
    pub elapsed_s: f64,
    pub avg_fps: f64,
    pub realtime: f64,
    pub ratio: f64,
    pub gpu_avg: u32,
    pub gpu_max: u32,
    pub sampled: bool,
    pub status: String,
}

impl BenchRow {
    pub fn csv_header() -> &'static str {
        "tag,source,src_bytes,src_dur_s,src_res,src_vcodec,encoder,preset,quality,out_bytes,elapsed_s,avg_fps,realtime_x,ratio_pct,gpu_avg,gpu_max,status"
    }
    pub fn csv_line(&self) -> String {
        format!(
            "{},{},{},{:.1},{},{},{},{},{},{},{:.1},{:.1},{:.2},{:.1},{},{},{}",
            csv_esc(&self.tag),
            csv_esc(&self.source),
            self.src_bytes,
            self.src_dur,
            self.src_res,
            self.src_vcodec,
            self.encoder,
            self.preset,
            self.quality,
            self.out_bytes,
            self.elapsed_s,
            self.avg_fps,
            self.realtime,
            self.ratio * 100.0,
            self.gpu_avg,
            self.gpu_max,
            csv_esc(&self.status),
        )
    }

    pub fn fail(tag: &str, m: &MediaFile, status: String) -> Self {
        Self {
            tag: tag.into(),
            source: m.path.display().to_string(),
            src_bytes: m.bytes,
            src_dur: m.duration_s,
            src_res: m.res_label(),
            src_vcodec: m.vcodec.clone(),
            encoder: "-".into(),
            preset: "-".into(),
            quality: "-".into(),
            out_bytes: -1,
            elapsed_s: 0.0,
            avg_fps: 0.0,
            realtime: 0.0,
            ratio: 0.0,
            gpu_avg: 0,
            gpu_max: 0,
            sampled: false,
            status,
        }
    }
}

fn csv_esc(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// How much of each source to encode per benchmark row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BenchMode {
    #[default]
    Sampled,
    Full,
}

/// Run the capability-gated matrix on one source file. Outputs go to
/// `out_dir`. `dry_run` prints commands without executing. Successful
/// rows feed the estimate calibration afterwards.
#[allow(clippy::too_many_arguments)]
pub fn run_on_file(
    m: &MediaFile,
    out_dir: &Path,
    cq: u32,
    scale: ScalePolicy,
    keep_subs: bool,
    mode: BenchMode,
    dry_run: bool,
    cancel: &Arc<AtomicBool>,
    on_step: &dyn Fn(&str),
) -> Vec<BenchRow> {
    const SAMPLE_SECONDS: f64 = 10.0;
    let caps = crate::hw::caps();
    let matrix = matrix(cq, caps);
    let fail = |reason: &str| {
        on_step(reason);
        matrix
            .iter()
            .map(|item| BenchRow::fail(&item.tag, m, reason.into()))
            .collect()
    };
    let scratch = if dry_run {
        None
    } else {
        match std::fs::create_dir_all(out_dir).and_then(|_| {
            tempfile::Builder::new()
                .prefix("bench-")
                .tempdir_in(out_dir)
        }) {
            Ok(dir) => Some(dir),
            Err(e) => return fail(&format!("cannot create benchmark work folder: {e}")),
        }
    };
    let sampled = mode == BenchMode::Sampled && m.duration_s > SAMPLE_SECONDS;
    let windows = crate::target::sample_plan(m.duration_s, 3, SAMPLE_SECONDS);
    let mut samples = Vec::new();
    if mode == BenchMode::Sampled && windows.is_empty() {
        return fail("source duration is unknown; select a full-file benchmark");
    }
    if sampled {
        on_step(&format!(
            "benchmark samples: {} × {SAMPLE_SECONDS:.0}s per encoder",
            windows.len()
        ));
        if let Some(dir) = &scratch {
            match crate::target::cut_samples(
                m,
                &windows,
                dir.path(),
                false,
                keep_subs,
                cancel,
                on_step,
            ) {
                Ok(cuts) => samples = cuts,
                Err(_) if cancel.load(std::sync::atomic::Ordering::Relaxed) => return Vec::new(),
                Err(e) => return fail(&format!("benchmark samples: {e}")),
            }
        }
    }
    let inputs = if sampled && !dry_run {
        &samples
    } else {
        std::slice::from_ref(m)
    };
    let sample_bytes = inputs.iter().map(|input| input.bytes).sum::<u64>();
    let sample_seconds = inputs.iter().map(|input| input.duration_s).sum::<f64>();
    let be = FfmpegBackend;
    let mut rows = vec![];
    let mut measured: Vec<(EstParams, f64)> = vec![];
    for item in matrix {
        // A cancel stops the matrix between rows; rows already measured
        // stay in the table (and still calibrate). The in-flight encode
        // is killed by run_with_progress, which shares the flag.
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            on_step("benchmark: cancelled");
            break;
        }
        let out = scratch
            .as_ref()
            .map_or(out_dir, |dir| dir.path())
            .join("output.mkv");
        let est_params = || EstParams {
            preserve_quality: false,
            backend: item.backend,
            preset: item.preset,
            cq: item.cq,
            scale,
            opus_bps: Some(crate::pipeline::DEFAULT_OPUS_BPS),
            all_audio: false,
            image_cq: 28,
            image_scale: ScalePolicy::Preserve,
            image_preserve_format: false,
            film_grain: false,
        };
        if dry_run {
            let levels = crate::pipeline::select_levels_for_media(item.backend, caps, m);
            let level = levels.first().copied().unwrap_or(Level::CpuX264);
            let plan = crate::pipeline::plan_streams(
                m,
                keep_subs,
                Some(crate::pipeline::DEFAULT_OPUS_BPS),
                false,
            );
            let args = crate::ffmpeg::build_args(
                m,
                level,
                item.preset,
                item.cq,
                scale,
                keep_subs,
                &out,
                &plan,
                &[],
                caps,
                0,
            );
            on_step(&format!(
                "[dry-run {}] {}",
                item.tag,
                crate::ffmpeg::command_line(&args)
            ));
            rows.push(BenchRow::fail(&item.tag, m, "dry-run".into()));
            continue;
        }
        on_step(&format!("benchmark {} …", item.tag));
        let results: Result<Vec<_>, _> = inputs
            .iter()
            .map(|input| {
                let result = be.encode(
                    input,
                    &out,
                    item.backend,
                    item.preset,
                    item.cq,
                    scale,
                    keep_subs,
                    &[],
                    Some(crate::pipeline::DEFAULT_OPUS_BPS),
                    false,
                    // Compare encoders with SVT film grain disabled.
                    0,
                    &|_| {},
                    cancel,
                );
                let _ = std::fs::remove_file(&out);
                result
            })
            .collect();
        match results {
            Ok(results) => {
                let first = &results[0];
                if results.iter().any(|r| r.encoder != first.encoder) {
                    on_step(&format!(
                        "benchmark {} used different encoders across samples",
                        item.tag
                    ));
                    rows.push(BenchRow::fail(
                        &item.tag,
                        m,
                        "FAIL: samples used different encoders".into(),
                    ));
                    continue;
                }
                let bytes: u64 = results.iter().map(|r| r.output_bytes).sum();
                let seconds: f64 = results.iter().map(|r| r.elapsed_s).sum();
                let ratio = bytes as f64 / sample_bytes.max(1) as f64;
                let estimated_bytes = if sampled {
                    (m.bytes as f64 * ratio).round() as i64
                } else {
                    bytes as i64
                };
                let elapsed_s = if sampled {
                    seconds * m.duration_s / sample_seconds
                } else {
                    seconds
                };
                let gpu_avg = results
                    .iter()
                    .map(|r| f64::from(r.gpu_avg) * r.elapsed_s)
                    .sum::<f64>()
                    / seconds;
                let measurement = if sampled {
                    "estimated from samples"
                } else {
                    "full file"
                };
                measured.push((est_params(), ratio));
                rows.push(BenchRow {
                    tag: item.tag,
                    source: m.path.display().to_string(),
                    src_bytes: m.bytes,
                    src_dur: m.duration_s,
                    src_res: m.res_label(),
                    src_vcodec: m.vcodec.clone(),
                    encoder: first.encoder.clone(),
                    preset: first.preset.clone(),
                    quality: first.quality.clone(),
                    out_bytes: estimated_bytes,
                    elapsed_s,
                    avg_fps: inputs.iter().map(MediaFile::total_frames).sum::<f64>() / seconds,
                    realtime: sample_seconds.max(0.01) / seconds,
                    ratio,
                    gpu_avg: gpu_avg.round() as u32,
                    gpu_max: results.iter().map(|r| r.gpu_max).max().unwrap_or_default(),
                    sampled,
                    status: format!(
                        "ok ({measurement}) {} hwdec={} audio={}",
                        first.level,
                        results.iter().all(|r| r.hw_decode),
                        first.audio_mode
                    ),
                });
            }
            Err(_) if cancel.load(std::sync::atomic::Ordering::Relaxed) => break,
            Err(e) => {
                on_step(&format!("benchmark {} failed: {e}", item.tag));
                rows.push(BenchRow::fail(&item.tag, m, format!("FAIL: {e}")));
            }
        }
    }
    if !dry_run && !measured.is_empty() {
        let name = m
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("source");
        let cal = crate::calib::from_measurements(m, &measured, name);
        let touched: Vec<String> = cal.factors.keys().cloned().collect();
        crate::calib::apply(cal);
        if !touched.is_empty() {
            on_step(&format!(
                "calibrated estimates for: {} (persisted for future runs)",
                touched.join(", ")
            ));
        }
    }
    rows
}

pub fn write_csv(path: &Path, rows: &[BenchRow]) -> std::io::Result<()> {
    let mut s = String::from(BenchRow::csv_header());
    s.push('\n');
    for r in rows {
        s.push_str(&r.csv_line());
        s.push('\n');
    }
    std::fs::write(path, s)
}

/// Pick a sensible NVENC default from benchmark rows (smallest file that is
/// still ≥80% of the fastest preset's speed — favours quality per FPS).
/// Returns the winning tag, if any NVENC row succeeded.
pub fn recommend(rows: &[BenchRow]) -> Option<String> {
    let nv: Vec<&BenchRow> = rows
        .iter()
        .filter(|r| r.out_bytes > 0 && r.tag.contains("nvenc"))
        .collect();
    if nv.is_empty() {
        return None;
    }
    let fastest = nv.iter().map(|r| r.avg_fps).fold(0.0f64, f64::max);
    let floor = fastest * 0.8;
    let mut cands: Vec<&BenchRow> = nv.iter().filter(|r| r.avg_fps >= floor).copied().collect();
    if cands.is_empty() {
        cands = nv.clone();
    }
    cands.sort_by(|a, b| a.out_bytes.cmp(&b.out_bytes));
    cands.first().map(|r| {
        format!(
            "{} ({} → {}{}, {:.1}% of source, {:.0} fps, {:.2}x realtime)",
            r.tag,
            human_bytes(r.src_bytes),
            if r.sampled { "~" } else { "" },
            human_bytes(r.out_bytes as u64),
            r.ratio * 100.0,
            r.avg_fps,
            r.realtime
        )
    })
}

/// Collect candidate media files for CLI benchmark (file or recursive
/// dir). Video-only: still images have their own pipeline and the
/// x264/NVENC matrix says nothing about them, so an explicitly passed
/// image is dropped just like one found in a directory walk.
pub fn collect_inputs(arg: &Path) -> Vec<PathBuf> {
    if arg.is_file() {
        return match arg.extension().and_then(|s| s.to_str()) {
            Some(e) if crate::media::MEDIA_EXTS.contains(&e.to_lowercase().as_str()) => {
                vec![arg.to_path_buf()]
            }
            _ => vec![],
        };
    }
    let mut hits = vec![];
    for e in walkdir::WalkDir::new(arg)
        .into_iter()
        .filter_entry(crate::ffmpeg::scan_entry)
        .filter_map(|e| e.ok())
    {
        if !e.file_type().is_file() {
            continue;
        }
        if let Some(ext) = e.path().extension().and_then(|s| s.to_str()) {
            if crate::media::MEDIA_EXTS.contains(&ext.to_lowercase().as_str()) {
                hits.push(e.path().to_path_buf());
            }
        }
    }
    hits.sort();
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(hevc_nvenc: bool, av1_nvenc: bool, svt: bool) -> crate::hw::HwCaps {
        crate::hw::HwCaps {
            cuda_hwaccel: hevc_nvenc,
            hevc_nvenc,
            h264_nvenc: hevc_nvenc,
            av1_nvenc_listed: av1_nvenc,
            av1_nvenc_usable: av1_nvenc,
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
            svt_av1: svt,
            cuvid_decoders: vec![],
            gpu_label: "test".into(),
            hwaccels: vec![],
        }
    }

    #[test]
    fn matrix_follows_capabilities() {
        // CPU-only machine: just the x264 baseline, nothing to wait through.
        let cpu = matrix(28, &caps(false, false, false));
        assert_eq!(cpu.len(), 1);
        assert!(cpu[0].tag.starts_with("A:x264"));
        // RTX 40 box: baseline + 4 NVENC presets + AV1 NVENC + SVT.
        let rtx40 = matrix(28, &caps(true, true, true));
        let tags: Vec<&str> = rtx40.iter().map(|i| i.tag.as_str()).collect();
        assert_eq!(
            tags,
            vec![
                "A:x264-crf28",
                "B:nvenc-p3",
                "C:nvenc-p4",
                "D:nvenc-p5",
                "E:nvenc-p6",
                "F:av1-nvenc-p5",
                "G:svt-av1-p8",
            ]
        );
        // RTX 30 (trial failed): AV1 NVENC absent, SVT still there.
        let rtx30 = matrix(28, &caps(true, false, true));
        assert!(!rtx30.iter().any(|i| i.tag.contains("av1-nvenc")));
        assert!(rtx30.iter().any(|i| i.tag.contains("svt-av1")));
    }

    #[test]
    fn collect_inputs_is_video_only() {
        let d = std::env::temp_dir().join(format!(
            "shrinkr-bench-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|t| t.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&d).unwrap();
        for name in ["a.mkv", "b.jpg", "c.mp4", "d.png", "e.webp"] {
            std::fs::write(d.join(name), b"x").unwrap();
        }
        // The dir walk picks videos only.
        let hits = collect_inputs(&d);
        let names: Vec<String> = hits
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a.mkv", "c.mp4"]);
        // An explicitly passed image is dropped, not benchmarked through
        // the video ladder.
        assert!(collect_inputs(&d.join("b.jpg")).is_empty());
        assert!(collect_inputs(&d.join("d.png")).is_empty());
        // An explicitly passed video still lands.
        assert_eq!(collect_inputs(&d.join("a.mkv")).len(), 1);
        std::fs::remove_dir_all(&d).ok();
    }
}
