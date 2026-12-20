//! Encoding backend abstraction + FFmpeg implementation.
//!
//! ```text
//! Rust
//! â”œâ”€â”€ media analysis   (media.rs)
//! â”œâ”€â”€ pipeline select  (pipeline.rs)
//! â”œâ”€â”€ FFmpeg backend   (this file: FfmpegBackend)
//! â””â”€â”€ future direct NVENC/NVDEC backend (implements EncodeBackend)
//! ```
//!
//! Today only [`FfmpegBackend`] exists. A future Video Codec SDK backend
//! just implements [`EncodeBackend`] and plugs into `run_with_fallback`.

use crate::hw::HwCaps;
use crate::media::MediaFile;
use crate::pipeline::{
    effective_scale_target, Level, NvencPreset, ScalePolicy, StreamPlan, VideoBackend,
};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Progress events forwarded to the UI thread.
#[derive(Clone, Debug)]
pub struct Progress {
    pub frac: f64,
    pub fps: f64,
}

/// Final per-file metrics (also the benchmark row payload).
#[derive(Clone, Debug, Default)]
pub struct EncodeResult {
    pub encoder: String,
    pub preset: String,
    pub quality: String,
    pub level: String,
    pub hw_decode: bool,
    pub scaled_to: Option<(u32, u32)>,
    pub audio_mode: String,
    /// Audio ordinals proven to have used stream copy. Extra output flags
    /// can override the plan, so their presence leaves this list empty.
    pub copied_audio: Vec<usize>,
    pub output_bytes: u64,
    pub elapsed_s: f64,
    pub avg_fps: f64,
    pub realtime: f64,
    pub gpu_avg: u32,
    pub gpu_max: u32,
    pub ratio: f64,
    /// extra stages note (ffmpeg handles demuxâ†’mux internally; wall time
    /// is reported and `-benchmark` stderr tail is kept for drill-down).
    pub ffmpeg_bench_tail: String,
}

/// Minimal backend trait so a future direct-NVENC implementation can slot in.
pub trait EncodeBackend {
    #[allow(clippy::too_many_arguments)]
    fn encode(
        &self,
        media: &MediaFile,
        out_path: &Path,
        backend: VideoBackend,
        preset: NvencPreset,
        cq: u32,
        scale: ScalePolicy,
        keep_subs: bool,
        extra_args: &[String],
        opus_bps: Option<u32>,
        all_audio: bool,
        // SVT-AV1 film-grain denoise/synthesis strength (0 = off,
        // 1–50 = SVT's level). The caller decides it per source.
        grain_strength: u8,
        progress: &dyn Fn(Progress),
        cancel: &Arc<AtomicBool>,
    ) -> Result<EncodeResult, String>;
}

pub struct FfmpegBackend;

impl EncodeBackend for FfmpegBackend {
    #[allow(clippy::too_many_arguments)]
    fn encode(
        &self,
        media: &MediaFile,
        out_path: &Path,
        backend: VideoBackend,
        preset: NvencPreset,
        cq: u32,
        scale: ScalePolicy,
        keep_subs: bool,
        extra_args: &[String],
        opus_bps: Option<u32>,
        all_audio: bool,
        grain_strength: u8,
        progress: &dyn Fn(Progress),
        cancel: &Arc<AtomicBool>,
    ) -> Result<EncodeResult, String> {
        run_with_fallback(
            media,
            out_path,
            backend,
            preset,
            cq,
            scale,
            keep_subs,
            extra_args,
            opus_bps,
            all_audio,
            grain_strength,
            progress,
            cancel,
            crate::hw::caps(),
        )
    }
}

// â”€â”€ Extra user flags â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
///
/// The advanced free-text field is appended as output options (after all
/// built-ins, before the output path), so it can tune (`-tune grain`,
/// `-x265-params â€¦`) and even override (`-crf 32`) the pipeline's own
/// quality flags â€” ffmpeg lets the last occurrence win.
///
/// Structural flags that would break the app's bookkeeping (inputs,
/// stream maps, seeking, progress reporting, the output itself) are
/// rejected by [`parse_extra_args`]. Size/time estimates intentionally
/// ignore extra flags: they describe a different encode than modeled.
///
/// Flags the advanced field may never carry (exact match, `-flag=value`
/// form included). Everything else passes through to ffmpeg verbatim.
pub const BLOCKED_EXTRA_FLAGS: &[&str] = &[
    "-i",
    "-map",
    "-map_metadata",
    "-map_chapters",
    "-ss",
    "-sseof",
    "-t",
    "-to",
    "-frames",
    "-f",
    "-y",
    "-n",
    "-progress",
    "-nostats",
    "-stats",
    "-hide_banner",
    "-benchmark",
    "-hwaccel",
    "-hwaccel_output_format",
    "-extra_hw_frames",
    "-c:s",
    "-dn",
    "-attach",
    "-dump_attachment",
];

/// Split free text the way a shell would: whitespace-separated, with
/// `"double"`, `'single'` quotes and `\` escapes. Returns the arg list.
pub fn split_extra_args(s: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut in_token = false;
    for c in s.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            in_token = true;
            continue;
        }
        match (quote, c) {
            (_, '\\') if quote != Some('\'') => escaped = true,
            (None, '"') | (None, '\'') => {
                quote = Some(c);
                in_token = true;
            }
            (Some(q), c) if c == q => quote = None,
            (None, c) if c.is_whitespace() => {
                if in_token {
                    out.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            _ => {
                cur.push(c);
                in_token = true;
            }
        }
    }
    if escaped {
        // Trailing backslash: keep it literally rather than dropping input.
        cur.push('\\');
        in_token = true;
    }
    if in_token {
        out.push(cur);
    }
    out
}

/// Split + validate the advanced free-text field. `Ok(vec![])` for blank
/// input (no-op). Unterminated quotes are tolerated (rest of line is one
/// token) â€” strictness belongs on dangerous flags, not on typing.
pub fn parse_extra_args(s: &str) -> Result<Vec<String>, String> {
    let args = split_extra_args(s);
    for a in &args {
        let base = a.split('=').next().unwrap_or(a);
        if BLOCKED_EXTRA_FLAGS.contains(&base) {
            return Err(format!(
                "{a} is managed by the app â€” pick another flag (see hint under the field)"
            ));
        }
    }
    Ok(args)
}

// â”€â”€ Command builder â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

