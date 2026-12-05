//! shrinkr-cli: headless shrink / benchmark / probe / caps.
//!
//! Same `shrinkr-core` pipeline the Dioxus GUI drives, without windows:
//! `--shrink` runs real encodes, `--benchmark` runs the NVENC matrix,
//! `--probe`/`--caps`/`--dry-run` inspect without encoding.

use shrinkr_core::ffmpeg::EncodeBackend;
use shrinkr_core::images::build_image_args;
use shrinkr_core::media::{human_bytes, probe_file};
use shrinkr_core::pipeline::{NvencPreset, ScalePolicy, VideoBackend};
use shrinkr_core::{bench, ffmpeg, hw, pipeline};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn tool_ok(prog: &str) -> bool {
    std::process::Command::new(prog)
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn ok_str(b: bool) -> &'static str {
    if b {
        "found"
    } else {
        "MISSING"
    }
}

fn cli_help() -> String {
    "shrinkr-cli — headless media shrinker\n\
     \n\
     --shrink <file|dir>       run the real shrink pipeline headlessly\n\
     --optimize <file|dir>     shrink PDFs and losslessly optimize PNG/JPEG\n\
     --pdf-level <lossless|balanced|small>  PDF preset (default balanced)\n\
     --opt-level <balanced|max>  PNG/JPEG effort (default balanced)\n\
     --replace                 delete originals after verified encode\n\
     \u{20}                      (default: keep both, <stem>.mkv alongside)\n\
     --images / --no-images   shrink still images too — jpg/webp re-encode,\n\
     \u{20}                      png/bmp/tiff → jpeg (default: on)\n\
     --backend <auto|av1-nvenc|hevc|h264|vt-hevc|qsv-hevc|qsv-av1|amf-hevc|amf-av1|x264|x265|av1|copy>\n\
     \u{20}                      (default auto; hardware backends fall back\n\
     \u{20}                      gracefully when this machine can't run them)\n\
     --min-saving <pct>        preflight skip threshold (default 10)\n\
     --target <400MB|2x|50%>  solve per-file quality for a size target\n\
     --benchmark <file|dir>   benchmark short samples from each input\n\
     --bench-full             encode complete files for the benchmark\n\
     --bench-out <dir>        CSV + notes dir (default ./bench-out)\n\
     --cq <18-40>             quality: NVENC CQ / x264/x265 CRF / shared AV1 CQ\n\
     \u{20}                      (SVT-AV1 gets CRF = CQ + 12; default 28)\n\
     --scale <preserve|1080p|720p|480p|WxH>  video resolution; WxH caps\n\
     \u{20}                      the box, e.g. 1920x1080 (default preserve)\n\
     --image-cq <18-40>       image quality (default: --cq value)\n\
     --image-scale <policy>   image resolution, same values as --scale\n\
     \u{20}                      (default: --scale value)\n\
     --image-preserve-format  
     \u{20}                      drop, near-lossless 256-color palettes), tiff→tiff\n\
     \u{20}                      (deflate); conversions off (default: off)\n\
     --keep-subs / --no-subs  subtitle copy (default keep)\n\
     --all-audio / --primary-audio\n\
     \u{20}                      keep every audio track (default) or only the\n\
     \u{20}                      primary one\n\
     --audio <off|8-512>       Opus kbps, off keeps as-is (default 64, max 512)\n\
     --film-grain / --no-film-grain\n\
     \u{20}                      measure and synthesize AV1 film grain on\n\
     \u{20}                      grainy sources (default: on; SVT-AV1 only)\n\
     --extra-args \"...\"      extra ffmpeg output flags, e.g. \"-tune grain\"\n\
     --dry-run                print ffmpeg commands without encoding\n\
     --probe <file>           dump media inspection\n\
     --caps                   print HW capability detection\n\
     --help                   this text"
        .to_string()
}