/// Exact FFmpeg arguments for one attempt level.
///
/// Zero-copy GPU path (Level::HwHevc / HwH264 / HwAv1):
/// `-hwaccel cuda -hwaccel_output_format cuda` keeps NVDEC output resident;
/// `scale_cuda` (when resizing) and the NVENC encoder then consume GPU frames
/// with no GPU→CPU→GPU round-trip. Encode levels that consume
/// system-memory frames (CPU encoders and the VT/QSV/AMF families, which
/// upload internally) get `-hwaccel auto` instead: any listed hardware
/// decoder feeds them, frames still land in RAM, and ffmpeg silently falls
/// back to software decode for codecs/formats no hwaccel takes — identical
/// pixels, better wall time.
#[allow(clippy::too_many_arguments)]
pub fn build_args(
    media: &MediaFile,
    level: Level,
    preset: NvencPreset,
    cq: u32,
    scale: ScalePolicy,
    _keep_subs: bool,
    out_path: &Path,
    plan: &StreamPlan,
    extra_args: &[String],
    caps: &HwCaps,
    grain_strength: u8,
) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-y".into(),
        "-abort_on".into(),
        "empty_output".into(),
        "-hide_banner".into(),
        "-nostats".into(),
        "-progress".into(),
        "pipe:1".into(),
    ];

    // 1) Decode flags (input options, before -i)
    if level.uses_hw_decode() {
        a.push("-hwaccel".into());
        a.push("cuda".into());
        a.push("-hwaccel_output_format".into());
        a.push("cuda".into());
        a.push("-extra_hw_frames".into());
        a.push("3".into());
    } else if level != Level::CopyVideo && caps.any_hw_decode() {
        // Decode assist for CPU-frame encoders: no output format, so frames
        // come back to system RAM exactly as a software decode would.
        a.push("-hwaccel".into());
        a.push("auto".into());
    }

    a.push("-i".into());
    a.push(media.path.to_string_lossy().into_owned());

    // 2) GPU-side vs CPU-side scaling (effective target includes the
    //    mandatory even-dimensions fix for odd sources). Copy-video skips
    //    scaling entirely: any filter would force a re-encode.
    let target = if level == Level::CopyVideo {
        None
    } else {
        effective_scale_target(media, scale)
    };
    match (target, level.uses_hw_decode()) {
        (Some((w, h)), true) => {
            a.push("-vf".into());
            a.push(format!("scale_cuda={w}:{h}"));
        }
        (Some((w, h)), false) => {
            a.push("-vf".into());
            a.push(format!("scale={w}:{h}"));
        }
        (None, _) => {}
    }

    // 3) Stream selection: primary video + primary audio (+ all audio
    //    with `all_audio`) + subs?. Secondary video, attachments and
    //    metadata are dropped.
    a.push("-map".into());
    a.push("0:v:0".into());
    if plan.has_audio {
        a.push("-map".into());
        a.push(if plan.all_audio {
            "0:a".into()
        } else {
            "0:a:0".into()
        });
    }
    if plan.copy_subs {
        a.push("-map".into());
        a.push("0:s?".into());
        a.push("-c:s".into());
        a.push("copy".into());
    }
    a.push("-map_metadata".into());
    a.push("-1".into());
    a.push("-dn".into()); // drop data/attachments

    // 4) Video encoder
    match level {
        Level::HwHevc | Level::CpuDecodeHevcNvenc => {
            a.push("-c:v".into());
            a.push("hevc_nvenc".into());
            a.push("-preset".into());
            a.push(preset.as_str().into());
            a.push("-tune".into());
            a.push("hq".into());
            a.push("-rc".into());
            a.push("vbr".into());
            a.push("-cq".into());
            a.push(format!("{cq}"));
            a.push("-b:v".into());
            a.push("0".into());
            // Quality-per-bit: lookahead + spatial/temporal AQ buy ~5-15%
            // smaller files at the same CQ for ~5% speed. Flags exist since
            // ~2017 drivers; the fallback chain catches any failure anyway.
            a.push("-rc-lookahead".into());
            a.push("32".into());
            a.push("-spatial-aq".into());
            a.push("1".into());
            a.push("-temporal-aq".into());
            a.push("1".into());
            // B-frames as references (Turing+): a few % smaller at the same
            // CQ. Trial-gated at startup — Pascal hard-errors on the flag.
            if caps.nvenc_b_ref_mode {
                a.push("-b_ref_mode".into());
                a.push("middle".into());
            }
            a.push("-profile:v".into());
            a.push(
                if media.bit_depth >= 10 {
                    "main10"
                } else {
                    "main"
                }
                .into(),
            );
        }
        Level::HwH264 | Level::CpuDecodeH264Nvenc => {
            a.push("-c:v".into());
            a.push("h264_nvenc".into());
            a.push("-preset".into());
            a.push(preset.as_str().into());
            a.push("-tune".into());
            a.push("hq".into());
            a.push("-rc".into());
            a.push("vbr".into());
            a.push("-cq".into());
            a.push(format!("{cq}"));
            a.push("-b:v".into());
            a.push("0".into());
            a.push("-rc-lookahead".into());
            a.push("32".into());
            a.push("-spatial-aq".into());
            a.push("1".into());
            a.push("-temporal-aq".into());
            a.push("1".into());
            a.push("-profile:v".into());
            a.push("high".into());
        }
        Level::HwAv1 | Level::CpuDecodeAv1Nvenc => {
            // AV1 NVENC (Ada+): same speed class as HEVC NVENC, ~25% better
            // compression. `middle` B-refs are safe here — the encoder only
            // exists on generations that support them, and the startup trial
            // encodes with this exact flag set.
            a.push("-c:v".into());
            a.push("av1_nvenc".into());
            a.push("-preset".into());
            a.push(preset.as_str().into());
            a.push("-tune".into());
            a.push("hq".into());
            a.push("-rc".into());
            a.push("vbr".into());
            a.push("-cq".into());
            a.push(format!("{cq}"));
            a.push("-b:v".into());
            a.push("0".into());
            a.push("-rc-lookahead".into());
            a.push("32".into());
            a.push("-spatial-aq".into());
            a.push("1".into());
            a.push("-temporal-aq".into());
            a.push("1".into());
            a.push("-b_ref_mode".into());
            a.push("middle".into());
            a.push("-profile:v".into());
            a.push("main".into());
        }
        Level::VtHevc | Level::VtH264 => {
            // Apple VideoToolbox. Constant-quality via -q:v (QSCALE → the
            // session's Quality property); ffmpeg enables that mode on
            // ARM64 macOS only, which is exactly the release target.
            // Encoder choice (HEVC vs H.264) mirrors the codec family.
            a.push("-c:v".into());
            a.push(
                if level == Level::VtHevc {
                    "hevc_videotoolbox"
                } else {
                    "h264_videotoolbox"
                }
                .into(),
            );
            a.push("-q:v".into());
            a.push(format!("{}", vt_quality_for(cq)));
            a.push("-allow_sw".into());
            a.push("1".into());
        }
        Level::QsvHevc | Level::QsvH264 | Level::QsvAv1 => {
            // Intel Quick Sync: ICQ (intelligent constant quality) via
            // -global_quality; look-ahead is valid on the H.264/HEVC
            // encoders. AV1 (Arc) takes the same ICQ value without LA.
            a.push("-c:v".into());
            a.push(
                match level {
                    Level::QsvAv1 => "av1_qsv",
                    Level::QsvHevc => "hevc_qsv",
                    _ => "h264_qsv",
                }
                .into(),
            );
            a.push("-global_quality".into());
            a.push(format!("{cq}"));
            a.push("-preset".into());
            a.push(preset.qsv().into());
            if level != Level::QsvAv1 {
                a.push("-look_ahead".into());
                a.push("1".into());
            }
        }
        Level::AmfHevc | Level::AmfH264 | Level::AmfAv1 => {
            // AMD AMF: constant-QP with per-frame-type QPs; -vbaq (variance
            // based AQ) spends bits where they show. The AV1 CQP path is
            // trial-gated at startup, so unusable combos never run.
            a.push("-c:v".into());
            a.push(
                match level {
                    Level::AmfAv1 => "av1_amf",
                    Level::AmfHevc => "hevc_amf",
                    _ => "h264_amf",
                }
                .into(),
            );
            a.push("-quality".into());
            a.push(preset.amf().into());
            a.push("-rc".into());
            a.push("cqp".into());
            a.push("-qp_i".into());
            a.push(format!("{}", (cq as i32 - 2).max(0)));
            a.push("-qp_p".into());
            a.push(format!("{cq}"));
            if level != Level::AmfAv1 {
                a.push("-vbaq".into());
                a.push("1".into());
            }
        }
        Level::CpuX264 => {
            a.push("-c:v".into());
            a.push("libx264".into());
            a.push("-crf".into());
            a.push(format!("{cq}"));
            a.push("-preset".into());
            a.push("medium".into());
        }
        Level::CpuX265 => {
            // Max-compression path: slow preset squeezes ~15-25% smaller
            // than medium at the same CRF. Slow on purpose — pair with
            // overnight/parallel-1 runs.
            a.push("-c:v".into());
            a.push("libx265".into());
            a.push("-crf".into());
            a.push(format!("{cq}"));
            a.push("-preset".into());
            a.push("slow".into());
        }
        Level::CpuAv1 => {
            // SVT-AV1 software encode (the Ryzen path on RTX 30 boxes —
            // Ampere has no AV1 NVENC). The shared P knob maps to SVT's
            // preset scale (P5 = 8, the sweet spot; each step trades
            // speed for size; P7–P9 reach presets 6–4). The shared CQ
            // slider maps to SVT's stricter CRF scale with a +12 offset
            // (CQ 28 ≈ CRF 40, CQ 32 = CRF 44), so the same slider number
            // describes a comparable quality and size across encoders.
            // Always encode 10-bit: the extra precision costs almost
            // nothing, avoids banding in gradients, and lets the search
            // spend fewer bits for the same SSIM.
            // Grainy sources get film-grain synthesis: denoise, encode
            // the clean picture, regenerate statistically-similar grain
            // at decode time. The caller measures the source and picks
            // the strength; 0 means the analysis found no grain (or the
            // strength test rejected it).
            a.push("-c:v".into());
            a.push("libsvtav1".into());
            a.push("-crf".into());
            a.push(format!("{}", crate::pipeline::svt_crf(cq)));
            a.push("-preset".into());
            a.push(format!("{}", preset.svt()));
            if grain_strength > 0 {
                a.push("-svtav1-params".into());
                a.push(format!(
                    "film-grain={}:film-grain-denoise=1",
                    grain_strength.min(50)
                ));
            }
            a.push("-pix_fmt".into());
            a.push("yuv420p10le".into());
        }
        Level::CopyVideo => {
            // Audio-only pass: video bytes untouched. No encoder flags at
            // all — any of them would force (or break) an encode.
            a.push("-c:v".into());
            a.push("copy".into());
        }
    }

    // 4b) HDR color passthrough. `-map_metadata -1` below strips container
    //     metadata and NVENC/x264 default to BT.709 tags, so HDR10/HLG
    //     sources would come out washed out. Re-assert the probed tags
    //     (ffprobe tokens match encoder option values 1:1); SDR tags that
    //     already equal the encoder defaults are harmless to repeat.
    //     Skipped for stream-copy (no encode reads them).
    if level != Level::CopyVideo && media.is_hdr() {
        push_color_tag(&mut a, "-colorspace:v", &media.color_space);
        push_color_tag(&mut a, "-color_primaries:v", &media.color_primaries);
        push_color_tag(&mut a, "-color_trc:v", &media.color_transfer);
        push_color_tag(&mut a, "-color_range:v", &media.color_range);
    }

    // 5) Audio: stream-copy when Off or the source is already at/below
    //    target (re-encoding could only grow it); otherwise Opus at the
    //    chosen bitrate, or AAC for layouts Opus rejects. Channels kept.
    //    Decisions recomputed per track (force_aac-aware) so the AAC retry
    //    below can't go stale; with `all_audio` every track gets its own
    //    `-c:a:N`/`-b:a:N` pair.
    if plan.has_audio {
        if plan.all_audio {
            for (i, t) in media.audio.iter().enumerate() {
                let codec = crate::pipeline::audio_track_codec(
                    t,
                    plan.opus_bps,
                    plan.force_aac,
                    plan.force_audio,
                );
                push_audio_codec(&mut a, Some(i), &codec);
            }
            // NOTE: no `-ac 2` â€” channel count is preserved.
        } else if plan.audio_copy_eligible && !plan.force_aac {
            a.push("-c:a".into());
            a.push("copy".into());
        } else if let Some(t) = media.primary_audio() {
            let codec = crate::pipeline::audio_track_codec(
                t,
                plan.opus_bps,
                plan.force_aac,
                plan.force_audio,
            );
            push_audio_codec(&mut a, None, &codec);
            // NOTE: no `-ac 2` â€” channel count is preserved.
        }
    }

    // 6) Advanced free-text flags, verbatim, after all built-ins (so they
    //    can tune and override) and before the output path. Already
    //    split + blocklist-checked by `parse_extra_args` at the UI/CLI.
    //    Skipped for stream-copy: video flags are meaningless there and
    //    several (`-crf`, `-preset`, `-tune`) hard-fail the remux.
    if level != Level::CopyVideo {
        a.extend(extra_args.iter().cloned());
    } else if !extra_args.is_empty() {
        log::debug_log("copy-video: extra flags ignored (nothing to encode)");
    }

    a.push(out_path.to_string_lossy().into_owned());
    a
}

/// Push one `-colorspace:v`-style color tag unless the probed value is
/// missing/unknown (an empty push would override the encoder default
/// with garbage).
fn push_color_tag(args: &mut Vec<String>, flag: &str, value: &str) {
    let v = value.trim().to_lowercase();
    if v.is_empty() || v == "unknown" || v == "unspecified" {
        return;
    }
    args.push(flag.into());
    args.push(v);
}

/// VideoToolbox quality for a CQ-slider position. Apple's `-q:v` scale is
/// inverted (higher = better, 1–100): CQ 18 lands at the encoder's top
/// end, each CQ step down drops ~2 quality points.
fn vt_quality_for(cq: u32) -> u32 {
    100u32
        .saturating_sub(cq.saturating_sub(18) * 2)
        .clamp(50, 100)
}

/// Push one audio output's codec options: `-c:a copy`, or a re-encode
/// pair. `idx=None` addresses the single mapped track (`-c:a`/`-b:a`);
/// `Some(i)` addresses track i (`-c:a:i`/`-b:a:i`) for multi-track maps.
fn push_audio_codec(
    args: &mut Vec<String>,
    idx: Option<usize>,
    codec: &crate::pipeline::AudioCodec,
) {
    use crate::pipeline::AudioCodec;
    let (cflag, bflag) = match idx {
        Some(i) => (format!("-c:a:{i}"), format!("-b:a:{i}")),
        None => ("-c:a".into(), "-b:a".into()),
    };
    match codec {
        AudioCodec::Copy => {
            args.push(cflag);
            args.push("copy".into());
        }
        AudioCodec::Opus(bps) => {
            args.push(cflag);
            args.push("libopus".into());
            args.push(bflag);
            args.push(format!("{}k", bps / 1000));
        }
        AudioCodec::Aac(bps) => {
            args.push(cflag);
            args.push("aac".into());
            args.push(bflag);
            args.push(format!("{}k", bps / 1000));
        }
    }
}

/// Human-readable command for logs / `--dry-run`.
pub fn command_line(args: &[String]) -> String {
    let mut s = String::from("ffmpeg");
    for a in args {
        if a.contains(' ') || a.contains('(') {
            s.push_str(&format!(" \"{a}\""));
        } else {
            s.push_str(&format!(" {a}"));
        }
    }
    s
}

// â”€â”€ Runner with fallback â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

/// Make sure the folder an encode writes into exists **and accepts writes**.
///
/// Callers create the batch work folder (`%TEMP%\shrinkr`, â€¦) once, but
/// nothing guarantees it survives until the next file: Windows disk
/// cleanup, Storage Sense, security/"booster" tools and users all wipe
/// `%TEMP%` while an app is running. When that happens ffmpeg fails with
/// `<out> Error opening output â€¦: No such file or directory` â€” which reads
/// like a codec failure and burns the whole fallback ladder on one cause.
/// Recreating the folder before every attempt costs one stat when it is
/// already there and self-heals the wiped case.
///
/// Existence alone is not enough: a folder created by another token â€”
/// an elevated run, another user, or the restricted token of a sandbox â€”
/// exists but denies writes inside it, and ffmpeg would only report that
/// later as a generic output error. A zero-byte probe proves it now.
pub fn ensure_output_dir(out_path: &Path) -> Result<(), String> {
    let Some(dir) = out_path.parent() else {
        return Ok(()); // bare filename: the process CWD owns it
    };
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("cannot create output folder {}: {e}", dir.display()))?;
    let probe = dir.join(probe_name());
    match std::fs::write(&probe, b"") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => Err(format!(
            "output folder {} is not writable: {e}",
            dir.display()
        )),
    }
}

/// Unique, self-cleaning probe filename (parallel workers must not collide).
fn probe_name() -> String {
    use std::sync::atomic::AtomicU64;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!(
        ".shrinkr-write-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// True when this process can create files inside `dir`.
pub fn writable_dir(dir: &Path) -> bool {
    ensure_output_dir(&dir.join("probe")).is_ok()
}

/// Staging roots to try, best first: the process temp folder, then app
/// data (which a sandboxed session may still own even when `%TEMP%` is
/// off-limits).
fn work_candidates() -> Vec<PathBuf> {
    let mut v = vec![std::env::temp_dir().join("shrinkr")];
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        v.push(PathBuf::from(local).join("shrinkr").join("work"));
    }
    #[cfg(not(windows))]
    {
        if let Some(cache) = std::env::var_os("XDG_CACHE_HOME") {
            v.push(PathBuf::from(cache).join("shrinkr"));
        } else if let Some(home) = std::env::var_os("HOME") {
            v.push(PathBuf::from(home).join(".cache").join("shrinkr"));
        }
    }
    v
}

/// First staging root this process can actually write to. A missing or
/// locked `%TEMP%` must not sink a whole batch, and "cannot create â€¦" on
/// its own reads like a Shrinkr bug â€” the error names every candidate and
/// the usual cause.
pub fn work_root() -> Result<PathBuf, String> {
    let mut rejected = vec![];
    for dir in work_candidates() {
        if writable_dir(&dir) {
            return Ok(dir);
        }
        rejected.push(dir);
    }
    let tried = rejected
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "no writable work folder â€” tried {tried}. Every encode would fail before it started. \
         Two known causes: Shrinkr is running in a sandboxed/restricted session (an agent or IDE \
         sandbox, a \"run as\" wrapper), or the exe itself carries a Low integrity label â€” \
         `icacls shrinkr.exe` shows it, and a low-integrity process may only write to \
         low-integrity folders. Fix: start shrinkr.exe normally from Explorer or a plain terminal; \
         if the label is Low, reset the folder tree with \
         `icacls <folder> /setintegritylevel (OI)(CI)M /T`."
    ))
}

/// Own all artifacts of one output attempt (including alternate extensions).
/// Placement is beside the source, so staging there usually allows a rename.
pub fn stage_output(source: &Path) -> Result<tempfile::TempDir, String> {
    let parent = source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = tempfile::Builder::new();
    builder.prefix(STAGING_PREFIX);
    builder
        .tempdir_in(parent)
        .or_else(|_| {
            let root = work_root().map_err(std::io::Error::other)?;
            builder.tempdir_in(root)
        })
        .map_err(|e| format!("cannot stage output for {}: {e}", source.display()))
}

const STAGING_PREFIX: &str = ".shrinkr-stage-";

/// Keep in-flight outputs out of recursive library scans.
pub fn scan_entry(entry: &walkdir::DirEntry) -> bool {
    entry.depth() == 0
        || !entry.file_type().is_dir()
        || !entry
            .file_name()
            .to_string_lossy()
            .starts_with(STAGING_PREFIX)
}

/// Startup sweep for stale staging files. Encode and convert runs stage
/// fallback outputs under these roots. Remove artifacts older than a day
/// and leave benchmark/solver workspaces for their own cleanup.
pub fn sweep_stale_work_roots() {
    let stale = |meta: &std::fs::Metadata| {
        meta.modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age.as_secs() > 24 * 60 * 60)
    };
    let mut roots = vec![std::env::temp_dir().join("shrinkr-convert")];
    roots.extend(work_candidates());
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !stale(&meta) {
                continue;
            }
            if meta.is_file() {
                let _ = std::fs::remove_file(entry.path());
            } else {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let old_staging = name.starts_with(STAGING_PREFIX)
                    && walkdir::WalkDir::new(entry.path())
                        .into_iter()
                        .all(|e| e.and_then(|e| e.metadata()).is_ok_and(|m| stale(&m)));
                if old_staging || name.starts_with("auto-quality-") || name.starts_with("grain-") {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_with_fallback(
    media: &MediaFile,
    out_path: &Path,
    backend: VideoBackend,
    preset: NvencPreset,
    cq: u32,
    scale: ScalePolicy,
    keep_subs: bool,
    extra_args: &[String],
    opus_bps: Option<u32>,
    all_audio: bool,
    grain_strength: u8,
    progress: &dyn Fn(Progress),
    cancel: &Arc<AtomicBool>,
    caps: &HwCaps,
) -> Result<EncodeResult, String> {
    let levels = crate::pipeline::select_levels_for_media(backend, caps, media);
    // In an audio-only pass the chosen bitrate is an instruction, not a
    // ceiling: re-encode the audio even when the source is already smaller,
    // otherwise "192k" silently produces untouched 64k audio.
    let mut plan = crate::pipeline::plan_streams_with(
        media,
        keep_subs,
        opus_bps,
        all_audio,
        crate::pipeline::forces_audio_reencode(backend, opus_bps),
    );
    // Every level's error is kept: the final message shows the whole chain
    // (each attempt truncated), so "the last fallback failed" never hides
    // the earlier, usually more informative, failures.
    let mut chain: Vec<String> = vec![];
    // Subtitle mapping failures (e.g. mov_textâ†’MKV edge cases) would poison
    // every level identically â€” retry once with subs dropped instead of
    // burning N full encodes on the same fatal mapping error.
    let mut subs_retried = false;
    let mut audio_retried = false;
    for level in levels {
        // Recreate the work folder per attempt (see [`ensure_output_dir`]):
        // a temp wipe mid-batch otherwise fails every level with the same
        // misleading "No such file or directory" on the output.
        ensure_output_dir(out_path)?;
        let args = build_args(
            media,
            level,
            preset,
            cq,
            scale,
            keep_subs,
            out_path,
            &plan,
            extra_args,
            caps,
            grain_strength,
        );
        log::debug_log(&format!(
            "[{}] {} ({})",
            media
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("?"),
            command_line(&args),
            level.encoder_name()
        ));
        match run_once(
            media,
            &args,
            level,
            preset,
            cq,
            scale,
            &plan,
            extra_args.is_empty(),
            progress,
            cancel,
        ) {
            Ok(r) => return Ok(r),
            Err(e) => {
                let _ = std::fs::remove_file(out_path);
                if cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".into());
                }
                if !subs_retried && plan.copy_subs && is_subs_error(&e) {
                    subs_retried = true;
                    plan.copy_subs = false;
                    log::debug_log(&format!(
                        "level {:?} failed on subtitles ({e}); retrying without subs",
                        level
                    ));
                    let args = build_args(
                        media,
                        level,
                        preset,
                        cq,
                        scale,
                        keep_subs,
                        out_path,
                        &plan,
                        extra_args,
                        caps,
                        grain_strength,
                    );
                    match run_once(
                        media,
                        &args,
                        level,
                        preset,
                        cq,
                        scale,
                        &plan,
                        extra_args.is_empty(),
                        progress,
                        cancel,
                    ) {
                        Ok(r) => return Ok(r),
                        Err(e2) => {
                            let _ = std::fs::remove_file(out_path);
                            if cancel.load(Ordering::Relaxed) {
                                return Err("cancelled".into());
                            }
                            chain.push(format!("{level:?} (no-subs retry): {e} // then: {e2}"));
                            continue;
                        }
                    }
                }
                // An Opus-hostile layout the probe didn't flag (unknown
                // layout assumed standard): same level once more with AAC
                // instead of failing every level on identical audio. The
                // force flag re-decides every track (primary and any
                // secondaries under all_audio).
                if !audio_retried
                    && plan.has_audio
                    && !plan.audio_copy_eligible
                    && is_opus_layout_error(&e)
                {
                    audio_retried = true;
                    plan.force_aac = true;
                    log::debug_log(&format!(
                        "level {:?} failed on audio layout ({e}); retrying with aac",
                        level
                    ));
                    let args = build_args(
                        media,
                        level,
                        preset,
                        cq,
                        scale,
                        keep_subs,
                        out_path,
                        &plan,
                        extra_args,
                        caps,
                        grain_strength,
                    );
                    match run_once(
                        media,
                        &args,
                        level,
                        preset,
                        cq,
                        scale,
                        &plan,
                        extra_args.is_empty(),
                        progress,
                        cancel,
                    ) {
                        Ok(r) => return Ok(r),
                        Err(e2) => {
                            let _ = std::fs::remove_file(out_path);
                            if cancel.load(Ordering::Relaxed) {
                                return Err("cancelled".into());
                            }
                            chain.push(format!("{level:?} (aac retry): {e} // then: {e2}"));
                            continue;
                        }
                    }
                }
                // Only retry on plausibly-HW-related failures; a corrupt
                // input will fail every level and surfaces after the loop.
                if is_hw_error(&e) {
                    log::debug_log(&format!(
                        "level {:?} failed with HW-ish error, trying next: {e}",
                        level
                    ));
                    chain.push(format!("{level:?}: {e}"));
                    continue;
                }
                // CPU-level or non-HW errors (e.g. bad subs map on a file
                // with no subs â€” shouldn't happen thanks to `?`, mux
                // failure, disk full): still try the next level once, then
                // give up. The final fallback is CPU x264; if that fails
                // the file is genuinely broken.
                if level != Level::CpuX264 && level != Level::CpuX265 && level != Level::CpuAv1 {
                    log::debug_log(&format!(
                        "level {:?} failed, trying next backend: {e}",
                        level
                    ));
                    chain.push(format!("{level:?}: {e}"));
                    continue;
                }
                chain.push(format!("{level:?}: {e}"));
                break;
            }
        }
    }
    if chain.is_empty() {
        return Err("no backend levels available".into());
    }
    // One entry per attempt, each capped so a verbose ffmpeg can't flood
    // the log panel; newest (usually the most relevant) last.
    let chain = chain
        .iter()
        .map(|e| {
            const CAP: usize = 300;
            // Char-boundary-safe: ffmpeg stderr embeds input paths, so a
            // non-ASCII filename here would panic a byte-index slice.
            crate::text::truncate_head(e, CAP)
        })
        .collect::<Vec<_>>()
        .join("  âŸ¶  ");
    Err(format!("all backends failed: {chain}"))
}

/// Copy one contiguous video segment into a reference file for the
/// automatic-quality search. Stream copy keeps the sample bit-identical to
/// the source (no generation loss in the reference) and avoids decoding the
/// whole file just to cut a few seconds out of it.
pub fn extract_video_sample(
    media: &MediaFile,
    start: f64,
    duration: f64,
    out_path: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    ensure_output_dir(out_path)?;
    let args = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-nostats".into(),
        "-ss".into(),
        format!("{start:.3}"),
        "-t".into(),
        format!("{duration:.3}"),
        "-i".into(),
        media.path.to_string_lossy().into_owned(),
        "-map".into(),
        "0:v:0".into(),
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-c:v".into(),
        "copy".into(),
        "-map_metadata".into(),
        "-1".into(),
        out_path.to_string_lossy().into_owned(),
    ];
    let outcome = crate::process::run_with_progress(
        crate::process::cmd("ffmpeg").args(&args),
        cancel,
        true,
        |_| {},
    )?;
    if !outcome.status.success() {
        let _ = std::fs::remove_file(out_path);
        return Err(format!(
            "sample extraction failed: {}",
            error_snippet(&outcome.stderr_tail, outcome.status)
        ));
    }
    Ok(())
}