fn parse_cli() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        println!("{}", cli_help());
        return 0;
    }
    let mut bench: Option<String> = None;
    let mut shrink: Option<String> = None;
    let mut optimize: Option<String> = None;
    let mut pdf_level = shrinkr_core::pdf::PdfPreset::Balanced;
    let mut opt_level = shrinkr_core::optimize::OptimizeLevel::Balanced;
    let mut replace_cli = false;
    let mut images_cli = true;
    let mut backend_cli = VideoBackend::Auto;
    let mut min_saving_cli = 10.0f64;
    let mut bench_mode = bench::BenchMode::Sampled;
    let mut bench_out = String::from("bench-out");
    let mut cq: u32 = 28;
    let mut scale = ScalePolicy::Preserve;
    let mut image_cq: Option<u32> = None;
    let mut image_scale: Option<ScalePolicy> = None;
    let mut image_preserve = false;
    let mut keep_subs = true;
    let mut all_audio = true;
    let mut opus_bps: Option<u32> = Some(pipeline::DEFAULT_OPUS_BPS);
    let mut film_grain = true;
    let mut extra_args_raw = String::new();
    let mut target_raw: Option<String> = None;
    let mut dry_run = false;
    let mut probe: Option<String> = None;
    let mut caps = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--benchmark" => {
                i += 1;
                if i < args.len() {
                    bench = Some(args[i].clone());
                }
            }
            "--shrink" => {
                i += 1;
                if i < args.len() {
                    shrink = Some(args[i].clone());
                }
            }
            "--optimize" => {
                i += 1;
                if i < args.len() {
                    optimize = Some(args[i].clone());
                }
            }
            "--pdf-level" => {
                i += 1;
                if i < args.len() {
                    match shrinkr_core::pdf::PdfPreset::parse(&args[i]) {
                        Some(p) => pdf_level = p,
                        None => {
                            eprintln!(
                                "--pdf-level rejected: {:?} - use lossless, balanced or small",
                                args[i]
                            );
                            return 2;
                        }
                    }
                }
            }
            "--opt-level" => {
                i += 1;
                if i < args.len() {
                    match shrinkr_core::optimize::OptimizeLevel::parse(&args[i]) {
                        Some(p) => opt_level = p,
                        None => {
                            eprintln!("--opt-level rejected: {:?} - use balanced or max", args[i]);
                            return 2;
                        }
                    }
                }
            }
            "--replace" => replace_cli = true,
            "--images" => images_cli = true,
            "--no-images" => images_cli = false,
            "--backend" => {
                i += 1;
                if i < args.len() {
                    backend_cli = match args[i].as_str() {
                        "av1-nvenc" | "av1nvenc" | "av1_nvenc" => VideoBackend::Av1Nvenc,
                        "hevc" => VideoBackend::HevcNvenc,
                        "h264" => VideoBackend::H264Nvenc,
                        "vt-hevc" | "videotoolbox" | "vt" => VideoBackend::VtHevc,
                        "qsv-hevc" | "qsv" => VideoBackend::QsvHevc,
                        "qsv-av1" => VideoBackend::QsvAv1,
                        "amf-hevc" | "amf" => VideoBackend::AmfHevc,
                        "amf-av1" => VideoBackend::AmfAv1,
                        "x264" => VideoBackend::CpuX264,
                        "x265" => VideoBackend::CpuX265,
                        "av1" => VideoBackend::CpuAv1,
                        "copy" => VideoBackend::CopyVideo,
                        _ => VideoBackend::Auto,
                    };
                }
            }
            "--min-saving" => {
                i += 1;
                if i < args.len() {
                    min_saving_cli = args[i].parse::<f64>().unwrap_or(10.0).clamp(0.0, 100.0);
                }
            }
            "--bench-full" => bench_mode = bench::BenchMode::Full,
            "--bench-out" => {
                i += 1;
                if i < args.len() {
                    bench_out = args[i].clone();
                }
            }
            "--cq" => {
                i += 1;
                if i < args.len() {
                    cq = args[i].parse().unwrap_or(28).clamp(18, 40);
                }
            }
            "--scale" => {
                i += 1;
                if i < args.len() {
                    match ScalePolicy::parse(&args[i]) {
                        Some(p) => scale = p,
                        None => {
                            eprintln!(
                                "--scale rejected: {:?} — use preserve, 1080p/720p/480p or WxH (e.g. 1920x1080)",
                                args[i]
                            );
                            return 2;
                        }
                    }
                }
            }
            "--image-cq" => {
                i += 1;
                if i < args.len() {
                    image_cq = Some(args[i].parse().unwrap_or(28).clamp(18, 40));
                }
            }
            "--image-scale" => {
                i += 1;
                if i < args.len() {
                    match ScalePolicy::parse(&args[i]) {
                        Some(p) => image_scale = Some(p),
                        None => {
                            eprintln!(
                                "--image-scale rejected: {:?} — use preserve, 1080p/720p/480p or WxH (e.g. 1920x1080)",
                                args[i]
                            );
                            return 2;
                        }
                    }
                }
            }
            "--image-preserve-format" => image_preserve = true,
            "--keep-subs" => keep_subs = true,
            "--no-subs" => keep_subs = false,
            "--all-audio" => all_audio = true,
            "--primary-audio" => all_audio = false,
            "--film-grain" => film_grain = true,
            "--no-film-grain" => film_grain = false,
            "--audio" => {
                i += 1;
                if i < args.len() {
                    match args[i].as_str() {
                        "off" => opus_bps = None,
                        v => match v.parse::<u32>() {
                            Ok(k) if (8..=pipeline::MAX_OPUS_BPS / 1000).contains(&k) => {
                                opus_bps = Some(k * 1000)
                            }
                            _ => {
                                eprintln!(
                                    "--audio rejected: {v:?} — use off or kbps 8–{}",
                                    pipeline::MAX_OPUS_BPS / 1000
                                );
                                return 2;
                            }
                        },
                    }
                }
            }
            "--extra-args" => {
                i += 1;
                if i < args.len() {
                    extra_args_raw = args[i].clone();
                }
            }
            "--target" => {
                i += 1;
                if i < args.len() {
                    target_raw = Some(args[i].clone());
                }
            }
            "--dry-run" => dry_run = true,
            "--probe" => {
                i += 1;
                if i < args.len() {
                    probe = Some(args[i].clone());
                }
            }
            "--caps" => caps = true,
            "--help" | "-h" => {
                println!("{}", cli_help());
                return 0;
            }
            other => {
                eprintln!("unknown arg: {other}\n{}", cli_help());
                return 2;
            }
        }
        i += 1;
    }
    if caps {
        println!("{}", hw::caps().summary());
        println!("ffmpeg NVENC path keeps frames GPU-resident (NVDEC→CUDA→NVENC).");
        return 0;
    }
    if let Some(p) = probe {
        match probe_file(Path::new(&p)) {
            Ok(m) => println!("{:#?}", m),
            Err(e) => {
                eprintln!("probe failed: {:#}", e);
                return 1;
            }
        }
        return 0;
    }
    if let Some(b) = bench {
        return cli_benchmark(
            Path::new(&b),
            Path::new(&bench_out),
            bench_mode,
            cq,
            scale,
            keep_subs,
            dry_run,
        );
    }
    if let Some(o) = optimize {
        return cli_optimize(Path::new(&o), replace_cli, pdf_level, opt_level, dry_run);
    }
    if let Some(s) = shrink {
        let extra_args = match ffmpeg::parse_extra_args(&extra_args_raw) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("--extra-args rejected: {e}");
                return 2;
            }
        };
        let target = match target_raw {
            None => None,
            Some(t) => match shrinkr_core::target::parse_target(&t) {
                Ok(v) => Some(v),
                Err(e) => {
                    eprintln!("--target rejected: {e}");
                    return 2;
                }
            },
        };
        return cli_shrink(
            Path::new(&s),
            replace_cli,
            images_cli,
            backend_cli,
            cq,
            scale,
            image_cq.unwrap_or(cq),
            image_scale.unwrap_or(scale),
            image_preserve,
            keep_subs,
            all_audio,
            film_grain,
            min_saving_cli,
            extra_args,
            opus_bps,
            target,
            dry_run,
        );
    }
    println!("{}", cli_help());
    0
}