/// Encode one sample with the same encoder/preset/scale/film-grain flags as
/// the real job. The search only needs a relative quality reading, so audio
/// and subtitles are omitted; the full encode still goes through the
/// ordinary backend fallback ladder.
#[allow(clippy::too_many_arguments)]
pub fn encode_sample(
    media: &MediaFile,
    out_path: &Path,
    backend: VideoBackend,
    preset: NvencPreset,
    cq: u32,
    scale: ScalePolicy,
    grain_strength: u8,
    caps: &HwCaps,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let level = crate::pipeline::select_levels_for_media(backend, caps, media)
        .into_iter()
        .next()
        .ok_or_else(|| "no backend levels available".to_string())?;
    let plan = StreamPlan {
        has_audio: false,
        copy_subs: false,
        audio_copy_eligible: false,
        audio_codec: crate::pipeline::AudioCodec::Copy,
        opus_bps: None,
        all_audio: false,
        force_aac: false,
        force_audio: false,
        audio_layout_note: "",
    };
    ensure_output_dir(out_path)?;
    let args = build_args(
        media,
        level,
        preset,
        cq,
        scale,
        false,
        out_path,
        &plan,
        &[],
        caps,
        grain_strength,
    );
    let outcome = crate::process::run_with_progress(
        crate::process::cmd("ffmpeg").args(&args),
        cancel,
        true,
        |_| {},
    )?;
    if !outcome.status.success() {
        let _ = std::fs::remove_file(out_path);
        return Err(format!(
            "sample encode failed: {}",
            error_snippet(&outcome.stderr_tail, outcome.status)
        ));
    }
    Ok(())
}

/// True when libopus choked on the channel layout (exotic surround the
/// probe didn't flag). Triggers one same-level retry with AAC.
fn is_opus_layout_error(e: &str) -> bool {
    let l = e.to_lowercase();
    l.contains("mapping family")
        || l.contains("invalid channel layout")
        || (l.contains("libopus") && l.contains("error"))
        || (l.contains("aost#0") && l.contains("error"))
}

fn is_hw_error(e: &str) -> bool {
    let l = e.to_lowercase();
    [
        "cuda",
        "cuvid",
        "nvenc",
        "nvdec",
        "hwaccel",
        "hardware",
        "device",
        "out of memory",
        "insufficient",
        "not supported",
        "no capable",
        "no device",
        "cannot be used with",
        "impossible to convert",
        "scale_cuda",
        // The other vendor families: a family-level init failure must fall
        // through to the next level, not fail the file.
        "qsv",
        "amf",
        "videotoolbox",
        "d3d11",
        "vaapi",
        "mfx",
        "onevpl",
    ]
    .iter()
    .any(|k| l.contains(k))
}

/// True when the failure plausibly comes from subtitle mapping/conversion
/// (worth one subs-dropped retry, not a full fallback chain).
fn is_subs_error(e: &str) -> bool {
    let l = e.to_lowercase();
    [
        "subtitle",
        "mov_text",
        "srt",
        "ass",
        "ssa",
        "0:s",
        "c:s",
        "invalid subtitle",
    ]
    .iter()
    .any(|k| l.contains(k))
}

/// Pick the message lines that explain a failure out of a stderr tail.
/// Encoder stat dumps (`i16 v,h,dcâ€¦`, `kb/s:â€¦`) always land last and say
/// nothing, so the old "last 6 lines" window showed exactly the wrong
/// lines. Instead: up to 3 lines matching error patterns (in order),
/// then the final line for the exit summary. Capped for the log panel.
fn error_snippet(tail: &str, status: std::process::ExitStatus) -> String {
    const PATTERNS: &[&str] = &[
        "error",
        "failed",
        "invalid",
        "not supported",
        "could not",
        "unable to",
        "no such",
        "denied",
        "no space",
        "disk full",
        "broken",
        "corrupt",
        "truncated",
        "not divisible",
        "incompatible",
    ];
    const STATS: &[&str] = &[
        "kb/s:",
        "i16 ",
        "i8c ",
        "i8 ",
        "p16 ",
        "p8 ",
        "cqp ",
        "coded y,",
        "weighted p-frames",
        "direct mvs",
        "slice decisions",
        "mb i ",
        "mb p ",
        "mb b ",
        "8x8 transform",
        "coded y,uvdc,uvac",
        "ref p frame",
        "ref b frame",
        "ssim",
        "psnr",
    ];
    let is_stat = |l: &str| {
        let t = l.trim_start().to_lowercase();
        STATS.iter().any(|s| t.starts_with(s))
    };
    let mut hits: Vec<&str> = vec![];
    for line in tail.lines() {
        let l = line.to_lowercase();
        if PATTERNS.iter().any(|p| l.contains(p)) && !is_stat(line) {
            if !hits.iter().any(|h| *h == line) {
                hits.push(line);
            }
            if hits.len() >= 3 {
                break;
            }
        }
    }
    let mut parts = hits;
    match tail.lines().last() {
        Some(last) if !last.trim().is_empty() && !parts.iter().any(|h| *h == last) => {
            parts.push(last);
        }
        _ => {}
    }
    if parts.is_empty() {
        return format!("exited with {status} (no stderr captured)");
    }
    const CAP: usize = 600;
    let s = parts.join(" | ");
    // Char-boundary-safe: stderr embeds input paths, so this can be
    // non-ASCII (a byte-index slice would panic mid-character).
    crate::text::truncate_head(&s, CAP)
}

fn run_once(
    media: &MediaFile,
    args: &[String],
    level: Level,
    preset: NvencPreset,
    cq: u32,
    scale: ScalePolicy,
    plan: &StreamPlan,
    trust_audio_plan: bool,
    progress: &dyn Fn(Progress),
    cancel: &Arc<AtomicBool>,
) -> Result<EncodeResult, String> {
    let t0 = Instant::now();
    let total_us = (media.duration_s.max(1.0) * 1_000_000.0) as i64;

    // nvidia-smi only measures the NVIDIA device used by NVENC levels.
    let sampler = level.uses_nvenc().then(|| {
        let (stop, running) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || crate::hw::sample_gpu_util(running));
        (stop, worker)
    });

    let outcome = crate::process::run_with_progress(
        crate::process::cmd("ffmpeg").args(args),
        cancel,
        true,
        |line| {
            if let Some(v) = line.strip_prefix("out_time_ms=") {
                if let Ok(us) = v.parse::<i64>() {
                    let frac = (us as f64 / total_us as f64).clamp(0.0, 1.0);
                    progress(Progress { frac, fps: 0.0 });
                }
            } else if let Some(v) = line.strip_prefix("fps=") {
                if let Ok(fps) = v.trim().parse::<f64>() {
                    progress(Progress { frac: -1.0, fps });
                }
            }
        },
    );
    // Always stop/join the sampler, even if spawning or cancellation failed.
    let elapsed = t0.elapsed().as_secs_f64().max(0.01);
    let (gpu_avg, gpu_max) = sampler.map_or((0, 0), |(stop, worker)| {
        drop(stop);
        worker.join().unwrap_or_default()
    });
    let outcome = outcome?;
    let bench_tail = outcome.stderr_tail;
    if !outcome.status.success() {
        return Err(format!(
            "ffmpeg ({}) failed: {}",
            level.encoder_name(),
            error_snippet(&bench_tail, outcome.status)
        ));
    }

    let new_len = std::fs::metadata(plan_out_path(args))
        .map(|m| m.len())
        .unwrap_or(0);
    // FFmpeg rejects a mux with no packets. A valid sample can contain
    // only a few KiB, so use the stream probe rather than a size floor.
    if new_len == 0 {
        return Err(format!(
            "output too small ({} bytes) â€” likely failed encode",
            new_len
        ));
    }
    // Verify codec via probe. Encodes must come out hevc/h264/av1;
    // stream-copy must come out byte-identical in codec to the source.
    let vf = crate::media::probe_file(&plan_out_path(args))
        .map_err(|e| format!("verify probe: {e:#}"))?;
    if media.duration_s > 0.0 && vf.duration_s <= 0.0 {
        return Err("output duration could not be verified".into());
    }
    if !output_codec_ok(level, &media.vcodec, &vf.vcodec) {
        return Err(format!(
            "unexpected output codec {} (source {})",
            vf.vcodec, media.vcodec
        ));
    }
    // Verify duration: exit-0 truncations (killed mux, full disk with
    // buffered writes) otherwise pass as good files and eat originals.
    // No trim is ever applied, so â‰¥5% shrinkage means a broken output â€”
    // unless the SOURCE is the one that ends early. A container header keeps
    // advertising the original duration after the tail was never written
    // (interrupted download, crashed remux), and then every decoder and
    // every encoder stops at the same place while the header still claims
    // the full length. Blaming the encoder there failed all five backend
    // levels ("output truncated 1154.9s vs 1296.8s") on a file whose real
    // content ends at 1154.9s. Check the source's last real packet first.
    if media.duration_s > 5.0 && vf.duration_s > 0.0 && vf.duration_s < media.duration_s * 0.95 {
        let source_end = source_last_pts(&media.path, media.duration_s);
        let source_is_short = source_end.is_some_and(|end| end <= vf.duration_s + 2.0);
        if source_is_short {
            log::debug_log(&format!(
                "{}: output {:.1}s < header {:.1}s, but the source's last packet is at {:.1}s â€” \
                 the source itself is short, keeping the encode",
                media
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("?"),
                vf.duration_s,
                media.duration_s,
                source_end.unwrap_or(0.0)
            ));
        } else {
            return Err(format!(
                "output truncated ({:.1}s vs {:.1}s source{}) â€” likely failed encode",
                vf.duration_s,
                media.duration_s,
                match source_end {
                    Some(end) => format!(", source's last packet at {end:.1}s"),
                    None => String::new(),
                }
            ));
        }
    }

    let avg_fps = media.total_frames() / elapsed;
    let realtime = media.duration_s.max(0.01) / elapsed;
    let ratio = new_len as f64 / media.bytes.max(1) as f64;
    // FFmpeg may silently fall back to software decode inside a HW-level
    // attempt (exit 0 + "Failed setup for format cuda" on stderr, e.g. for
    // yuv444p inputs whose CUDA path the driver rejects). The output is
    // still correct â€” NVENC uploads from RAM â€” but report it honestly so
    // benchmark hwdec flags and logs don't claim a GPU path we didn't get.
    let hw_decode_actual = level.uses_hw_decode() && !stderr_shows_sw_fallback(&bench_tail);
    let quality = match level {
        Level::HwHevc
        | Level::CpuDecodeHevcNvenc
        | Level::HwH264
        | Level::CpuDecodeH264Nvenc
        | Level::HwAv1
        | Level::CpuDecodeAv1Nvenc => format!("cq{cq}"),
        Level::CpuX264 | Level::CpuX265 => format!("crf{cq}"),
        Level::CpuAv1 => format!("crf{}", crate::pipeline::svt_crf(cq)),
        Level::VtHevc | Level::VtH264 => format!("q{}", vt_quality_for(cq)),
        Level::QsvHevc | Level::QsvH264 | Level::QsvAv1 => format!("icq{cq}"),
        Level::AmfHevc | Level::AmfH264 | Level::AmfAv1 => format!("qp{cq}"),
        Level::CopyVideo => "copy".into(),
    };
    let preset_label = match level {
        Level::HwHevc
        | Level::CpuDecodeHevcNvenc
        | Level::HwH264
        | Level::CpuDecodeH264Nvenc
        | Level::HwAv1
        | Level::CpuDecodeAv1Nvenc => preset.as_str().into(),
        Level::VtHevc | Level::VtH264 => "vt".into(),
        Level::QsvHevc | Level::QsvH264 | Level::QsvAv1 => preset.qsv().into(),
        Level::AmfHevc | Level::AmfH264 | Level::AmfAv1 => preset.amf().into(),
        Level::CpuX264 => "medium".into(),
        Level::CpuX265 => "slow".into(),
        Level::CpuAv1 => format!("svt-p{}", preset.svt()),
        Level::CopyVideo => "copy".into(),
    };
    Ok(EncodeResult {
        encoder: level.encoder_name().into(),
        preset: preset_label,
        quality,
        level: format!("{:?}", level),
        hw_decode: hw_decode_actual,
        scaled_to: effective_scale_target(media, scale),
        audio_mode: crate::pipeline::audio_mode_label(media, plan),
        copied_audio: if !trust_audio_plan {
            Vec::new()
        } else {
            crate::pipeline::planned_audio(media, plan, 0.0)
                .into_iter()
                .enumerate()
                .filter_map(|(i, (codec, _))| {
                    (codec == crate::pipeline::AudioCodec::Copy).then_some(i)
                })
                .collect()
        },
        output_bytes: new_len,
        elapsed_s: elapsed,
        avg_fps,
        realtime,
        gpu_avg,
        gpu_max,
        ratio,
        ffmpeg_bench_tail: bench_tail,
    })
}

/// Recover the output path (last arg) for size/verify.
fn plan_out_path(args: &[String]) -> PathBuf {
    PathBuf::from(args.last().cloned().unwrap_or_default())
}

/// Timestamp of the source's last video packet, read from the tail of the
/// file (cheap: no full decode).
///
/// A container header can advertise more duration than the file actually
/// holds â€” an interrupted download or crashed remux leaves the original
/// `Duration` in place while the data simply stops. Every decoder then
/// stops at the same timestamp, which the output-duration guard would
/// misread as an encoder truncation. `None` when ffprobe can't answer, in
/// which case callers keep the strict check.
///
/// `header_dur` only seeds the read window: a seek past the real end is
/// clamped by the demuxer to the last cluster, so a lying header still
/// yields the file's true last packet.
fn source_last_pts(path: &Path, header_dur: f64) -> Option<f64> {
    let start = (header_dur * 0.75).max(0.0);
    let span = (header_dur - start).max(5.0);
    let out = crate::process::cmd("ffprobe")
        .args([
            "-v",
            "error",
            "-read_intervals",
            &format!("{start:.3}%+{span:.3}"),
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
        ])
        // `-i` so a leading-dash file name is read as a path, not an option.
        .arg("-i")
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut max: Option<f64> = None;
    for line in text.lines() {
        let field = line.split(',').next().unwrap_or("").trim();
        let Ok(ts) = field.parse::<f64>() else {
            continue; // "N/A" or blank
        };
        max = Some(match max {
            Some(m) if m >= ts => m,
            _ => ts,
        });
    }
    max
}

/// Move a file robustly: fast `rename` when source and destination share
/// a volume, copy+delete fallback when they don't (e.g. system TEMP on C:
/// vs media library on D: or a NAS â€” plain `rename` fails there).
pub(crate) fn move_file_robust(src: &Path, dst: &Path) -> Result<(), String> {
    let Err(rename_error) = std::fs::rename(src, dst) else {
        return Ok(());
    };
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let copy_error = |e| {
        format!(
            "move {} → {} failed (rename: {rename_error}; copy: {e})",
            src.display(),
            dst.display()
        )
    };
    // Copy to a temporary file beside the destination so even a failed
    // cross-volume copy never exposes a partial file under the final name.
    let copy = tempfile::NamedTempFile::new_in(parent).map_err(copy_error)?;
    let expected = std::fs::metadata(src).map_err(copy_error)?.len();
    let copied = std::fs::copy(src, copy.path()).map_err(copy_error)?;
    if copied != expected {
        return Err(format!(
            "move {} → {} copied {copied} of {expected} bytes",
            src.display(),
            dst.display()
        ));
    }
    copy.persist_noclobber(dst)
        .map_err(|e| copy_error(e.error))?;
    let _ = std::fs::remove_file(src);
    Ok(())
}

/// Serializes destination naming + placement across worker threads so
/// parallel jobs flattening into one chosen output folder cannot race
/// on a colliding name.
pub(crate) fn lock_placement() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn unique_dest(base: &Path) -> PathBuf {
    if !base.exists() {
        return base.to_path_buf();
    }
    let stem = base.file_stem().and_then(|s| s.to_str()).unwrap_or("out");
    let ext = base.extension().and_then(|s| s.to_str()).unwrap_or("out");
    let parent = base.parent();
    let candidate = |name: String| match parent {
        Some(p) if !p.as_os_str().is_empty() => p.join(name),
        _ => PathBuf::from(name),
    };
    let first = candidate(format!("{stem}.shrunk.{ext}"));
    if !first.exists() {
        return first;
    }
    for i in 1..100u32 {
        let p = candidate(format!("{stem}.shrunk-{i}.{ext}"));
        if !p.exists() {
            return p;
        }
    }
    // Degenerate (100 collisions): fall back to timestamped name.
    candidate(format!(
        "{stem}.shrunk-{}.{ext}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    ))
}

/// Move a verified temp output to its final home.
/// * `replace=true`: delete-then-move next to the original (safe on full
///   disks). Same-name (extâ†’ext) goes through a `.orig.bak` swap.
/// * `replace=false`: keep both; never overwrites â€” collides resolve to
///   `<stem>.shrunk.<ext>`, `<stem>.shrunk-1.<ext>`, â€¦
///
/// `dest_ext` is the output extension without dot (`"mkv"` for video,
/// `"jpg"` for images) â€” conversions (aviâ†’mkv, pngâ†’jpg) land on the new
/// extension next to the original.
///
/// Cross-volume moves (TEMP vs media drive) fall back to copy+delete.
/// Returns `(bytes saved, final dest path)` â€” saved is 0 when keeping both.
pub fn place_output(
    orig: &Path,
    tmp_out: &Path,
    replace: bool,
    dest_ext: &str,
) -> Result<(i64, PathBuf), String> {
    place_output_to(orig, tmp_out, replace, dest_ext, None)
}

/// [`place_output`] with an explicit destination folder for the
/// keep-originals case (`replace=false`). `dest_dir=None` saves next to
/// the original; replacement always lands beside the original.
pub fn place_output_to(
    orig: &Path,
    tmp_out: &Path,
    replace: bool,
    dest_ext: &str,
    dest_dir: Option<&Path>,
) -> Result<(i64, PathBuf), String> {
    let _placement = lock_placement();
    let orig_len = std::fs::metadata(orig).map(|m| m.len()).unwrap_or(0) as i64;
    let new_len = std::fs::metadata(tmp_out).map(|m| m.len()).unwrap_or(0) as i64;
    if replace {
        let dest = orig.with_extension(dest_ext);
        if dest == orig {
            let bak = orig.with_extension("orig.bak");
            let _ = std::fs::remove_file(&bak); // stale bak from a crashed run
            std::fs::rename(orig, &bak).map_err(|e| format!("backup original: {e}"))?;
            if let Err(e) = move_file_robust(tmp_out, orig) {
                let _ = std::fs::rename(&bak, orig); // restore on failure
                return Err(format!("move back into place: {e}"));
            }
            let _ = std::fs::remove_file(&bak);
            Ok(((orig_len - new_len).max(0), orig.to_path_buf()))
        } else {
            // Never clobber an unrelated file that already owns `dest`
            // (e.g. movie.mp4 next to a different movie.mkv): pick a fresh
            // name first. Move BEFORE deleting: the original is only
            // removed once the new file is safely in place, so a failed
            // move can never eat it (the old order deleted first).
            let dest = unique_dest(&dest);
            if let Err(e) = move_file_robust(tmp_out, &dest) {
                return Err(format!(
                    "move {} into place: {e} (original kept at {})",
                    dest.display(),
                    orig.display()
                ));
            }
            std::fs::remove_file(orig).map_err(|e| {
                format!(
                    "encoded to {} but could not delete original {}: {e} (delete it by hand)",
                    dest.display(),
                    orig.display()
                )
            })?;
            Ok(((orig_len - new_len).max(0), dest))
        }
    } else {
        let base = match dest_dir {
            Some(dir) => {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("create output folder {}: {e}", dir.display()))?;
                let mut name = orig
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("output"));
                name.set_extension(dest_ext);
                dir.join(name)
            }
            None => orig.with_extension(dest_ext),
        };
        let dest = unique_dest(&base);
        move_file_robust(tmp_out, &dest)
            .map_err(|e| format!("move {} into place: {e}", dest.display()))?;
        Ok((0, dest))
    }
}

/// Output-codec check for the verify step: encodes must land on a real
/// video codec, stream-copy must preserve the source codec exactly.
pub fn output_codec_ok(level: Level, src_vcodec: &str, out_vcodec: &str) -> bool {
    if level == Level::CopyVideo {
        return out_vcodec == src_vcodec;
    }
    matches!(out_vcodec, "hevc" | "h264" | "av1")
}

/// True when ffmpeg's stderr shows it fell back to software decode inside
/// an attempt that requested CUDA (exit code stays 0, output stays valid).
fn stderr_shows_sw_fallback(tail: &str) -> bool {
    let l = tail.to_lowercase();
    [
        "failed setup for format cuda",
        "hwaccel initialisation returned error",
        "hwaccel initialization returned error",
        "hardware is lacking required capabilities",
        "falling back to software decode",
        "using software decoding",
    ]
    .iter()
    .any(|k| l.contains(k))
}

// â”€â”€ Tiny internal logger (file + memory ring not needed) â”€â”€â”€â”€â”€