/// Headless shrink: the exact GUI worker path (preflight → FfmpegBackend
/// with fallback → place_output → verify), run sequentially with loud
/// per-file logging. Use it to test "Shrink does nothing" reports.
#[allow(clippy::too_many_arguments)]
fn cli_shrink(
    input: &Path,
    replace: bool,
    images: bool,
    backend: VideoBackend,
    cq: u32,
    scale: ScalePolicy,
    image_cq: u32,
    image_scale: ScalePolicy,
    image_preserve: bool,
    keep_subs: bool,
    all_audio: bool,
    film_grain: bool,
    min_saving: f64,
    extra_args: Vec<String>,
    opus_bps: Option<u32>,
    target: Option<shrinkr_core::target::TargetSpec>,
    dry_run: bool,
) -> i32 {
    println!("HW: {}", hw::caps().summary());
    println!(
        "tools: ffmpeg={} ffprobe={}",
        ok_str(tool_ok("ffmpeg")),
        ok_str(tool_ok("ffprobe"))
    );
    if !tool_ok("ffmpeg") || !tool_ok("ffprobe") {
        eprintln!(
            "ffmpeg/ffprobe not found (checked next to the executable, then PATH).\n\
             The release zip ships both next to the binary — or install ffmpeg\n\
             yourself (https://ffmpeg.org). On Windows the GUI's Download FFmpeg\n\
             button fetches them into the same folder."
        );
        return 1;
    }
    // Videos + still images; --no-images drops the image half.
    let mut inputs: Vec<PathBuf> = shrinkr_core::images::collect_shrink_inputs(input);
    let found = inputs.len();
    if !images {
        inputs.retain(|p| !shrinkr_core::images::is_shrinkable_image(p));
    }
    if inputs.is_empty() {
        eprintln!(
            "no shrinkable files under {}{}",
            input.display(),
            if found > 0 && !images {
                " (--no-images excluded them)"
            } else {
                ""
            }
        );
        return 1;
    }
    println!(
        "shrink {} input(s): backend={:?} cq={} image-cq={} preserve={} replace={} min-saving={:.0}%{}",
        inputs.len(),
        backend,
        cq,
        image_cq,
        image_preserve,
        replace,
        min_saving,
        if extra_args.is_empty() {
            String::new()
        } else {
            format!(" extra=[{}]", extra_args.join(" "))
        }
    );
    let be = ffmpeg::FfmpegBackend;
    let cancel = Arc::new(AtomicBool::new(false));
    let mut failed = 0;
    let mut skipped_no_gain = 0;
    // CLI shrink uses the P5 default like the GUI default.
    let wp = pipeline::EstParams {
        preserve_quality: false,
        backend,
        preset: NvencPreset::P5,
        cq,
        scale,
        opus_bps,
        all_audio,
        image_cq,
        image_scale,
        image_preserve_format: image_preserve,
        film_grain,
    };
    for (n, p) in inputs.iter().enumerate() {
        let m = match probe_file(p) {
            Ok(m) => m,
            Err(e) => {
                println!("[{n}] SKIP {}: probe failed: {:#}", p.display(), e);
                failed += 1;
                continue;
            }
        };
        match pipeline::preflight_auto(&m, &wp, min_saving) {
            pipeline::Preflight::Skip { reason } => {
                println!("[{n}] SKIP {}: {}", p.display(), reason);
                continue;
            }
            pipeline::Preflight::Shrink { reason } => {
                println!("[{n}] {} ({} → {})", p.display(), m.res_label(), reason);
            }
            pipeline::Preflight::Warn { reason } => {
                println!(
                    "[{n}] WARN {} ({} → {})",
                    p.display(),
                    m.res_label(),
                    reason
                );
            }
        }
        let staged = if dry_run {
            None
        } else {
            match ffmpeg::stage_output(p) {
                Ok(dir) => Some(dir),
                Err(e) => {
                    eprintln!("  FAIL: {e}");
                    failed += 1;
                    continue;
                }
            }
        };
        let tmp_root = staged
            .as_ref()
            .map_or_else(|| Path::new("."), |dir| dir.path());
        // Still-image branch: same preflight/verify/place contract, but a
        // dedicated encoder, temp extension and no target solve.
        if shrinkr_core::images::is_shrinkable_image(p) {
            let mut plan = match shrinkr_core::images::plan_image(&m, image_preserve) {
                Ok(pl) => pl,
                Err(reason) => {
                    println!("[{n}] SKIP {}: {reason}", p.display());
                    continue;
                }
            };
            let tmp_out = tmp_root.join(format!("output.{}", plan.target_ext));
            if plan.encoder == "jpegtran" {
                println!("  cmd: jpegtran --optimize --progressive (lossless)");
            } else {
                let args = build_image_args(&m, &plan, image_cq, image_scale, &tmp_out);
                println!("  cmd: {}", ffmpeg::command_line(&args));
            }
            if dry_run {
                continue;
            }
            match shrinkr_core::images::encode_image_with_fallback(
                &m,
                &mut plan,
                image_cq,
                image_scale,
                &tmp_out,
                &cancel,
                image_preserve,
            ) {
                Ok((tmp_final, shrinkr_core::images::ImageOutcome::Done(res))) => {
                    match ffmpeg::place_output(&m.path, &tmp_final, replace, plan.target_ext) {
                        Ok((saved, dest)) => println!(
                            "  DONE: {} → {} ({:.0}%) in {:.1}s [{} {} {}] saved={} orig={} | {}",
                            human_bytes(m.bytes),
                            human_bytes(res.output_bytes),
                            res.ratio * 100.0,
                            res.elapsed_s,
                            res.encoder,
                            res.quality,
                            plan.note,
                            human_bytes(saved.max(0) as u64),
                            if replace { "replaced" } else { "kept" },
                            dest.display()
                        ),
                        Err(e) => {
                            println!("  ENCODED ok but placing output failed: {e}");
                            failed += 1;
                        }
                    }
                }
                Ok((_, shrinkr_core::images::ImageOutcome::NoGain { output_bytes })) => {
                    let _ = std::fs::remove_file(&tmp_out);
                    println!(
                        "  SKIP: no gain ({} → {}) — kept original",
                        human_bytes(m.bytes),
                        human_bytes(output_bytes)
                    );
                }
                Err(e) => {
                    println!("  FAIL: {e}");
                    failed += 1;
                }
            }
            continue;
        }
        let tmp_out = tmp_root.join("output.mkv");
        // Per-file target solve (after preflight, before the real encode).
        // Skipped under --dry-run: the solver runs trial encodes.
        let mut file_cq = cq;
        if let Some(spec) = target.filter(|_| !dry_run) {
            let work = tmp_root.join("target");
            match shrinkr_core::target::solve_crf_for_file(
                &m,
                backend,
                NvencPreset::P5,
                cq,
                scale,
                keep_subs,
                &extra_args,
                opus_bps,
                all_audio,
                film_grain,
                &spec,
                &work,
                &cancel,
                &|s| println!("  {s}"),
            ) {
                Ok(o) => {
                    println!(
                        "  target {} → quality {} (predicted {}){}",
                        spec.describe(),
                        o.crf,
                        human_bytes(o.predicted_bytes),
                        if o.reachable {
                            ""
                        } else {
                            " — closest achievable"
                        }
                    );
                    file_cq = o.crf;
                }
                Err(e) => {
                    println!("  target solve failed, using cq{cq}: {e}");
                }
            }
        }
        // Frame analysis picks the SVT grain strength; dry runs just show
        // the historical default so the echoed command stays representative.
        let mut grain_strength = if film_grain { 8 } else { 0 };
        if film_grain && backend == pipeline::VideoBackend::CpuAv1 && !dry_run {
            let choice = shrinkr_core::grain::choose_strength(
                &m,
                file_cq,
                NvencPreset::P5,
                scale,
                hw::caps(),
                tmp_root,
                &cancel,
            );
            grain_strength = choice.strength;
            println!(
                "  grain: {}{}",
                if grain_strength > 0 {
                    format!("auto {grain_strength}")
                } else {
                    "off (source measures clean)".to_string()
                },
                match choice.profile {
                    Some(p) => format!(
                        " — sigma {:.2}, flat {:.0}%, {} frames",
                        p.sigma,
                        p.flat_fraction * 100.0,
                        p.frames
                    ),
                    None => " — analysis unavailable".into(),
                }
            );
        }
        // Echo exact command (same builder the GUI uses).
        {
            let caps = hw::caps();
            let levels = pipeline::select_levels_for_media(backend, caps, &m);
            if let Some(l0) = levels.first() {
                let plan = pipeline::plan_streams_with(
                    &m,
                    keep_subs,
                    opus_bps,
                    all_audio,
                    pipeline::forces_audio_reencode(backend, opus_bps),
                );
                let args = ffmpeg::build_args(
                    &m,
                    *l0,
                    NvencPreset::P5,
                    file_cq,
                    scale,
                    keep_subs,
                    &tmp_out,
                    &plan,
                    &extra_args,
                    caps,
                    grain_strength,
                );
                println!("  cmd: {}", ffmpeg::command_line(&args));
            }
        }
        if dry_run {
            continue;
        }
        // Max-shrink SVT gets stronger CRFs when the chosen one grows the
        // file; every other backend reports no gain and keeps the original.
        let mut gain_retries = 0u32;
        let encoded = loop {
            // NOTE: benchmark matrix varies the preset; shrink uses P5.
            let r = be.encode(
                &m,
                &tmp_out,
                backend,
                NvencPreset::P5,
                file_cq,
                scale,
                keep_subs,
                &extra_args,
                opus_bps,
                all_audio,
                grain_strength,
                &|_| {},
                &cancel,
            );
            let er = match r {
                Ok(er) => er,
                Err(e) => {
                    println!("  FAIL: {e}");
                    failed += 1;
                    break None;
                }
            };
            // Same rule as the GUI: never place — or with --replace overwrite —
            // a source with a result that isn't actually smaller. Re-encoding an
            // already-encoded file usually grows it. Audio-only passes are the
            // exception: the video is copied and the audio re-encoded on
            // request, so a bigger file is the intended outcome.
            if backend != VideoBackend::CopyVideo && er.output_bytes >= m.bytes {
                let _ = std::fs::remove_file(&tmp_out);
                if let Some(next) = pipeline::gain_retry_cq(backend, file_cq, false, gain_retries) {
                    println!(
                        "  no gain at CRF {file_cq} ({} vs {}); retrying at CRF {next}",
                        human_bytes(er.output_bytes),
                        human_bytes(m.bytes)
                    );
                    file_cq = next;
                    gain_retries += 1;
                    continue;
                }
                println!(
                    "  SKIP: encoded result is {} but the source is {} — original kept \
                     (re-encoding an already-efficient file usually grows it)",
                    human_bytes(er.output_bytes),
                    human_bytes(m.bytes)
                );
                skipped_no_gain += 1;
                break None;
            }
            break Some(er);
        };
        let Some(er) = encoded else { continue };
        let gain_note = if gain_retries > 0 {
            format!(" (raised to CRF {file_cq} after a no-gain attempt)")
        } else {
            String::new()
        };
        match ffmpeg::place_output(&m.path, &tmp_out, replace, "mkv") {
            Ok((saved, dest)) => match probe_file(&dest) {
                Ok(vf) => println!(
                    "  DONE: {} → {} ({:.0}%) in {:.0}s, {:.0} fps, {:.2}x [{} {} hwdec={} audio={}] saved={} orig={} | verify: {}/{} {}, VLC-playable container mkv{gain_note}",
                    human_bytes(m.bytes),
                    human_bytes(er.output_bytes),
                    er.ratio * 100.0,
                    er.elapsed_s,
                    er.avg_fps,
                    er.realtime,
                    er.encoder,
                    er.preset,
                    er.hw_decode,
                    er.audio_mode,
                    human_bytes(saved.max(0) as u64),
                    if replace { "replaced" } else { "kept" },
                    vf.vcodec,
                    vf.acodec,
                    vf.res_label()
                ),
                Err(e) => {
                    println!(
                        "  DONE but verify probe failed for {}: {:#}",
                        dest.display(),
                        e
                    );
                    failed += 1;
                }
            },
            Err(e) => {
                println!("  ENCODED ok but placing output failed: {e}");
                failed += 1;
            }
        }
    }
    if skipped_no_gain > 0 {
        eprintln!(
            "{skipped_no_gain} file(s) encoded but discarded: the result wasn't smaller than the source \
             (originals kept). Keep the min-saving threshold on to skip these before encoding."
        );
    }
    if failed > 0 {
        eprintln!("{failed} file(s) failed/skipped-by-error.");
        1
    } else {
        0
    }
}