pub mod log {
    use std::sync::{Mutex, OnceLock};
    static LINES: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    pub fn debug_log(s: &str) {
        let m = LINES.get_or_init(|| Mutex::new(vec![]));
        if let Ok(mut g) = m.lock() {
            g.push(s.to_string());
            if g.len() > 200 {
                g.remove(0);
            }
        }
    }
    #[allow(dead_code)]
    pub fn take() -> Vec<String> {
        LINES
            .get()
            .and_then(|m| m.lock().ok().map(|g| g.clone()))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::MediaFile;
    use crate::pipeline::{NvencPreset, StreamPlan};
    use std::fs;

    /// A genuinely failing `ExitStatus` for the error-snippet tests:
    /// `cmd /c exit 1` on Windows, `false` elsewhere.
    fn failing_status() -> std::process::ExitStatus {
        if cfg!(windows) {
            std::process::Command::new("cmd")
                .args(["/c", "exit", "1"])
                .status()
                .expect("cmd for a failing ExitStatus")
        } else {
            std::process::Command::new("false")
                .status()
                .expect("false for a failing ExitStatus")
        }
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "shrinkr-test-{}-{}",
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|t| t.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn robust_move_works_same_volume() {
        let d = tmp_dir("move");
        let src = d.join("a.tmp");
        let dst = d.join("b.mkv");
        fs::write(&src, b"hello").unwrap();
        move_file_robust(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"hello");
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn unique_dest_never_clobbers() {
        let d = tmp_dir("unique");
        let base = d.join("movie.mkv");
        assert_eq!(unique_dest(&base), base); // missing â†’ as-is
        fs::write(&base, b"orig").unwrap();
        assert_eq!(unique_dest(&base), d.join("movie.shrunk.mkv"));
        fs::write(d.join("movie.shrunk.mkv"), b"s1").unwrap();
        assert_eq!(unique_dest(&base), d.join("movie.shrunk-1.mkv"));
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn keep_both_does_not_overwrite_unrelated_mkv() {
        let d = tmp_dir("keepboth");
        // movie.mp4 to shrink + an unrelated movie.mkv that must survive.
        let orig = d.join("movie.mp4");
        let other = d.join("movie.mkv");
        let tmp = d.join("tmp-out.mkv");
        fs::write(&orig, b"orig-mp4").unwrap();
        fs::write(&other, b"unrelated").unwrap();
        fs::write(&tmp, b"shrunk").unwrap();
        let (saved, dest) = place_output(&orig, &tmp, false, "mkv").unwrap();
        assert_eq!(saved, 0);
        assert_eq!(dest, d.join("movie.shrunk.mkv"));
        assert_eq!(fs::read(&other).unwrap(), b"unrelated");
        assert_eq!(fs::read(&dest).unwrap(), b"shrunk");
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn place_output_to_saves_kept_originals_in_chosen_folder() {
        let d = tmp_dir("outdir");
        let src = d.join("src");
        let out = d.join("out");
        fs::create_dir_all(&src).unwrap();
        let orig = src.join("movie.mp4");
        let tmp = src.join("tmp-out.mkv");
        fs::write(&orig, b"orig-mp4").unwrap();
        fs::write(&tmp, b"shrunk").unwrap();
        let (saved, dest) = place_output_to(&orig, &tmp, false, "mkv", Some(&out)).unwrap();
        assert_eq!(saved, 0);
        assert_eq!(dest, out.join("movie.mkv"));
        assert!(orig.exists(), "original must stay when keeping both");
        assert_eq!(fs::read(out.join("movie.mkv")).unwrap(), b"shrunk");

        let tmp2 = src.join("tmp-out-2.mkv");
        fs::write(&tmp2, b"shrunk-again").unwrap();
        let (_, dest2) = place_output_to(&orig, &tmp2, false, "mkv", Some(&out)).unwrap();
        assert_eq!(dest2, out.join("movie.shrunk.mkv"));

        let tmp3 = src.join("tmp-out-3.mkv");
        fs::write(&tmp3, b"replaced").unwrap();
        let (_, dest3) = place_output_to(&orig, &tmp3, true, "mkv", Some(&out)).unwrap();
        assert_eq!(dest3, src.join("movie.mkv"));
        assert!(!orig.exists());
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn place_output_to_serializes_colliding_names_in_one_output_folder() {
        let d = tmp_dir("outdir-race");
        let out = d.join("out");
        let mut handles = vec![];
        for i in 0..4 {
            let src = d.join(format!("src{i}"));
            fs::create_dir_all(&src).unwrap();
            let orig = src.join("movie.mp4");
            let tmp = src.join("tmp-out.mkv");
            fs::write(&orig, format!("orig-{i}")).unwrap();
            fs::write(&tmp, format!("out-{i}")).unwrap();
            let out = out.clone();
            let expected = format!("out-{i}").into_bytes();
            handles.push(std::thread::spawn(move || {
                let (_, dest) = place_output_to(&orig, &tmp, false, "mkv", Some(&out)).unwrap();
                (dest, expected)
            }));
        }
        let mut dests: Vec<PathBuf> = vec![];
        for h in handles {
            let (dest, expected) = h.join().unwrap();
            assert!(dest.starts_with(&out), "{}", dest.display());
            assert_eq!(fs::read(&dest).unwrap(), expected);
            assert!(!dests.contains(&dest), "duplicate destination {dest:?}");
            dests.push(dest);
        }
        assert_eq!(fs::read_dir(&out).unwrap().count(), 4);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn ensure_output_dir_recreates_a_wiped_work_folder() {
        // Regression: a temp-cleanup tool can remove the batch folder while
        // it runs. Recreating it per attempt turns "all backends failed:
        // Error opening output â€¦: No such file or directory" (every ffmpeg
        // level failing on the same missing folder) into a self-heal.
        let d = tmp_dir("mkdir");
        let work = d.join("shrinkr");
        let out = work.join("episode-7.mkv");
        fs::remove_dir_all(&work).ok();
        ensure_output_dir(&out).unwrap();
        assert!(work.is_dir(), "work folder must be recreated");
        // Idempotent: an existing folder is not an error.
        ensure_output_dir(&out).unwrap();
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn ensure_output_dir_reports_a_file_blocking_the_path() {
        // Something owning the folder name must surface as a clear error,
        // not as a misleading ffmpeg output failure later.
        let d = tmp_dir("mkdir-blocked");
        let blocker = d.join("shrinkr");
        fs::write(&blocker, b"not a folder").unwrap();
        let err = ensure_output_dir(&blocker.join("out.mkv")).unwrap_err();
        assert!(err.contains("cannot create output folder"), "{err}");
        assert!(err.contains("shrinkr"), "{err}");
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn ensure_output_dir_accepts_a_bare_filename() {
        // A bare output name is resolved against the CWD; there is no
        // folder to create, so this must stay a no-op.
        assert!(ensure_output_dir(Path::new("out.mkv")).is_ok());
    }

    #[test]
    fn ensure_output_dir_cleans_up_its_write_probe() {
        // The writability probe must not leave turds in the media folder
        // or the work folder.
        let d = tmp_dir("probe-clean");
        ensure_output_dir(&d.join("out.mkv")).unwrap();
        let leftovers: Vec<String> = fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".shrinkr-write"))
            .collect();
        assert!(leftovers.is_empty(), "stray probes: {leftovers:?}");
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn stage_output_is_private_and_cleans_up_failed_attempts() {
        let parent = tempfile::tempdir().unwrap();
        let source = parent.path().join("source.mkv");
        std::fs::write(&source, b"source").unwrap();
        let staged = stage_output(&source).unwrap();
        let root = staged.path().to_owned();
        assert_eq!(root.parent(), Some(parent.path()));
        assert_ne!(root, stage_output(&source).unwrap().path());
        std::fs::write(root.join("output.mkv"), b"partial output").unwrap();
        assert_eq!(
            walkdir::WalkDir::new(parent.path())
                .into_iter()
                .filter_entry(scan_entry)
                .flatten()
                .filter(|entry| entry.file_type().is_file())
                .count(),
            1
        );
        drop(staged);
        assert!(!root.exists());
        assert_eq!(std::fs::read(&source).unwrap(), b"source");
    }

    #[test]
    fn work_root_is_always_writable() {
        // Whichever candidate wins (temp, app data), it must pass the same
        // probe the encoders rely on.
        match work_root() {
            Ok(root) => assert!(writable_dir(&root), "{} not writable", root.display()),
            Err(e) => panic!("no workable staging root in this environment: {e}"),
        }
    }

    #[test]
    fn replace_same_name_swaps_atomically() {
        let d = tmp_dir("replace");
        let orig = d.join("movie.mkv");
        let tmp = d.join("tmp-out.mkv");
        fs::write(&orig, b"old").unwrap();
        fs::write(&tmp, b"new").unwrap();
        let (saved, dest) = place_output(&orig, &tmp, true, "mkv").unwrap();
        assert_eq!(saved, 0); // new (3B) is not smaller than old (3B)
        assert_eq!(dest, orig);
        assert_eq!(fs::read(&orig).unwrap(), b"new");
        assert!(!d.join("movie.orig.bak").exists());
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn replace_new_extension_deletes_original_after_move() {
        // The AVI case: movie.avi â†’ movie.mkv, original must be gone and
        // the content must be the new encode.
        let d = tmp_dir("replace-ext");
        let orig = d.join("movie.avi");
        let tmp = d.join("tmp-out.mkv");
        fs::write(&orig, b"old-avi").unwrap();
        fs::write(&tmp, b"new-mkv-content").unwrap();
        let (saved, dest) = place_output(&orig, &tmp, true, "mkv").unwrap();
        assert_eq!(dest, d.join("movie.mkv"));
        assert!(!orig.exists(), "original must be deleted on success");
        assert!(!tmp.exists(), "tmp must be moved away");
        assert_eq!(fs::read(&dest).unwrap(), b"new-mkv-content");
        assert_eq!(saved, 0); // new content is larger here; saved clamps at 0
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn replace_new_extension_never_clobbers_unrelated_mkv() {
        // movie.avi next to a DIFFERENT movie.mkv: the mkv survives, the
        // encode lands on a fresh name, the avi is still replaced.
        let d = tmp_dir("replace-collide");
        let orig = d.join("movie.avi");
        let other = d.join("movie.mkv");
        let tmp = d.join("tmp-out.mkv");
        fs::write(&orig, b"old-avi").unwrap();
        fs::write(&other, b"unrelated").unwrap();
        fs::write(&tmp, b"new").unwrap();
        let (_, dest) = place_output(&orig, &tmp, true, "mkv").unwrap();
        assert_eq!(dest, d.join("movie.shrunk.mkv"));
        assert_eq!(fs::read(&other).unwrap(), b"unrelated");
        assert_eq!(fs::read(&dest).unwrap(), b"new");
        assert!(!orig.exists());
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn image_places_land_on_the_image_extension() {
        // png â†’ jpeg flows through the same placer: keep-both writes
        // photo.jpg next to photo.png; replace deletes the png only after
        // the jpg is in place.
        let d = tmp_dir("image-place");
        let orig = d.join("photo.png");
        let tmp = d.join("tmp-out.jpg");
        fs::write(&orig, b"png-bytes").unwrap();
        fs::write(&tmp, b"jpg-bytes").unwrap();
        let (saved, dest) = place_output(&orig, &tmp, false, "jpg").unwrap();
        assert_eq!(saved, 0);
        assert_eq!(dest, d.join("photo.jpg"));
        assert_eq!(fs::read(&dest).unwrap(), b"jpg-bytes");
        assert_eq!(fs::read(&orig).unwrap(), b"png-bytes");
        // Replace: png gone, jpg owns the (new) name.
        fs::remove_file(&dest).unwrap();
        fs::write(&tmp, b"jpg-bytes").unwrap();
        let (_, dest2) = place_output(&orig, &tmp, true, "jpg").unwrap();
        assert_eq!(dest2, d.join("photo.jpg"));
        assert!(!orig.exists(), "png must be deleted on replace");
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn image_replace_same_ext_swaps_in_place() {
        // jpg â†’ jpg replace keeps the same name via the bak swap.
        let d = tmp_dir("image-replace");
        let orig = d.join("photo.jpg");
        let tmp = d.join("tmp-out.jpg");
        fs::write(&orig, b"old").unwrap();
        fs::write(&tmp, b"new").unwrap();
        let (_, dest) = place_output(&orig, &tmp, true, "jpg").unwrap();
        assert_eq!(dest, orig);
        assert_eq!(fs::read(&orig).unwrap(), b"new");
        assert!(!d.join("photo.orig.bak").exists());
        fs::remove_dir_all(&d).ok();
    }

    fn test_media() -> MediaFile {
        MediaFile {
            path: PathBuf::from("t.mp4"),
            bytes: 1_000_000_000,
            vcodec: "hevc".into(),
            width: 3840,
            height: 2160,
            fps: 24.0,
            pix_fmt: "yuv420p10le".into(),
            bit_depth: 10,
            color_space: "bt2020nc".into(),
            color_primaries: "bt2020".into(),
            color_transfer: "smpte2084".into(),
            color_range: "tv".into(),
            vbitrate: Some(30_000_000),
            format_bitrate: None,
            duration_s: 600.0,
            audio: vec![],
            acodec: "none".into(),
            video_stream_count: 1,
            audio_stream_count: 0,
            sub_count: 0,
            attach_count: 0,
            rotation_deg: 0,
            has_chapters: false,
        }
    }

    fn nvenc_args(m: &MediaFile) -> Vec<String> {
        let plan = StreamPlan {
            has_audio: false,
            copy_subs: false,
            audio_copy_eligible: false,
            audio_codec: crate::pipeline::AudioCodec::Opus(crate::pipeline::DEFAULT_OPUS_BPS),
            opus_bps: Some(crate::pipeline::DEFAULT_OPUS_BPS),
            all_audio: false,
            force_aac: false,
            force_audio: false,
            audio_layout_note: "",
        };
        build_args(
            m,
            Level::HwHevc,
            NvencPreset::P5,
            28,
            crate::pipeline::ScalePolicy::Preserve,
            true,
            Path::new("out.mkv"),
            &plan,
            &[],
            &caps(),
            0,
        )
    }

    /// Full-fat caps: every trial passed, hwaccels listed.
    fn caps() -> HwCaps {
        HwCaps {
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
            gpu_label: "test".into(),
            hwaccels: vec!["cuda".into(), "d3d11va".into()],
        }
    }

    #[test]
    fn nvenc_args_carry_quality_flags() {
        let args = nvenc_args(&test_media());
        for flag in [
            "-rc-lookahead",
            "32",
            "-spatial-aq",
            "1",
            "-temporal-aq",
            "1",
        ] {
            assert!(args.contains(&flag.to_string()), "missing {flag}: {args:?}");
        }
    }

    #[test]
    fn hdr_sources_keep_color_tags() {
        let m = test_media();
        assert!(m.is_hdr());
        let args = nvenc_args(&m);
        let joined = args.join(" ");
        assert!(joined.contains("-colorspace:v bt2020nc"), "{joined}");
        assert!(joined.contains("-color_trc:v smpte2084"), "{joined}");
        // SDR must not gain color flags (encoder defaults already apply).
        let mut sdr = m.clone();
        sdr.color_transfer = "bt709".into();
        sdr.color_primaries = "bt709".into();
        sdr.bit_depth = 8;
        assert!(!sdr.is_hdr());
        let sdr_args = nvenc_args(&sdr).join(" ");
        assert!(!sdr_args.contains("-colorspace:v"), "{sdr_args}");
    }

    #[test]
    fn extra_args_split_like_a_shell() {
        assert!(split_extra_args("").is_empty());
        assert!(split_extra_args("   ").is_empty());
        assert_eq!(
            split_extra_args("-tune grain -maxrate 8M"),
            ["-tune", "grain", "-maxrate", "8M"]
        );
        assert_eq!(
            split_extra_args("-vf \"scale=1280:720\" -tune 'hq grain'"),
            ["-vf", "scale=1280:720", "-tune", "hq grain"]
        );
        assert_eq!(
            split_extra_args("-x265-params\\ keyint=250"),
            ["-x265-params keyint=250"]
        );
        // Unterminated quote: rest of line becomes one token, nothing lost.
        assert_eq!(split_extra_args("-tune \"grain"), ["-tune", "grain"]);
    }

    #[test]
    fn extra_args_reject_structural_flags() {
        assert!(parse_extra_args("").unwrap().is_empty());
        assert!(parse_extra_args("-tune grain -maxrate 8M -x265-params keyint=250").is_ok());
        // Overrides of quality knobs are the point â€” allowed.
        assert!(parse_extra_args("-crf 32 -preset slow").is_ok());
        for bad in [
            "-i in.mkv",
            "-map 0:v",
            "-map_metadata -1",
            "-ss 10",
            "-t 60",
            "-f null",
            "-y",
            "-progress pipe:1",
            "-hwaccel cuda",
            "-c:s copy",
            "-dn",
            "-map_metadata=0:s:0",
        ] {
            assert!(parse_extra_args(bad).is_err(), "should reject: {bad}");
        }
    }

    #[test]
    fn extra_args_land_before_the_output() {
        let m = test_media();
        let plan = StreamPlan {
            has_audio: false,
            copy_subs: false,
            audio_copy_eligible: false,
            audio_codec: crate::pipeline::AudioCodec::Opus(crate::pipeline::DEFAULT_OPUS_BPS),
            opus_bps: Some(crate::pipeline::DEFAULT_OPUS_BPS),
            all_audio: false,
            force_aac: false,
            force_audio: false,
            audio_layout_note: "",
        };
        let extra = parse_extra_args("-tune grain -maxrate 8M").unwrap();
        let args = build_args(
            &m,
            Level::CpuX264,
            NvencPreset::P5,
            28,
            crate::pipeline::ScalePolicy::Preserve,
            true,
            Path::new("out.mkv"),
            &plan,
            &extra,
            &caps(),
            0,
        );
        let tail = args[args.len() - 5..].join(" ");
        assert_eq!(tail, "-tune grain -maxrate 8M out.mkv", "{args:?}");
    }

    #[test]
    fn cpu_levels_get_decode_assist_only_when_hwaccels_exist() {
        let m = test_media();
        let plan = StreamPlan {
            has_audio: false,
            copy_subs: false,
            audio_copy_eligible: false,
            audio_codec: crate::pipeline::AudioCodec::Opus(crate::pipeline::DEFAULT_OPUS_BPS),
            opus_bps: Some(crate::pipeline::DEFAULT_OPUS_BPS),
            all_audio: false,
            force_aac: false,
            force_audio: false,
            audio_layout_note: "",
        };
        let mk = |caps: &HwCaps| {
            build_args(
                &m,
                Level::CpuAv1,
                NvencPreset::P5,
                32,
                crate::pipeline::ScalePolicy::Preserve,
                true,
                Path::new("out.mkv"),
                &plan,
                &[],
                caps,
                0,
            )
            .join(" ")
        };
        // Hardware decode exists → the CPU level rides `-hwaccel auto`
        // (frames still land in system RAM for the encoder).
        let with_hw = mk(&caps());
        assert!(with_hw.contains("-hwaccel auto"), "{with_hw}");
        assert!(!with_hw.contains("-hwaccel_output_format"), "{with_hw}");
        // No hwaccels at all → no decode flags, plain software pipeline.
        let mut bare = caps();
        bare.hwaccels = vec![];
        let without_hw = mk(&bare);
        assert!(!without_hw.contains("-hwaccel"), "{without_hw}");
        // Copy-video never takes decode flags: nothing is decoded for reuse.
        let copy = build_args(
            &m,
            Level::CopyVideo,
            NvencPreset::P5,
            28,
            crate::pipeline::ScalePolicy::Preserve,
            true,
            Path::new("out.mkv"),
            &plan,
            &[],
            &caps(),
            0,
        )
        .join(" ");
        assert!(!copy.contains("-hwaccel"), "{copy}");
        // The explicit zero-copy levels keep the CUDA pair, not `auto`.
        let zero_copy = nvenc_args(&m).join(" ");
        assert!(zero_copy.contains("-hwaccel cuda -hwaccel_output_format cuda"));
        assert!(!zero_copy.contains("auto"), "{zero_copy}");
    }

    #[test]
    fn av1_nvenc_args_carry_the_full_flag_set() {
        let m = test_media();
        let args = nvenc_args_at(Level::HwAv1, &m, &caps());
        let joined = args.join(" ");
        assert!(joined.contains("-c:v av1_nvenc"), "{joined}");
        assert!(joined.contains("-b_ref_mode middle"), "{joined}");
        assert!(joined.contains("-spatial-aq 1"), "{joined}");
        assert!(joined.contains("-rc vbr -cq 28 -b:v 0"), "{joined}");
    }

    #[test]
    fn hevc_b_ref_mode_follows_the_trial() {
        let m = test_media();
        let on = nvenc_args(&m).join(" ");
        assert!(on.contains("-b_ref_mode middle"), "{on}");
        let mut off = caps();
        off.nvenc_b_ref_mode = false;
        let off_args = nvenc_args_at(Level::HwHevc, &m, &off).join(" ");
        assert!(!off_args.contains("b_ref_mode"), "{off_args}");
    }

    #[test]
    fn vt_qsv_amf_args_map_the_shared_knobs() {
        let m = test_media();
        let plan = StreamPlan {
            has_audio: false,
            copy_subs: false,
            audio_copy_eligible: false,
            audio_codec: crate::pipeline::AudioCodec::Opus(crate::pipeline::DEFAULT_OPUS_BPS),
            opus_bps: Some(crate::pipeline::DEFAULT_OPUS_BPS),
            all_audio: false,
            force_aac: false,
            force_audio: false,
            audio_layout_note: "",
        };
        let mk = |level: Level| {
            build_args(
                &m,
                level,
                NvencPreset::P5,
                28,
                crate::pipeline::ScalePolicy::Preserve,
                true,
                Path::new("out.mkv"),
                &plan,
                &[],
                &caps(),
                0,
            )
            .join(" ")
        };
        // VideoToolbox: -q:v quality, CQ 28 → q80, software fallback allowed.
        let vt = mk(Level::VtHevc);
        assert!(vt.contains("-c:v hevc_videotoolbox -q:v 80"), "{vt}");
        assert!(vt.contains("-allow_sw 1"), "{vt}");
        // Quick Sync: ICQ + named preset; look-ahead on HEVC, not on AV1.
        let qsv = mk(Level::QsvHevc);
        assert!(qsv.contains("-hwaccel auto"), "{qsv}");
        assert!(qsv.contains("-c:v hevc_qsv -global_quality 28"), "{qsv}");
        assert!(qsv.contains("-look_ahead 1"), "{qsv}");
        let qsv_av1 = mk(Level::QsvAv1);
        assert!(
            qsv_av1.contains("-c:v av1_qsv -global_quality 28"),
            "{qsv_av1}"
        );
        assert!(!qsv_av1.contains("-look_ahead"), "{qsv_av1}");
        // AMF: CQP with per-frame QPs, VBAQ on the older codecs.
        let amf = mk(Level::AmfHevc);
        assert!(
            amf.contains("-c:v hevc_amf -quality quality -rc cqp"),
            "{amf}"
        );
        assert!(amf.contains("-qp_i 26 -qp_p 28"), "{amf}");
        assert!(amf.contains("-vbaq 1"), "{amf}");
        let amf_av1 = mk(Level::AmfAv1);
        assert!(amf_av1.contains("-c:v av1_amf"), "{amf_av1}");
        assert!(!amf_av1.contains("-vbaq"), "{amf_av1}");
    }

    #[test]
    fn svt_preset_and_grain_strength_flow_into_args() {
        let mut lean = test_media();
        lean.vbitrate = Some(3_000_000);
        lean.bytes = 225_000_000;
        let plan = StreamPlan {
            has_audio: false,
            copy_subs: false,
            audio_copy_eligible: false,
            audio_codec: crate::pipeline::AudioCodec::Opus(crate::pipeline::DEFAULT_OPUS_BPS),
            opus_bps: Some(crate::pipeline::DEFAULT_OPUS_BPS),
            all_audio: false,
            force_aac: false,
            force_audio: false,
            audio_layout_note: "",
        };
        let mk = |m: &MediaFile, preset: NvencPreset, grain: u8| {
            build_args(
                m,
                Level::CpuAv1,
                preset,
                30,
                crate::pipeline::ScalePolicy::Preserve,
                true,
                Path::new("out.mkv"),
                &plan,
                &[],
                &caps(),
                grain,
            )
            .join(" ")
        };
        assert!(mk(&lean, NvencPreset::P5, 0).contains("-preset 8"));
        assert!(mk(&lean, NvencPreset::P3, 0).contains("-preset 10"));
        assert!(mk(&lean, NvencPreset::P9, 0).contains("-preset 4"));
        // The shared CQ 30 maps to SVT CRF 42 (+12 offset), not CRF 30.
        assert!(mk(&lean, NvencPreset::P5, 0).contains("-crf 42"));
        // 8-bit sources are encoded 10-bit on purpose: cleaner gradients,
        // fewer bits for the same SSIM, and the quality gate accepts the
        // higher output depth.
        let mut eight_bit = lean.clone();
        eight_bit.bit_depth = 8;
        let up = mk(&eight_bit, NvencPreset::P5, 0);
        assert!(up.contains("-pix_fmt yuv420p10le"), "{up}");
        // The caller supplies the measured strength; 0 stays a plain encode.
        let args = mk(&test_media(), NvencPreset::P5, 12);
        assert!(
            args.contains("-svtav1-params film-grain=12:film-grain-denoise=1"),
            "{args}"
        );
        let off = mk(&test_media(), NvencPreset::P5, 0);
        assert!(!off.contains("film-grain"), "{off}");
        // Clamped to SVT's documented 0–50 range.
        assert!(
            mk(&test_media(), NvencPreset::P5, 60).contains("film-grain=50:film-grain-denoise=1")
        );
    }

    /// `nvenc_args` at an arbitrary level/caps, for the per-family tests.
    fn nvenc_args_at(level: Level, m: &MediaFile, caps: &HwCaps) -> Vec<String> {
        let plan = StreamPlan {
            has_audio: false,
            copy_subs: false,
            audio_copy_eligible: false,
            audio_codec: crate::pipeline::AudioCodec::Opus(crate::pipeline::DEFAULT_OPUS_BPS),
            opus_bps: Some(crate::pipeline::DEFAULT_OPUS_BPS),
            all_audio: false,
            force_aac: false,
            force_audio: false,
            audio_layout_note: "",
        };
        build_args(
            m,
            level,
            NvencPreset::P5,
            28,
            crate::pipeline::ScalePolicy::Preserve,
            true,
            Path::new("out.mkv"),
            &plan,
            &[],
            caps,
            0,
        )
    }

    #[test]
    fn error_snippet_skips_stat_dumps() {
        let tail = "\
[libx264 @ 0000028869018e80] kb/s:4.90\n\
[libx264 @ 0000028869018e80] i16 v,h,dc,p: 95% 0% 5% 0%\n\
[libx264 @ 0000028869018e80] coded y,uvDC,uvAC intra: 0.0%\n\
[libx264 @ 0000028869018e80] Weighted P-Frames: Y:0.0% UV:0.0%\n\
Conversion failed!\n";
        let status = failing_status();
        let s = error_snippet(tail, status);
        assert!(s.contains("Conversion failed"), "{s}");
        assert!(!s.contains("i16 v,h"), "{s}");
    }

    #[test]
    fn aac_plan_emits_aac_not_opus() {
        let mut m = test_media();
        m.audio = vec![crate::media::AudioTrack {
            codec: "ac3".into(),
            bitrate: Some(384_000),
            channels: 6,
            layout: "5.1(side)".into(),
            sample_rate: Some(48000),
        }];
        m.acodec = "ac3".into();
        let plan = crate::pipeline::plan_streams(&m, true, Some(64_000), false);
        assert_eq!(plan.audio_codec, crate::pipeline::AudioCodec::Aac(128_000));
        let args = build_args(
            &m,
            Level::CpuX264,
            NvencPreset::P5,
            28,
            crate::pipeline::ScalePolicy::Preserve,
            true,
            Path::new("out.mkv"),
            &plan,
            &[],
            &caps(),
            0,
        );
        let joined = args.join(" ");
        assert!(joined.contains("-c:a aac -b:a 128k"), "{joined}");
        assert!(!joined.contains("libopus"), "{joined}");
    }

    #[test]
    fn all_audio_maps_every_track_with_own_codec() {
        let mut m = test_media();
        m.audio = vec![
            crate::media::AudioTrack {
                codec: "aac".into(),
                bitrate: Some(32_000),
                channels: 2,
                layout: "stereo".into(),
                sample_rate: Some(48000),
            },
            crate::media::AudioTrack {
                codec: "dts".into(),
                bitrate: Some(768_000),
                channels: 6,
                layout: "5.1".into(),
                sample_rate: Some(48000),
            },
        ];
        m.acodec = "aac".into();
        let plan = crate::pipeline::plan_streams(&m, true, Some(64_000), true);
        let args = build_args(
            &m,
            Level::CpuX264,
            NvencPreset::P5,
            28,
            crate::pipeline::ScalePolicy::Preserve,
            true,
            Path::new("out.mkv"),
            &plan,
            &[],
            &caps(),
            0,
        );
        let joined = args.join(" ");
        assert!(joined.contains("-map 0:a "), "{joined}");
        assert!(!joined.contains("0:a:0"), "{joined}");
        assert!(joined.contains("-c:a:0 copy"), "{joined}");
        assert!(joined.contains("-c:a:1 libopus -b:a:1 64k"), "{joined}");
        assert_eq!(crate::pipeline::audio_mode_label(&m, &plan), "copy+opus64k");
    }

    #[test]
    fn max_opus_target_emits_512k() {
        let mut m = test_media();
        m.audio = vec![crate::media::AudioTrack {
            codec: "dts".into(),
            bitrate: Some(768_000),
            channels: 6,
            layout: "5.1".into(),
            sample_rate: Some(48000),
        }];
        m.acodec = "dts".into();
        let plan =
            crate::pipeline::plan_streams(&m, true, Some(crate::pipeline::MAX_OPUS_BPS), false);
        assert_eq!(
            plan.audio_codec,
            crate::pipeline::AudioCodec::Opus(crate::pipeline::MAX_OPUS_BPS)
        );
        let args = build_args(
            &m,
            Level::CpuX264,
            NvencPreset::P5,
            28,
            crate::pipeline::ScalePolicy::Preserve,
            true,
            Path::new("out.mkv"),
            &plan,
            &[],
            &caps(),
            0,
        );
        let joined = args.join(" ");
        assert!(joined.contains("-c:a libopus -b:a 512k"), "{joined}");
        assert_eq!(crate::pipeline::audio_mode_label(&m, &plan), "opus512k");
    }

    #[test]
    fn mono_opus_target_is_clamped_to_256k() {
        let mut m = test_media();
        m.audio = vec![crate::media::AudioTrack {
            codec: "pcm_s16le".into(),
            bitrate: Some(768_000),
            channels: 1,
            layout: "mono".into(),
            sample_rate: Some(48000),
        }];
        m.acodec = "pcm_s16le".into();
        let plan =
            crate::pipeline::plan_streams(&m, true, Some(crate::pipeline::MAX_OPUS_BPS), false);
        assert_eq!(
            plan.audio_codec,
            crate::pipeline::AudioCodec::Opus(crate::pipeline::OPUS_BPS_PER_CHANNEL)
        );
        let args = build_args(
            &m,
            Level::CpuX264,
            NvencPreset::P5,
            28,
            crate::pipeline::ScalePolicy::Preserve,
            true,
            Path::new("out.mkv"),
            &plan,
            &[],
            &caps(),
            0,
        );
        let joined = args.join(" ");
        assert!(joined.contains("-c:a libopus -b:a 256k"), "{joined}");
        assert_eq!(crate::pipeline::audio_mode_label(&m, &plan), "opus256k");
    }

    #[test]
    fn opus_layout_error_detector() {
        assert!(is_opus_layout_error(
            "ffmpeg (hevc_nvenc) failed: [libopus @ 000002084f9de580] Invalid channel layout 5.1(side) for specified mapping family -1."
        ));
        assert!(!is_opus_layout_error(
            "ffmpeg (hevc_nvenc) failed: [hevc_nvenc @ 0] Cannot load libnvidia-encode"
        ));
        assert!(!is_opus_layout_error("output too small (12 bytes)"));
    }

    #[test]
    fn copy_video_args_have_no_encoder_flags() {
        let m = test_media();
        let plan = StreamPlan {
            has_audio: false,
            copy_subs: false,
            audio_copy_eligible: false,
            audio_codec: crate::pipeline::AudioCodec::Opus(crate::pipeline::DEFAULT_OPUS_BPS),
            opus_bps: Some(crate::pipeline::DEFAULT_OPUS_BPS),
            all_audio: false,
            force_aac: false,
            force_audio: false,
            audio_layout_note: "",
        };
        let args = build_args(
            &m,
            Level::CopyVideo,
            NvencPreset::P5,
            28,
            crate::pipeline::ScalePolicy::Force720p,
            true,
            Path::new("out.mkv"),
            &plan,
            &["-crf".into(), "32".into()],
            &caps(),
            0,
        );
        let joined = args.join(" ");
        assert!(joined.contains("-c:v copy"), "{joined}");
        assert!(!joined.contains("-crf"), "{joined}");
        assert!(!joined.contains("scale"), "{joined}");
        assert!(!joined.contains("-preset"), "{joined}");
        assert!(!joined.contains("-colorspace"), "{joined}");
    }

    #[test]
    fn output_codec_ok_matches_mode() {
        assert!(output_codec_ok(Level::CopyVideo, "hevc", "hevc"));
        assert!(output_codec_ok(Level::CopyVideo, "mpeg4", "mpeg4"));
        assert!(!output_codec_ok(Level::CopyVideo, "hevc", "h264"));
        assert!(output_codec_ok(Level::HwHevc, "hevc", "hevc"));
        assert!(output_codec_ok(Level::CpuX264, "h264", "av1"));
        assert!(!output_codec_ok(Level::CpuX264, "h264", "mpeg4"));
    }

    #[test]
    fn error_snippet_without_stderr_names_the_exit() {
        let status = failing_status();
        let s = error_snippet("", status);
        assert!(s.contains("exited with"), "{s}");
    }

    #[test]
    fn odd_dimensions_get_an_even_shave_not_a_failure() {
        let mut m = test_media();
        m.width = 321;
        m.height = 240;
        let plan = StreamPlan {
            has_audio: false,
            copy_subs: false,
            audio_copy_eligible: false,
            audio_codec: crate::pipeline::AudioCodec::Opus(crate::pipeline::DEFAULT_OPUS_BPS),
            opus_bps: Some(crate::pipeline::DEFAULT_OPUS_BPS),
            all_audio: false,
            force_aac: false,
            force_audio: false,
            audio_layout_note: "",
        };
        let args = build_args(
            &m,
            Level::CpuX264,
            NvencPreset::P5,
            28,
            crate::pipeline::ScalePolicy::Preserve,
            true,
            Path::new("out.mkv"),
            &plan,
            &[],
            &caps(),
            0,
        );
        let joined = args.join(" ");
        assert!(joined.contains("scale=320:240"), "{joined}");
    }
}