/// Headless PDF shrink + lossless image optimization. Mirrors the GUI
/// Optimize tab: same core calls and placement policy as the GUI, with
/// loud per-file output. Files are independent, so the queue runs one per
/// core; each file's lines are printed together so parallel output stays
/// readable.
fn cli_optimize(
    input: &Path,
    replace: bool,
    pdf_preset: shrinkr_core::pdf::PdfPreset,
    level: shrinkr_core::optimize::OptimizeLevel,
    dry_run: bool,
) -> i32 {
    use shrinkr_core::{optimize, pdf};
    let mut inputs: Vec<PathBuf> = Vec::new();
    if input.is_file() {
        let ext = pdf::ext_of(input);
        if ext == "pdf" || optimize::is_optimizable_image(input) {
            inputs.push(input.to_path_buf());
        }
    } else {
        inputs.extend(pdf::collect_pdf_inputs(input));
        inputs.extend(optimize::collect_optimize_inputs(input));
        inputs.sort();
        inputs.dedup();
    }
    if inputs.is_empty() {
        eprintln!("no PDFs or PNG/JPEG images under {}", input.display());
        return 1;
    }
    println!(
        "optimize {} file(s): pdf={} image={} replace={}",
        inputs.len(),
        pdf_preset.label().to_lowercase(),
        level.label(),
        replace
    );
    if dry_run {
        for p in &inputs {
            let kind = if pdf::is_pdf(p) { "pdf" } else { "image" };
            println!("  {} ({kind})", p.display());
        }
        return 0;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let mut failed = 0;
    let mut no_gain = 0;
    let mut saved = 0i64;
    // Files are independent, so the queue runs one job per core instead of
    // one at a time. Output stays readable because each file's lines are
    // printed as one block under the same lock; the summary counters are
    // shared atomics. PDFs pull the worker count down to the page-imaging
    // cap (see `optimize::worker_count`).
    let has_pdf = inputs.iter().any(|p| pdf::is_pdf(p));
    let parallel = optimize::worker_count(inputs.len(), has_pdf);
    let next = AtomicUsize::new(0);
    let failed_n = AtomicUsize::new(0);
    let no_gain_n = AtomicUsize::new(0);
    let saved_n = AtomicI64::new(0);
    let aborted = AtomicBool::new(false);
    let out = Mutex::new(());
    std::thread::scope(|scope| {
        for _ in 0..parallel {
            let (inputs, out) = (&inputs, &out);
            let (next, failed_n, no_gain_n, saved_n, aborted) =
                (&next, &failed_n, &no_gain_n, &saved_n, &aborted);
            let cancel = &cancel;
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= inputs.len() || aborted.load(Ordering::Relaxed) {
                    break;
                }
                let p = &inputs[i];
                let ext = pdf::ext_of(p);
                let staged = match ffmpeg::stage_output(p) {
                    Ok(dir) => dir,
                    Err(e) => {
                        if let Ok(_g) = out.lock() {
                            eprintln!("{}: {e}", p.display());
                        }
                        failed_n.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                };
                let tmp = staged.path().join(format!("output.{ext}"));
                // A one-worker run has nothing to interleave with, so it
                // keeps the old "path first, result under it" output and
                // shows the file being worked on. Parallel runs print the
                // block once the file finishes, when nothing can interleave.
                if parallel == 1 {
                    if let Ok(_g) = out.lock() {
                        println!("{}", p.display());
                    }
                }
                let result: Result<(u64, String), String> = if ext == "pdf" {
                    match pdf::compress_pdf(p, pdf_preset, &tmp, cancel) {
                        Ok(pdf::PdfOutcome::Done(r)) => Ok((
                            r.output_bytes,
                            format!(
                                "{} page(s), {}/{} image(s) re-encoded ({} downscaled), {} stream(s), {:.0}% smaller, {:.1}s",
                                r.pages,
                                r.images_recompressed,
                                r.images,
                                r.images_downscaled,
                                r.streams_recompressed,
                                (1.0 - r.ratio) * 100.0,
                                r.elapsed_s
                            ),
                        )),
                        Ok(pdf::PdfOutcome::NoGain { output_bytes }) => {
                            let _ = std::fs::remove_file(&tmp);
                            Err(format!(
                                "no gain (rewritten {output_bytes} B, source {} B) - original kept",
                                std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
                            ))
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    match optimize::optimize_image(p, &tmp, level, cancel) {
                        Ok(optimize::OptimizeOutcome::Done(r)) => Ok((
                            r.output_bytes,
                            format!(
                                "{} ({}) {:.0}% smaller, {:.1}s",
                                r.method,
                                r.note,
                                (1.0 - r.ratio) * 100.0,
                                r.elapsed_s
                            ),
                        )),
                        Ok(optimize::OptimizeOutcome::NoGain { output_bytes }) => {
                            let _ = std::fs::remove_file(&tmp);
                            Err(format!(
                                "no gain (rewritten {output_bytes} B) - original kept"
                            ))
                        }
                        Err(e) => Err(e),
                    }
                };
                // Place the output first: the move is real I/O (possibly a
                // cross-volume copy) and must not serialize the batch.
                let mut lines: Vec<String> = vec![];
                let mut errs: Vec<String> = vec![];
                let mut failed_this = false;
                match result {
                    Ok((bytes, note)) => match ffmpeg::place_output(p, &tmp, replace, &ext) {
                        Ok((delta, dest)) => {
                            saved_n.fetch_add(delta, Ordering::Relaxed);
                            lines.push(format!("  -> {} ({bytes} B): {note}", dest.display()));
                        }
                        Err(e) => {
                            let _ = std::fs::remove_file(&tmp);
                            failed_this = true;
                            errs.push(format!("  place failed: {e}"));
                        }
                    },
                    Err(e) if e.starts_with("no gain") => {
                        no_gain_n.fetch_add(1, Ordering::Relaxed);
                        lines.push(format!("  skip: {e}"));
                    }
                    Err(e) if e == "cancelled" => {
                        errs.push("cancelled".into());
                        aborted.store(true, Ordering::Relaxed);
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&tmp);
                        failed_this = true;
                        errs.push(format!("  failed: {e}"));
                    }
                }
                if failed_this {
                    failed_n.fetch_add(1, Ordering::Relaxed);
                }
                // Print the file's lines as one block so parallel output
                // stays readable.
                if let Ok(_g) = out.lock() {
                    if parallel > 1 {
                        println!("{}", p.display());
                    }
                    for line in &lines {
                        println!("{line}");
                    }
                    for line in &errs {
                        eprintln!("{line}");
                    }
                }
            });
        }
    });
    failed += failed_n.into_inner();
    no_gain += no_gain_n.into_inner();
    saved += saved_n.into_inner();
    if aborted.into_inner() {
        return 1;
    }
    if saved > 0 {
        println!("reclaimed {}", human_bytes(saved as u64));
    }
    if no_gain > 0 {
        println!("{no_gain} file(s) already optimal - originals kept.");
    }
    if failed > 0 {
        eprintln!("{failed} file(s) failed.");
        1
    } else {
        0
    }
}

fn cli_benchmark(
    input: &Path,
    out_dir: &Path,
    mode: bench::BenchMode,
    cq: u32,
    scale: ScalePolicy,
    keep_subs: bool,
    dry_run: bool,
) -> i32 {
    println!("HW: {}", hw::caps().summary());
    let inputs = bench::collect_inputs(input);
    if inputs.is_empty() {
        if shrinkr_core::images::is_shrinkable_image(input) {
            eprintln!(
                "benchmark is video-only — {} is a still image (images don't run the x264/NVENC matrix)",
                input.display()
            );
        } else {
            eprintln!("no media files under {}", input.display());
        }
        return 1;
    }
    println!("{} input(s), cq={}, dry_run={}", inputs.len(), cq, dry_run);
    let _ = std::fs::create_dir_all(out_dir);
    let mut all: Vec<bench::BenchRow> = vec![];
    for p in &inputs {
        let m = match probe_file(p) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("skip {}: {:#}", p.display(), e);
                continue;
            }
        };
        println!(
            "\n== {} ({} {}, {:.1} Mbps?) ==",
            p.display(),
            m.vcodec,
            m.res_label(),
            pipeline::effective_vbitrate(&m)
                .map(|b| b as f64 / 1e6)
                .unwrap_or(-1.0)
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let rows = bench::run_on_file(
            &m,
            out_dir,
            cq,
            scale,
            keep_subs,
            mode,
            dry_run,
            &cancel,
            &|s| println!("  {}", s),
        );
        for r in &rows {
            println!(
                "  {:12} {:10}/{:5} out={:>10} {:5.0}% {:6.0}s {:6.0}fps {:5.2}x gpu={}/{}% {}",
                r.tag,
                r.encoder,
                r.preset,
                if r.out_bytes > 0 {
                    human_bytes(r.out_bytes as u64)
                } else {
                    "-".into()
                },
                r.ratio * 100.0,
                r.elapsed_s,
                r.avg_fps,
                r.realtime,
                r.gpu_avg,
                r.gpu_max,
                r.status
            );
        }
        if !dry_run {
            if let Some(rec) = bench::recommend(&rows) {
                println!("  recommended: {}", rec);
            }
        }
        all.extend(rows);
    }
    if !dry_run {
        let csv = out_dir.join("benchmark.csv");
        if bench::write_csv(&csv, &all).is_ok() {
            println!("\nCSV: {}", csv.display());
        }
    }
    0
}

fn main() {
    std::process::exit(parse_cli());
}
