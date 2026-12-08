//! The FFmpeg merge and M4B export engine.
//!
//! A line-for-line port of `wav_merger/wav_merge_engine.py`: same command lines,
//! same argument order, same filter chains, same log messages and tags, same
//! progress percentages. Python never loads PCM into memory and neither does this:
//! FFmpeg reads and writes on disk.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use crate::wavinfo::secs_to_hms;

// ══════════════════════════════════════════════════════════════════
//  OPTIONS AND INPUTS
// ══════════════════════════════════════════════════════════════════

/// Python's merge options dict, one field per key.
#[derive(Clone, Debug)]
pub struct MergeOptions {
    pub tgt_framerate: u32,
    pub tgt_channels: u32,
    pub tgt_sampwidth: u32,
    pub auto_convert: bool,
    pub normalize_master: bool,
    pub trim_silence: bool,
    pub trim_threshold_db: i64,
    /// Carried for parity with the Python options dict; the engine never reads it
    /// there either (the web UI sends it, nothing uses it).
    #[allow(dead_code)]
    pub headroom_db: f64,
    pub gain_db: f64,
    pub fade_in_ms: u32,
    pub fade_out_ms: u32,
    pub silence_ms: u32,
    pub crossfade_ms: u32,
    pub acx_master: bool,
    pub speed: f64,
}

impl Default for MergeOptions {
    /// The web UI's defaults: ACX on, auto-convert on, everything else off.
    fn default() -> Self {
        MergeOptions {
            tgt_framerate: 44100,
            tgt_channels: 2,
            tgt_sampwidth: 2,
            auto_convert: true,
            normalize_master: false,
            trim_silence: false,
            trim_threshold_db: -55,
            headroom_db: -1.0,
            gain_db: 0.0,
            fade_in_ms: 0,
            fade_out_ms: 0,
            silence_ms: 0,
            crossfade_ms: 0,
            acx_master: true,
            speed: 1.0,
        }
    }
}

/// One input track, as the engine needs it.
#[derive(Clone, Debug, Default)]
pub struct Input {
    pub name: String,
    pub path: String,
    pub duration: f64,
    pub channels: u16,
    pub sampwidth: u16,
    pub framerate: u32,
}

/// What `do_merge` reports per input, as Python's track stats dict.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct TrackStat {
    pub name: String,
    pub duration: f64,
    pub peak_db: f64,
    pub rms_db: f64,
}

/// A chapter marker: title, start and end in milliseconds.
pub type Chapter = (String, i64, i64);

// ══════════════════════════════════════════════════════════════════
//  FFMPEG LOOKUP AND SMALL HELPERS
// ══════════════════════════════════════════════════════════════════

/// `<repo>/wav_merger/tools/ffmpeg/bin/ffmpeg`, else `ffmpeg` from PATH.
pub fn find_ffmpeg(root: &Path) -> Option<String> {
    let local = root.join("wav_merger/tools/ffmpeg/bin/ffmpeg");
    if local.is_file() && is_executable(&local) {
        return Some(local.to_string_lossy().to_string());
    }
    which("ffmpeg")
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() && is_executable(&candidate) {
            return Some(candidate.to_string_lossy().to_string());
        }
    }
    None
}

pub fn channel_layout(channels: u32) -> &'static str {
    if channels == 1 {
        "mono"
    } else {
        "stereo"
    }
}

/// Sample width in bytes to an FFmpeg PCM codec name.
pub fn target_codec(sampwidth: u32) -> Result<&'static str, String> {
    match sampwidth {
        1 => Ok("pcm_u8"),
        2 => Ok("pcm_s16le"),
        3 => Ok("pcm_s24le"),
        4 => Ok("pcm_s32le"),
        other => Err(format!("Unsupported target sample width: {} bytes", other)),
    }
}

/// `-ar … -ac … -c:a … -rf64 auto <out>`
pub fn output_args(options: &MergeOptions, output_path: &str) -> Result<Vec<String>, String> {
    let mut args: Vec<String> = Vec::new();
    args.push("-ar".into());
    args.push(options.tgt_framerate.to_string());
    args.push("-ac".into());
    args.push(options.tgt_channels.to_string());
    args.push("-c:a".into());
    args.push(target_codec(options.tgt_sampwidth)?.into());
    args.push("-rf64".into());
    args.push("auto".into());
    args.push(output_path.to_string());
    Ok(args)
}

/// `atempo` only accepts 0.5–2.0, so the chain is split like Python's
/// `_build_atempo_chain`; within 1% of 1.0 there is no chain at all.
pub fn build_atempo_chain(speed: f64) -> Vec<String> {
    let speed = if speed == 0.0 { 1.0 } else { speed };
    if (speed - 1.0).abs() <= 0.01 {
        return Vec::new();
    }
    let mut chain = Vec::new();
    let mut r = speed;
    while r < 0.5 {
        chain.push("atempo=0.5".to_string());
        r /= 0.5;
    }
    while r > 2.0 {
        chain.push("atempo=2.0".to_string());
        r /= 2.0;
    }
    chain.push(format!("atempo={:.4}", r));
    chain
}

/// `_base_filters`: atempo, silence trim, ACX prep, gain, fades.
pub fn base_filters(options: &MergeOptions, total_dur: f64, include_master_prep: bool) -> Vec<String> {
    let mut filters: Vec<String> = Vec::new();
    filters.extend(build_atempo_chain(options.speed));

    if options.trim_silence {
        filters.push(format!(
            "silenceremove=start_periods=1:start_duration=0.10:start_threshold={}dB:\
             stop_periods=1:stop_duration=0.10:stop_threshold={}dB",
            options.trim_threshold_db, options.trim_threshold_db
        ));
    }

    if include_master_prep && options.acx_master {
        filters.push("highpass=f=80".to_string());
        filters.push("acompressor=threshold=-15dB:ratio=4:makeup=3".to_string());
    }

    let gain = options.gain_db;
    if gain.abs() > 0.01 {
        filters.push(format!("volume={:.4}dB", gain));
    }

    let speed = if options.speed == 0.0 { 1.0 } else { options.speed };
    let duration_after_speed = if speed > 0.0 { total_dur / speed } else { total_dur };
    let fade_in = options.fade_in_ms as f64 / 1000.0;
    let fade_out = options.fade_out_ms as f64 / 1000.0;
    if fade_in > 0.0 {
        filters.push(format!("afade=t=in:st=0:d={:.3}", fade_in));
    }
    if fade_out > 0.0 && duration_after_speed > 0.0 {
        let start = (duration_after_speed - fade_out).max(0.0);
        filters.push(format!("afade=t=out:st={:.3}:d={:.3}", start, fade_out));
    }
    filters
}

/// Absolute path with forward slashes and `'` escaped for the concat demuxer.
pub fn concat_escape(path: &str) -> String {
    let abs = absolute_path(path);
    abs.replace('\\', "/").replace('\'', "'\\''")
}

fn absolute_path(path: &str) -> String {
    let p = Path::new(path);
    if p.is_absolute() {
        return path.to_string();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(p).to_string_lossy().to_string())
        .unwrap_or_else(|_| path.to_string())
}

/// A random 8 character token, like `tempfile.mkstemp` produces.
pub fn temp_token() -> String {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    (0..8)
        .map(|_| CHARS[fastrand::usize(..CHARS.len())] as char)
        .collect()
}

/// A fresh, empty temp file next to `final_path` (same filesystem, so the rename
/// at the end is atomic). Python: `_temp_path_near`.
pub fn temp_path_near(final_path: &str, suffix: Option<&str>) -> Result<PathBuf, String> {
    let abs = PathBuf::from(absolute_path(final_path));
    let folder = abs.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
    let base = abs
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".to_string());
    let ext = abs
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let suffix = match suffix {
        Some(s) => s.to_string(),
        None => format!(".tmp{}", if ext.is_empty() { ".wav".to_string() } else { ext }),
    };
    // A name that is free right now; the file itself is created by whoever writes
    // it, so a merge that fails early leaves nothing behind.
    for _ in 0..32 {
        let path = folder.join(format!(".{}.{}{}", base, temp_token(), suffix));
        if !path.exists() {
            return Ok(path);
        }
    }
    Err(format!(
        "Could not find a free temporary file name in {}",
        folder.display()
    ))
}

fn atomic_replace(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    std::fs::rename(src, dst).map_err(|e| e.to_string())
}

fn cleanup(paths: &[Option<PathBuf>]) {
    for path in paths.iter().flatten() {
        let _ = std::fs::remove_file(path);
    }
}

// ══════════════════════════════════════════════════════════════════
//  COMMAND BUILDERS
// ══════════════════════════════════════════════════════════════════

/// `_build_concat_command`: concat demuxer plus the audio filter chain.
pub fn build_concat_command(
    ffmpeg: &str,
    concat_list_path: &str,
    output_path: &str,
    options: &MergeOptions,
    filters: &[String],
) -> Result<Vec<String>, String> {
    let mut cmd: Vec<String> = vec![
        ffmpeg.into(),
        "-y".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        concat_list_path.into(),
    ];
    if !filters.is_empty() {
        cmd.push("-af".into());
        cmd.push(filters.join(","));
    }
    cmd.extend(output_args(options, output_path)?);
    Ok(cmd)
}

/// `_build_crossfade_command`: aresample/aformat per input, then acrossfade.
pub fn build_crossfade_command(
    ffmpeg: &str,
    inputs: &[Input],
    output_path: &str,
    options: &MergeOptions,
    filters: &[String],
) -> Result<Vec<String>, String> {
    let xfade_s = options.crossfade_ms as f64 / 1000.0;
    if inputs.len() < 2 || xfade_s <= 0.0 {
        return Err("Crossfade requires at least 2 files and a positive duration.".into());
    }
    let mut cmd: Vec<String> = vec![ffmpeg.into(), "-y".into()];
    for input in inputs {
        cmd.push("-i".into());
        cmd.push(input.path.clone());
    }

    let rate = options.tgt_framerate;
    let layout = channel_layout(options.tgt_channels);
    let mut parts: Vec<String> = Vec::new();
    for index in 0..inputs.len() {
        parts.push(format!(
            "[{}:a]aresample={},aformat=channel_layouts={}[a{}]",
            index, rate, layout, index
        ));
    }
    let mut previous = "[a0]".to_string();
    for index in 1..inputs.len() {
        let out_label = format!("[xf{}]", index);
        parts.push(format!(
            "{}[a{}]acrossfade=d={:.3}:c1=tri:c2=tri{}",
            previous, index, xfade_s, out_label
        ));
        previous = out_label;
    }
    let mut final_label = previous;
    if !filters.is_empty() {
        parts.push(format!("{}{}[out]", final_label, filters.join(",")));
        final_label = "[out]".to_string();
    }
    cmd.push("-filter_complex".into());
    cmd.push(parts.join(";"));
    cmd.push("-map".into());
    cmd.push(final_label);
    cmd.extend(output_args(options, output_path)?);
    Ok(cmd)
}

/// `_create_silence_wav`'s command: anullsrc of exactly `duration_s`.
pub fn silence_command(
    ffmpeg: &str,
    duration_s: f64,
    options: &MergeOptions,
    path: &str,
) -> Result<Vec<String>, String> {
    let mut cmd: Vec<String> = vec![
        ffmpeg.into(),
        "-hide_banner".into(),
        "-nostats".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!(
            "anullsrc=r={}:cl={}",
            options.tgt_framerate,
            channel_layout(options.tgt_channels)
        ),
        "-t".into(),
        format!("{:.3}", duration_s),
    ];
    cmd.extend(output_args(options, path)?);
    Ok(cmd)
}

/// (integrated loudness, LRA, true peak) — integers in Python.
pub fn loudnorm_targets(acx: bool) -> (i32, i32, &'static str) {
    if acx {
        (-20, 11, "-3")
    } else {
        (-23, 11, "-1.5")
    }
}

/// Pass 1: measure loudness, print the JSON block on stderr.
pub fn loudnorm_analysis_command(ffmpeg: &str, input_path: &str, acx: bool) -> Vec<String> {
    let (target_i, target_lra, target_tp) = loudnorm_targets(acx);
    let analysis_filter = format!(
        "loudnorm=I={}:LRA={}:TP={}:print_format=json",
        target_i, target_lra, target_tp
    );
    vec![
        ffmpeg.into(),
        "-y".into(),
        "-i".into(),
        input_path.into(),
        "-af".into(),
        analysis_filter,
        "-f".into(),
        "null".into(),
        "-".into(),
    ]
}

/// Pass 2: apply the measured values.
pub fn loudnorm_apply_command(
    ffmpeg: &str,
    input_path: &str,
    output_path: &str,
    options: &MergeOptions,
    measured: &Loudnorm,
) -> Result<Vec<String>, String> {
    let (target_i, target_lra, target_tp) = loudnorm_targets(options.acx_master);
    let final_filter = format!(
        "loudnorm=I={}:LRA={}:TP={}:measured_I={}:measured_TP={}:measured_LRA={}:\
         measured_thresh={}:offset={}:linear=true:print_format=summary",
        target_i,
        target_lra,
        target_tp,
        measured.input_i,
        measured.input_tp,
        measured.input_lra,
        measured.input_thresh,
        measured.target_offset
    );
    let mut cmd: Vec<String> = vec![
        ffmpeg.into(),
        "-y".into(),
        "-i".into(),
        input_path.into(),
        "-af".into(),
        final_filter,
    ];
    cmd.extend(output_args(options, output_path)?);
    Ok(cmd)
}

// ── Steps ─────────────────────────────────────────────────────────
//
// do_merge reports one percentage for the whole WAV. These are its slices:
// conversions 5–12, join 12–70 (12–98 without loudness), measure 70–82,
// master 82–98. merge_step turns that back into (step, % within the step).

pub const CONVERT_RANGE: (f64, f64) = (5.0, 12.0);

/// The slice of the convert step that conversion `done` of `count` fills.
pub fn convert_range(done: usize, count: usize) -> (f64, f64) {
    let (lo, hi) = CONVERT_RANGE;
    let width = (hi - lo) / count.max(1) as f64;
    (lo + width * done as f64, lo + width * (done + 1) as f64)
}

pub fn merge_step(pct: f64, has_convert: bool, do_loudnorm: bool) -> (&'static str, f64) {
    let within = |lo: f64, hi: f64| (((pct - lo) / (hi - lo)) * 100.0).clamp(0.0, 100.0);
    if pct < 12.0 {
        if has_convert {
            return ("convert", within(CONVERT_RANGE.0, CONVERT_RANGE.1));
        }
        return ("join", 0.0);
    }
    if !do_loudnorm {
        return ("join", within(12.0, 98.0));
    }
    if pct < 70.0 {
        ("join", within(12.0, 70.0))
    } else if pct < 82.0 {
        ("measure", within(70.0, 82.0))
    } else {
        ("master", within(82.0, 98.0))
    }
}

// ── Fast loudness measurement ─────────────────────────────────────
//
// loudnorm's own pass 1 resamples everything to 192 kHz on one core (~9x
// realtime). The EBU R128 meter gives the same integrated loudness, threshold
// and LRA at the file's own rate, and the true peak can be scanned in chunks on
// every core, so pass 1 runs ~10x faster. When the numbers say loudnorm would
// pick its linear mode anyway, pass 2 is the same plain gain, applied without
// loudnorm's 192 kHz round trip. Anything else falls back to the exact
// two-pass loudnorm.

/// Safety margin under the true-peak ceiling before the fast path is trusted:
/// the meter reports one decimal, loudnorm two.
pub const FAST_TP_MARGIN: f64 = 0.1;

/// Command 0 measures integrated loudness, threshold and LRA over the whole
/// file; the rest scan true peak over overlapping chunks, one per core.
/// `meta_path` (when given) receives the meter's running integrated loudness at full
/// precision; the summary only prints one decimal.
pub fn fast_measure_commands(
    ffmpeg: &str,
    input_path: &str,
    total_dur: f64,
    chunks: usize,
    meta_path: Option<&str>,
) -> Vec<Vec<String>> {
    let lead_filter = match meta_path {
        Some(meta) => format!(
            "ebur128=metadata=1:framelog=quiet,ametadata=mode=print:key=lavfi.r128.I:file={}",
            meta
        ),
        None => "ebur128=framelog=quiet".to_string(),
    };
    let mut cmds = vec![vec![
        ffmpeg.to_string(),
        "-hide_banner".into(),
        "-nostats".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-i".into(),
        input_path.into(),
        "-af".into(),
        lead_filter,
        "-f".into(),
        "null".into(),
        "-".into(),
    ]];
    let chunks = chunks.max(1);
    let size = total_dur / chunks as f64;
    for k in 0..chunks {
        // one second of overlap each side, so no inter-sample peak at a seam is missed
        let start = (k as f64 * size - 1.0).max(0.0);
        let mut cmd = vec![
            ffmpeg.to_string(),
            "-hide_banner".into(),
            "-nostats".into(),
            "-ss".into(),
            format!("{:.3}", start),
        ];
        if k + 1 < chunks {
            cmd.push("-t".into());
            cmd.push(format!("{:.3}", size + 2.0));
        }
        cmd.extend([
            "-i".into(),
            input_path.into(),
            "-af".into(),
            "ebur128=peak=true:framelog=quiet".into(),
            "-f".into(),
            "null".into(),
            "-".into(),
        ]);
        cmds.push(cmd);
    }
    cmds
}

/// What the EBU R128 meter printed in its last `Summary:` block.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct R128 {
    pub i: Option<f64>,
    pub thresh: Option<f64>,
    pub lra: Option<f64>,
    pub peak: Option<f64>,
}

pub fn parse_ebur128_summary(lines: &[String]) -> R128 {
    let start = lines.iter().rposition(|l| l.trim_start().starts_with("Summary:")).unwrap_or(0);
    let mut out = R128::default();
    let mut after_i = false;
    let value = |l: &str| -> Option<f64> { l.split(':').nth(1)?.split_whitespace().next()?.parse().ok() };
    for raw in &lines[start..] {
        let l = raw.trim();
        if l.starts_with("I:") {
            out.i = value(l);
            after_i = true;
        } else if l.starts_with("Threshold:") && after_i && out.thresh.is_none() {
            out.thresh = value(l);
        } else if l.starts_with("LRA:") {
            out.lra = value(l);
        } else if l.starts_with("Peak:") {
            out.peak = value(l);
        }
    }
    out
}

/// Where the full-precision loudness readings go: the cache folder, by a name that
/// needs no escaping inside a filter argument. None when the path would need it.
fn loudness_meta_path() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let dir = PathBuf::from(home).join(".cache/wav-forge");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("r128-{}-{}.txt", std::process::id(), temp_token()));
    let text = path.to_string_lossy();
    if text.chars().any(|c| ":,;'\\[]=\"".contains(c) || c.is_whitespace()) {
        return None;
    }
    Some(path)
}

/// The last `lavfi.r128.I=` value in the readings file (only its tail is read).
fn last_r128_i(path: &Path) -> Option<f64> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(4096))).ok()?;
    let mut tail = String::new();
    file.read_to_string(&mut tail).ok()?;
    tail.lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("lavfi.r128.I=")?.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > -70.0)
}

/// loudnorm's own test for linear mode (af_loudnorm.c), with a small margin under
/// the peak ceiling. Returns the gain in dB when a plain gain change is exactly what
/// loudnorm would do.
pub fn linear_gain(m: &R128, acx: bool) -> Option<f64> {
    let (target_i, target_lra, target_tp) = loudnorm_targets(acx);
    let target_tp: f64 = target_tp.parse().ok()?;
    let (i, thresh, lra, tp) = (m.i?, m.thresh?, m.lra?, m.peak?);
    if !(i.is_finite() && thresh.is_finite() && lra.is_finite() && tp.is_finite()) {
        return None;
    }
    // loudnorm refuses linear mode on these sentinel values too
    if tp >= 99.0 || thresh <= -70.0 || lra == 0.0 || i == 0.0 {
        return None;
    }
    let offset = target_i as f64 - i;
    if tp + offset <= target_tp - FAST_TP_MARGIN && lra <= target_lra as f64 {
        Some(offset)
    } else {
        None
    }
}

/// Pass 2 on the fast path: the gain loudnorm's linear mode would apply.
pub fn gain_apply_command(
    ffmpeg: &str,
    input_path: &str,
    output_path: &str,
    options: &MergeOptions,
    gain_db: f64,
) -> Result<Vec<String>, String> {
    let mut cmd: Vec<String> = vec![
        ffmpeg.into(),
        "-y".into(),
        "-i".into(),
        input_path.into(),
        "-af".into(),
        format!("volume={:.3}dB", gain_db),
    ];
    cmd.extend(output_args(options, output_path)?);
    Ok(cmd)
}

/// `export_m4b`'s encode command.
pub fn m4b_command(ffmpeg: &str, wav_path: &str, meta_path: &str, bitrate: u32, out: &str) -> Vec<String> {
    vec![
        ffmpeg.into(),
        "-y".into(),
        "-i".into(),
        wav_path.into(),
        "-i".into(),
        meta_path.into(),
        "-map_metadata".into(),
        "1".into(),
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        format!("{}k", bitrate),
        "-movflags".into(),
        "+faststart".into(),
        out.into(),
    ]
}

// ══════════════════════════════════════════════════════════════════
//  PARSERS
// ══════════════════════════════════════════════════════════════════

#[derive(Clone, Debug, Default)]
pub struct Loudnorm {
    /// Kept as text: Python inserts the JSON value straight into the filter string.
    pub input_i: String,
    pub input_tp: String,
    pub input_lra: String,
    pub input_thresh: String,
    pub target_offset: String,
}

/// The JSON scalar as Python would print it: strings as they are, numbers as text.
fn as_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// `_parse_loudnorm_json`: the last JSON object in stderr that has all the values.
pub fn parse_loudnorm_json(text: &str) -> Result<Loudnorm, String> {
    let bytes = text.as_bytes();
    let mut candidates: Vec<String> = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, b) in bytes.iter().enumerate() {
        match b {
            b'{' => {
                if depth == 0 {
                    start = i;
                }
                depth += 1;
            }
            b'}' => {
                if depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        candidates.push(text[start..=i].to_string());
                    }
                }
            }
            _ => {}
        }
    }
    if candidates.is_empty() {
        return Err("Could not parse loudnorm analysis output".into());
    }
    let data: serde_json::Value =
        serde_json::from_str(candidates.last().unwrap()).map_err(|_| "Could not parse loudnorm analysis output".to_string())?;
    let get = |key: &str| as_text(&data[key]);
    let input_i = get("input_i");
    let input_tp = get("input_tp");
    let input_lra = get("input_lra");
    let input_thresh = get("input_thresh");
    let target_offset = get("target_offset");
    let mut missing = Vec::new();
    for (name, value) in [
        ("input_i", &input_i),
        ("input_tp", &input_tp),
        ("input_lra", &input_lra),
        ("input_thresh", &input_thresh),
        ("target_offset", &target_offset),
    ] {
        if value.is_none() {
            missing.push(name);
        }
    }
    if !missing.is_empty() {
        return Err(format!("Missing loudnorm values: {}", missing.join(", ")));
    }
    Ok(Loudnorm {
        input_i: input_i.unwrap(),
        input_tp: input_tp.unwrap(),
        input_lra: input_lra.unwrap(),
        input_thresh: input_thresh.unwrap(),
        target_offset: target_offset.unwrap(),
    })
}

/// One `-progress` key/value line, turned into the numbers the UI shows.
#[derive(Default, Debug)]
pub struct ProgressState {
    values: std::collections::HashMap<String, String>,
}

impl ProgressState {
    pub fn feed_line(&mut self, line: &str) -> Option<(Option<f64>, Option<f64>, Option<f64>)> {
        let line = line.trim();
        if line.is_empty() || !line.contains('=') {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        self.values.insert(key.to_string(), value.to_string());

        let elapsed = self
            .values
            .get("out_time_us")
            .and_then(|v| v.parse::<i64>().ok())
            .map(|us| us as f64 / 1_000_000.0)
            .or_else(|| {
                self.values
                    .get("out_time_ms")
                    .and_then(|v| v.parse::<i64>().ok())
                    .map(|us| us as f64 / 1_000_000.0)
            })
            .or_else(|| {
                self.values
                    .get("out_time")
                    .and_then(|v| parse_hms_time(v))
            });
        let speed = self
            .values
            .get("speed")
            .and_then(|v| v.trim_end_matches('x').trim().parse::<f64>().ok());
        let size_mb = self
            .values
            .get("total_size")
            .and_then(|v| v.parse::<i64>().ok())
            .map(|b| b as f64 / (1024.0 * 1024.0));
        Some((elapsed, speed, size_mb))
    }

    pub fn finished(&self) -> bool {
        self.values.get("progress").map(|v| v == "end").unwrap_or(false)
    }
}

/// `time=00:01:02.50` → 62.5
fn parse_hms_time(value: &str) -> Option<f64> {
    let mut it = value.trim().split(':');
    let h: f64 = it.next()?.parse().ok()?;
    let m: f64 = it.next()?.parse().ok()?;
    let s: f64 = it.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + s)
}

/// The percentage Python's `_run_ffmpeg_live` reports for a given elapsed time.
pub fn progress_pct(elapsed: f64, total: f64, pct: (f64, f64)) -> f64 {
    if total <= 0.0 {
        return pct.0;
    }
    pct.0 + ((elapsed / total) * (pct.1 - pct.0)).min(pct.1 - pct.0)
}

// ══════════════════════════════════════════════════════════════════
//  RUNNING FFMPEG
// ══════════════════════════════════════════════════════════════════

pub type ProgressCb<'a> = &'a mut dyn FnMut(f64, Option<f64>, Option<f64>, Option<f64>, Option<f64>);
pub type LogCb<'a> = &'a mut dyn FnMut(&str, &str);

/// Anything that can run an FFmpeg command line. The real one spawns it; the tests
/// record the arguments and answer as if it had succeeded.
pub trait Runner {
    fn execute(
        &mut self,
        cmd: &[String],
        total: f64,
        pct: (f64, f64),
        want_stderr: bool,
        progress: ProgressCb,
        log: LogCb,
        cancel: Option<&AtomicBool>,
    ) -> (i32, Vec<String>);

    fn quiet(&mut self, cmd: &[String]) -> Result<(), String>;

    /// Runs `cmds` side by side and returns each one's (exit code, stderr lines).
    /// `cmds[0]` leads: it drives the progress bar and takes the longest. The
    /// default runs them one after another, which is what the test runners want.
    #[allow(clippy::too_many_arguments)]
    fn execute_parallel(
        &mut self,
        cmds: &[Vec<String>],
        total: f64,
        pct: (f64, f64),
        progress: ProgressCb,
        log: LogCb,
        cancel: Option<&AtomicBool>,
    ) -> Vec<(i32, Vec<String>)> {
        let mut out = Vec::new();
        for (index, cmd) in cmds.iter().enumerate() {
            let (t, p) = if index == 0 { (total, pct) } else { (0.0, (pct.1, pct.1)) };
            out.push(self.execute(cmd, t, p, true, progress, log, cancel));
            if is_cancelled(cancel) {
                break;
            }
        }
        out
    }
}

/// Spawns FFmpeg for real, streams `-progress` from stdout, honours cancel within
/// ~50 ms.
pub struct RealRunner;

impl Runner for RealRunner {
    fn execute(
        &mut self,
        cmd: &[String],
        total: f64,
        pct: (f64, f64),
        want_stderr: bool,
        progress: ProgressCb,
        log: LogCb,
        cancel: Option<&AtomicBool>,
    ) -> (i32, Vec<String>) {
        let mut child = match Command::new(&cmd[0])
            .args(&cmd[1..])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => return (-1, vec![e.to_string()]),
        };

        let stdout = child.stdout.take();
        let (tx, rx) = mpsc::channel::<String>();
        if let Some(out) = stdout {
            std::thread::spawn(move || {
                let reader = BufReader::new(out);
                for line in reader.lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
        }

        let stderr_handle = if want_stderr {
            child.stderr.take().map(|err| {
                std::thread::spawn(move || {
                    let mut buf = String::new();
                    let mut reader = BufReader::new(err);
                    let _ = reader.read_to_string(&mut buf);
                    buf
                })
            })
        } else {
            // Drain it even when it is not wanted, so FFmpeg never blocks on a full pipe.
            child.stderr.take().map(|mut err| {
                std::thread::spawn(move || {
                    let mut sink = Vec::new();
                    let _ = err.read_to_end(&mut sink);
                    String::new()
                })
            })
        };

        let mut state = ProgressState::default();
        let mut cancelled = false;
        loop {
            if let Some(flag) = cancel {
                if flag.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    cancelled = true;
                    break;
                }
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(line) => {
                    if let Some((elapsed, speed, size_mb)) = state.feed_line(&line) {
                        if let Some(elapsed) = elapsed {
                            if total > 0.0 {
                                progress(
                                    progress_pct(elapsed, total, pct),
                                    Some(elapsed),
                                    Some(total),
                                    speed,
                                    size_mb,
                                );
                            }
                        }
                    }
                    if state.finished() {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Ok(Some(_)) = child.try_wait() {
                        // give the reader a moment to flush what is left
                        for line in rx.try_iter() {
                            let _ = state.feed_line(&line);
                        }
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        let status = child.wait();
        let code = if cancelled {
            -1
        } else {
            status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1)
        };
        let stderr_text = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let stderr_lines: Vec<String> = stderr_text
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        for line in &stderr_lines {
            let lower = line.to_lowercase();
            if ["error", "invalid", "no such", "failed"]
                .iter()
                .any(|k| lower.contains(k))
            {
                log(&format!("  ffmpeg: {}", line), "warning");
            }
        }
        (code, stderr_lines)
    }

    fn quiet(&mut self, cmd: &[String]) -> Result<(), String> {
        let output = Command::new(&cmd[0])
            .args(&cmd[1..])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| e.to_string())?;
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).to_string())
        }
    }

    fn execute_parallel(
        &mut self,
        cmds: &[Vec<String>],
        total: f64,
        pct: (f64, f64),
        progress: ProgressCb,
        log: LogCb,
        cancel: Option<&AtomicBool>,
    ) -> Vec<(i32, Vec<String>)> {
        if cmds.is_empty() {
            return Vec::new();
        }
        // Start the side jobs first, each collecting its own stderr.
        let mut side: Vec<Option<(std::process::Child, std::thread::JoinHandle<String>)>> = Vec::new();
        for cmd in &cmds[1..] {
            let spawned = Command::new(&cmd[0])
                .args(&cmd[1..])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn();
            side.push(spawned.ok().and_then(|mut child| {
                let err = child.stderr.take()?;
                let reader = std::thread::spawn(move || {
                    let mut buf = String::new();
                    let _ = BufReader::new(err).read_to_string(&mut buf);
                    buf
                });
                Some((child, reader))
            }));
        }

        // The lead runs here with live progress and cancel.
        let lead = self.execute(&cmds[0], total, pct, true, progress, log, cancel);

        let mut out = vec![lead];
        for job in side {
            let Some((mut child, reader)) = job else {
                out.push((-1, vec!["could not start ffmpeg".into()]));
                continue;
            };
            let code = loop {
                if is_cancelled(cancel) {
                    let _ = child.kill();
                    let _ = child.wait();
                    break -1;
                }
                match child.try_wait() {
                    Ok(Some(status)) => break status.code().unwrap_or(-1),
                    Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                    Err(_) => break -1,
                }
            };
            let text = reader.join().unwrap_or_default();
            let lines = text
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            out.push((code, lines));
        }
        out
    }
}

// ══════════════════════════════════════════════════════════════════
//  PREFLIGHT
// ══════════════════════════════════════════════════════════════════

enum MergeError {
    FfmpegMissing,
    Message(String),
}

impl From<String> for MergeError {
    fn from(value: String) -> Self {
        MergeError::Message(value)
    }
}

fn free_space(path: &Path) -> u64 {
    // statvfs without a crate: the libc call is stable and one line.
    extern "C" {
        fn statvfs(path: *const std::os::raw::c_char, buf: *mut StatVfs) -> std::os::raw::c_int;
    }
    #[repr(C)]
    struct StatVfs {
        f_bsize: u64,
        f_frsize: u64,
        f_blocks: u64,
        f_bfree: u64,
        f_bavail: u64,
        f_files: u64,
        f_ffree: u64,
        f_favail: u64,
        f_fsid: u64,
        f_flag: u64,
        f_namemax: u64,
        spare: [u64; 6],
    }
    let Ok(c_path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else {
        return u64::MAX;
    };
    let mut buf = StatVfs {
        f_bsize: 0,
        f_frsize: 0,
        f_blocks: 0,
        f_bfree: 0,
        f_bavail: 0,
        f_files: 0,
        f_ffree: 0,
        f_favail: 0,
        f_fsid: 0,
        f_flag: 0,
        f_namemax: 0,
        spare: [0; 6],
    };
    let rc = unsafe { statvfs(c_path.as_ptr(), &mut buf) };
    if rc != 0 {
        return u64::MAX;
    }
    buf.f_bavail.saturating_mul(buf.f_frsize)
}

fn preflight_merge(
    ffmpeg: Option<&str>,
    inputs: &[Input],
    output_path: &str,
    options: &MergeOptions,
    log: LogCb,
) -> Result<(), MergeError> {
    if ffmpeg.is_none() {
        return Err(MergeError::FfmpegMissing);
    }
    if inputs.is_empty() {
        return Err(MergeError::Message("No files to merge".into()));
    }

    let out_dir = Path::new(&absolute_path(output_path))
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&out_dir).map_err(|e| {
        MergeError::Message(format!(
            "Could not create the output folder {}: {}",
            out_dir.display(),
            e
        ))
    })?;
    let writable = std::fs::metadata(&out_dir)
        .map(|m| !m.permissions().readonly())
        .unwrap_or(false);
    if !writable {
        return Err(MergeError::Message(format!(
            "Output folder is not writable: {}",
            out_dir.display()
        )));
    }

    let ext = Path::new(output_path)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    if !ext.is_empty() && ext != ".wav" {
        log(
            &format!(
                "Output extension is {}; WAV output is recommended for the merge stage.",
                ext
            ),
            "warning",
        );
    }

    let target = (
        options.tgt_channels,
        options.tgt_sampwidth,
        options.tgt_framerate,
    );
    let speed = if options.speed == 0.0 { 1.0 } else { options.speed };
    if speed <= 0.0 {
        return Err(MergeError::Message("Speed must be greater than 0.".into()));
    }

    let output_abs = absolute_path(output_path);
    for input in inputs {
        let path = Path::new(&input.path);
        // A5: never overwrite a chapter with the output.
        if absolute_path(&input.path) == output_abs {
            return Err(MergeError::Message(format!(
                "The output would overwrite {}, one of the chapters. Pick another name.",
                input.name
            )));
        }
        // B3: the concat demuxer's file list is line based.
        if input.path.contains('\n') || input.path.contains('\r') {
            return Err(MergeError::Message(format!(
                "{} has a line break in its name, which the file list cannot represent. Rename it.",
                input.name
            )));
        }
        if input.path.is_empty() || !path.exists() {
            return Err(MergeError::Message(format!(
                "Input file not found: {}",
                input.path
            )));
        }
        if std::fs::File::open(path).is_err() {
            return Err(MergeError::Message(format!(
                "Input file is not readable: {}",
                input.path
            )));
        }
        if !options.auto_convert {
            let actual = (
                input.channels as u32,
                input.sampwidth as u32,
                input.framerate,
            );
            if actual != target {
                return Err(MergeError::Message(format!(
                    "{} does not match target format. Enable Auto-Convert.",
                    input.name
                )));
            }
        }
    }

    if options.silence_ms > 0 && options.crossfade_ms > 0 {
        log(
            "Crossfade enabled; silence gaps will be skipped.",
            "warning",
        );
    }
    let xfade_s = options.crossfade_ms as f64 / 1000.0;
    if xfade_s > 0.0 && inputs.len() > 1 {
        let shortest = inputs
            .iter()
            .map(|i| i.duration.max(0.0))
            .fold(f64::INFINITY, f64::min);
        if shortest > 0.0 && xfade_s >= shortest {
            return Err(MergeError::Message(format!(
                "Crossfade ({:.2}s) must be shorter than the shortest track ({:.2}s).",
                xfade_s, shortest
            )));
        }
    }

    let total_dur: f64 = inputs.iter().map(|i| i.duration).sum();
    let estimated_bytes = total_dur
        * options.tgt_framerate as f64
        * options.tgt_channels as f64
        * options.tgt_sampwidth as f64;
    let free = free_space(&out_dir);
    if estimated_bytes > 0.0 && (free as f64) < estimated_bytes * 1.25 {
        log(
            &format!(
                "Low disk space: estimated WAV is {:.2} GB, free is {:.2} GB.",
                estimated_bytes / (1024f64.powi(3)),
                free as f64 / (1024f64.powi(3))
            ),
            "warning",
        );
    }
    Ok(())
}

// ══════════════════════════════════════════════════════════════════
//  MERGE
// ══════════════════════════════════════════════════════════════════

fn call_status(status: &mut Option<&mut dyn FnMut(&str)>, text: &str) {
    if let Some(cb) = status.as_mut() {
        cb(text);
    }
}

fn run_live(
    runner: &mut dyn Runner,
    cmd: &[String],
    total: f64,
    pct: (f64, f64),
    progress: ProgressCb,
    log: LogCb,
    cancel: Option<&AtomicBool>,
) -> (i32, Vec<String>) {
    let mut run_cmd: Vec<String> = vec![
        cmd[0].clone(),
        "-hide_banner".into(),
        "-nostats".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
    ];
    run_cmd.extend(cmd[1..].iter().cloned());
    runner.execute(&run_cmd, total, pct, false, progress, log, cancel)
}

fn run_capture_live(
    runner: &mut dyn Runner,
    cmd: &[String],
    total: f64,
    pct: (f64, f64),
    progress: ProgressCb,
    log: LogCb,
    cancel: Option<&AtomicBool>,
) -> (i32, Vec<String>) {
    let mut run_cmd: Vec<String> = vec![
        cmd[0].clone(),
        "-hide_banner".into(),
        "-nostats".into(),
        "-progress".into(),
        "pipe:1".into(),
    ];
    run_cmd.extend(cmd[1..].iter().cloned());
    runner.execute(&run_cmd, total, pct, true, progress, log, cancel)
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false)
}

/// The (framerate, channels, sampwidth) most of the inputs already have. Ties go
/// to the one that appears first. The concat demuxer needs a single format, so
/// anything else is converted to this one first.
pub fn base_format(inputs: &[Input]) -> (u32, u32, u32) {
    let mut counts: Vec<((u32, u32, u32), usize)> = Vec::new();
    for input in inputs {
        let format = (input.framerate, input.channels as u32, input.sampwidth as u32);
        match counts.iter_mut().find(|(seen, _)| *seen == format) {
            Some((_, count)) => *count += 1,
            None => counts.push((format, 1)),
        }
    }
    let mut best = (0, 0, 0);
    let mut best_count = 0;
    for (format, count) in counts {
        if count > best_count {
            best = format;
            best_count = count;
        }
    }
    best
}

fn format_rate(rate: u32) -> String {
    if rate % 1000 == 0 {
        format!("{}k", rate / 1000)
    } else {
        format!("{:.1}k", rate as f64 / 1000.0)
    }
}

fn format_channels(channels: u32) -> String {
    match channels {
        1 => "mono".to_string(),
        2 => "stereo".to_string(),
        other => format!("{}ch", other),
    }
}

/// Resample one input to the base format, through the Runner so a stop kills it.
#[allow(clippy::too_many_arguments)]
fn convert_input(
    runner: &mut dyn Runner,
    ffmpeg: &str,
    input: &Input,
    base: (u32, u32, u32),
    temp: &str,
    pct: (f64, f64),
    progress: ProgressCb,
    log: LogCb,
    cancel: Option<&AtomicBool>,
) -> Result<(), MergeError> {
    let cmd: Vec<String> = vec![
        ffmpeg.to_string(),
        // temp_path_near already created the file
        "-y".into(),
        "-i".into(),
        input.path.clone(),
        "-ar".into(),
        base.0.to_string(),
        "-ac".into(),
        base.1.to_string(),
        "-c:a".into(),
        target_codec(base.2)?.to_string(),
        "-rf64".into(),
        "auto".into(),
        temp.to_string(),
    ];
    let (rc, err_lines) = run_capture_live(runner, &cmd, input.duration, pct, progress, log, cancel);
    if is_cancelled(cancel) {
        return Ok(());
    }
    if rc != 0 {
        log(&format!("✗ Could not convert {}:", input.name), "error");
        for line in err_lines.iter().rev().take(8).collect::<Vec<_>>().into_iter().rev() {
            log(&format!("  {}", line), "muted");
        }
        return Err(MergeError::Message(format!(
            "Could not convert {} to the format of the other chapters.",
            input.name
        )));
    }
    Ok(())
}

/// `do_merge`: concat (or crossfade) into a temp file, optionally two-pass
/// loudnorm, then rename into place.
#[allow(clippy::too_many_arguments)]
pub fn do_merge(
    runner: &mut dyn Runner,
    ffmpeg: Option<&str>,
    inputs: &[Input],
    output_path: &str,
    options: &MergeOptions,
    progress: ProgressCb,
    log: LogCb,
    mut status: Option<&mut dyn FnMut(&str)>,
    cancel: Option<&AtomicBool>,
) -> (bool, String, Vec<TrackStat>) {
    let mut options = options.clone();
    let mut concat_list_path: Option<PathBuf> = None;
    let mut silence_path: Option<PathBuf> = None;
    let mut pre_master_path: Option<PathBuf> = None;
    let mut temp_output_path: Option<PathBuf> = None;
    let mut converted_paths: Vec<PathBuf> = Vec::new();

    if options.silence_ms > 0 && options.crossfade_ms > 0 {
        log("Crossfade enabled; silence gaps will be skipped.", "warning");
        options.silence_ms = 0;
    }

    let n = inputs.len();
    let out_dir = Path::new(&absolute_path(output_path))
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let total_dur: f64 = inputs.iter().map(|i| i.duration).sum();
    let gap_s = options.silence_ms as f64 / 1000.0;
    let xfade_s = options.crossfade_ms as f64 / 1000.0;
    let effective_dur = (total_dur + gap_s * (n.saturating_sub(1)) as f64
        - xfade_s * (n.saturating_sub(1)) as f64)
        .max(0.1);

    if let Err(e) = preflight_merge(ffmpeg, inputs, output_path, &options, log) {
        return match e {
            MergeError::FfmpegMissing => {
                log(
                    "✗ FFmpeg not found — install from https://ffmpeg.org/download.html",
                    "error",
                );
                (false, "FFmpeg not found".to_string(), Vec::new())
            }
            MergeError::Message(message) => {
                log(&format!("\n✗ ERROR: {}", message), "error");
                (false, message, Vec::new())
            }
        };
    }
    let ffmpeg = ffmpeg.unwrap();

    let result = (|| -> Result<(bool, String, Vec<TrackStat>), MergeError> {
        std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
        let concat = out_dir.join(format!("concat_{}.txt", temp_token()));
        std::fs::File::create(&concat).map_err(|e| e.to_string())?;
        concat_list_path = Some(concat.clone());

        log("Engine  : FFmpeg stream  (single engine, disk-to-disk)", "success");
        log(
            &format!(
                "Files   : {}  |  Total duration: ~{}",
                n,
                secs_to_hms(total_dur)
            ),
            "",
        );
        log(&format!("Output  : {}", output_path), "");
        log(
            &format!(
                "Format  : {} Hz  |  {} ch  |  {}-bit",
                options.tgt_framerate,
                options.tgt_channels,
                options.tgt_sampwidth * 8
            ),
            "",
        );
        log(&"─".repeat(52), "");

        call_status(&mut status, "Writing file list…");
        progress(5.0, None, None, None, None);

        // The concat demuxer cannot mix formats: bring every odd one to the format
        // most of the files already have, into a temp file next to the output.
        let base = base_format(inputs);
        let mut concat_paths: Vec<String> = inputs.iter().map(|i| i.path.clone()).collect();
        if options.auto_convert && options.crossfade_ms == 0 {
            let odd = inputs
                .iter()
                .filter(|i| (i.framerate, i.channels as u32, i.sampwidth as u32) != base)
                .count()
                .max(1);
            let mut done = 0usize;
            for (index, input) in inputs.iter().enumerate() {
                let format = (input.framerate, input.channels as u32, input.sampwidth as u32);
                if format == base {
                    continue;
                }
                log(
                    &format!(
                        "Converting {} ({} {}) to match the other chapters",
                        input.name,
                        format_rate(input.framerate),
                        format_channels(input.channels as u32)
                    ),
                    "info",
                );
                let temp = temp_path_near(output_path, Some(".tmp.wav"))?;
                convert_input(
                    runner,
                    ffmpeg,
                    input,
                    base,
                    &temp.to_string_lossy(),
                    convert_range(done, odd),
                    progress,
                    log,
                    cancel,
                )?;
                if is_cancelled(cancel) {
                    converted_paths.push(temp);
                    return Ok((false, "Cancelled".to_string(), Vec::new()));
                }
                converted_paths.push(temp.clone());
                concat_paths[index] = temp.to_string_lossy().to_string();
                done += 1;
            }
        }

        if gap_s > 0.0 {
            let silence = temp_path_near(
                &out_dir.join("silence.wav").to_string_lossy(),
                Some(".tmp.wav"),
            )?;
            // The gap has to be in the format the concat demuxer is reading.
            let gap_options = MergeOptions {
                tgt_framerate: base.0,
                tgt_channels: base.1,
                tgt_sampwidth: base.2,
                ..options.clone()
            };
            let cmd = silence_command(ffmpeg, gap_s, &gap_options, &silence.to_string_lossy())?;
            runner.quiet(&cmd).map_err(|e| MergeError::Message(e))?;
            silence_path = Some(silence.clone());
            log(&format!("Gap     : {:.2}s between tracks", gap_s), "muted");
        }

        {
            let mut list = String::new();
            for (index, input) in inputs.iter().enumerate() {
                list.push_str(&format!("file '{}'\n", concat_escape(&concat_paths[index])));
                log(&format!("  + {}", input.name), "muted");
                if let Some(silence) = silence_path.as_ref() {
                    if index < n - 1 {
                        list.push_str(&format!(
                            "file '{}'\n",
                            concat_escape(&silence.to_string_lossy())
                        ));
                    }
                }
            }
            let mut file = std::fs::File::create(&concat).map_err(|e| e.to_string())?;
            file.write_all(list.as_bytes()).map_err(|e| e.to_string())?;
        }

        progress(10.0, None, None, None, None);
        if is_cancelled(cancel) {
            return Ok((false, "Cancelled".to_string(), Vec::new()));
        }

        let speed = if options.speed == 0.0 { 1.0 } else { options.speed };
        let output_dur = (effective_dur / speed).max(0.1);
        let do_speed = (speed - 1.0).abs() > 0.01;
        let do_acx = options.acx_master;
        let do_loudnorm = do_acx || options.normalize_master;
        let filters = base_filters(&options, effective_dur, true);

        if do_speed {
            log(
                &format!("Speed    : {:.2}x  (pitch-preserving atempo chain)", speed),
                "muted",
            );
        }
        if do_acx {
            log(
                "ACX      : highpass → compressor → two-pass loudnorm -20 LUFS",
                "muted",
            );
        } else if options.normalize_master {
            log("Normalize: two-pass loudnorm -23 LUFS", "muted");
        }
        if options.trim_silence {
            log(
                &format!(
                    "Trim     : leading/trailing silence at {} dB",
                    options.trim_threshold_db
                ),
                "muted",
            );
        }
        if options.fade_in_ms > 0 || options.fade_out_ms > 0 {
            log(
                &format!(
                    "Fades    : in {}ms  |  out {}ms",
                    options.fade_in_ms, options.fade_out_ms
                ),
                "muted",
            );
        }

        let mut suffix = String::new();
        if do_speed {
            suffix.push_str(&format!("_{:.2}x", speed));
        }
        if do_acx {
            suffix.push_str("_ACX_Mastered");
        } else if options.normalize_master {
            suffix.push_str("_Normalized");
        }
        // The suffix marks a mastered render of the default name. Once the user has
        // picked their own name, the file has to be exactly that name.
        let default_stem = Path::new(output_path)
            .file_stem()
            .map(|s| s.to_string_lossy() == "merged_output")
            .unwrap_or(false);
        let final_output_path = if !suffix.is_empty() && default_stem {
            let path = Path::new(output_path);
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let ext = path
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            let parent = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
            parent
                .join(format!("{}{}{}", stem, suffix, ext))
                .to_string_lossy()
                .to_string()
        } else {
            output_path.to_string()
        };

        log(&format!("Final    : {}", final_output_path), "muted");
        log(&"─".repeat(52), "");

        let temp_out = temp_path_near(&final_output_path, None)?;
        temp_output_path = Some(temp_out.clone());
        let working_output_path = if do_loudnorm {
            let pre = temp_path_near(&final_output_path, None)?;
            pre_master_path = Some(pre.clone());
            pre
        } else {
            temp_out.clone()
        };

        let mut stage = "Merging".to_string();
        if do_acx {
            stage.push_str(" + ACX Master");
        }
        if do_speed {
            stage.push_str(&format!(" ({:.2}x speed)", speed));
        }
        if options.crossfade_ms > 0 {
            stage.push_str(&format!(" + {}ms crossfade", options.crossfade_ms));
        }
        call_status(&mut status, &format!("{}…", stage));
        log(&format!("Running FFmpeg ({})…", stage), "muted");

        let working_str = working_output_path.to_string_lossy().to_string();
        let cmd = if options.crossfade_ms > 0 {
            build_crossfade_command(ffmpeg, inputs, &working_str, &options, &filters)?
        } else {
            build_concat_command(
                ffmpeg,
                &concat.to_string_lossy(),
                &working_str,
                &options,
                &filters,
            )?
        };

        let (rc, err_lines) = run_live(
            runner,
            &cmd,
            output_dur,
            (12.0, if do_loudnorm { 70.0 } else { 98.0 }),
            progress,
            log,
            cancel,
        );

        if is_cancelled(cancel) {
            log("✗ Merge cancelled.", "warning");
            return Ok((false, "Cancelled".to_string(), Vec::new()));
        }
        if rc != 0 {
            log(&format!("✗ FFmpeg exited with code {}:", rc), "error");
            for line in err_lines.iter().rev().take(14).collect::<Vec<_>>().into_iter().rev() {
                log(&format!("  {}", line), "muted");
            }
            return Ok((false, err_lines.join("\n"), Vec::new()));
        }

        if do_loudnorm {
            let pre_master = pre_master_path
                .clone()
                .ok_or_else(|| MergeError::Message("No intermediate file for the loudnorm pass".into()))?;
            let (ok, message) = loudnorm_two_pass(
                runner,
                ffmpeg,
                &pre_master.to_string_lossy(),
                &temp_out.to_string_lossy(),
                &options,
                output_dur,
                progress,
                log,
                &mut status,
                cancel,
            );
            if is_cancelled(cancel) {
                log("✗ Merge cancelled.", "warning");
                return Ok((false, "Cancelled".to_string(), Vec::new()));
            }
            if !ok {
                return Ok((false, message, Vec::new()));
            }
        }

        call_status(&mut status, "Finalizing output...");
        atomic_replace(&temp_out, Path::new(&final_output_path))?;
        let file_mb = std::fs::metadata(&final_output_path)
            .map(|m| m.len() as f64 / (1024.0 * 1024.0))
            .unwrap_or(0.0);
        progress(100.0, Some(output_dur), Some(output_dur), None, Some(file_mb));
        call_status(&mut status, "✓  Merge complete!");
        log("\n✓ FFmpeg stream merge complete!", "success");
        log(&format!("  Duration : ~{}", secs_to_hms(output_dur)), "success");
        log(&format!("  File size: {:.2} MB", file_mb), "success");
        log(&format!("  Saved to : {}", final_output_path), "success");

        let stats = inputs
            .iter()
            .map(|i| TrackStat {
                name: i.name.clone(),
                duration: i.duration,
                peak_db: 0.0,
                rms_db: 0.0,
            })
            .collect();
        Ok((true, final_output_path, stats))
    })();

    let mut cleanup_paths = vec![
        concat_list_path,
        silence_path,
        pre_master_path,
        temp_output_path,
    ];
    cleanup_paths.extend(converted_paths.into_iter().map(Some));
    cleanup(&cleanup_paths);

    match result {
        Ok(value) => value,
        Err(MergeError::FfmpegMissing) => {
            log(
                "✗ FFmpeg not found — install from https://ffmpeg.org/download.html",
                "error",
            );
            (false, "FFmpeg not found".to_string(), Vec::new())
        }
        Err(MergeError::Message(message)) => {
            log(&format!("\n✗ ERROR: {}", message), "error");
            (false, message, Vec::new())
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn loudnorm_two_pass(
    runner: &mut dyn Runner,
    ffmpeg: &str,
    input_path: &str,
    output_temp_path: &str,
    options: &MergeOptions,
    total_dur: f64,
    progress: ProgressCb,
    log: LogCb,
    status: &mut Option<&mut dyn FnMut(&str)>,
    cancel: Option<&AtomicBool>,
) -> (bool, String) {
    let acx = options.acx_master;
    call_status(status, "Measuring loudness...");
    progress(70.0, None, None, None, None);

    // Fast path: measure on every core, then a plain gain if loudnorm would pick
    // its linear mode anyway. Same loudness and peaks; nothing else touches the audio.
    let chunks = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1))
        .unwrap_or(3)
        .clamp(1, 15);
    let meta = loudness_meta_path();
    let meta_text = meta.as_ref().map(|p| p.to_string_lossy().to_string());
    let cmds = fast_measure_commands(ffmpeg, input_path, total_dur, chunks, meta_text.as_deref());
    let results = runner.execute_parallel(&cmds, total_dur, (70.0, 82.0), progress, log, cancel);
    let precise_i = meta.as_deref().and_then(last_r128_i);
    if let Some(path) = &meta {
        let _ = std::fs::remove_file(path);
    }
    if is_cancelled(cancel) {
        return (false, "Cancelled".into());
    }
    let mut measured = R128::default();
    let all_ok = results.len() == cmds.len() && results.iter().all(|(rc, _)| *rc == 0);
    if all_ok {
        let whole = parse_ebur128_summary(&results[0].1);
        let peaks: Vec<f64> = results[1..]
            .iter()
            .filter_map(|(_, lines)| parse_ebur128_summary(lines).peak)
            .collect();
        measured = R128 {
            peak: if peaks.len() == results.len() - 1 {
                peaks.into_iter().reduce(f64::max)
            } else {
                None
            },
            // full precision when the readings file has it; agrees with the summary
            i: match (precise_i, whole.i) {
                (Some(p), Some(rounded)) if (p - rounded).abs() <= 0.051 => Some(p),
                _ => whole.i,
            },
            ..whole
        };
    }
    if let Some(gain) = linear_gain(&measured, acx) {
        log(
            &format!(
                "Loudness: {:.2} LUFS, true peak {:.1} dBTP, range {:.1} LU → {:+.2} dB gain (loudnorm's linear mode)",
                measured.i.unwrap_or(0.0),
                measured.peak.unwrap_or(0.0),
                measured.lra.unwrap_or(0.0),
                gain
            ),
            "muted",
        );
        call_status(status, "Applying loudness correction...");
        let cmd = match gain_apply_command(ffmpeg, input_path, output_temp_path, options, gain) {
            Ok(cmd) => cmd,
            Err(e) => {
                log(&format!("\n✗ ERROR: {}", e), "error");
                return (false, e);
            }
        };
        let (rc, err_lines) = run_live(runner, &cmd, total_dur, (82.0, 98.0), progress, log, cancel);
        if rc != 0 {
            log(&format!("✗ Loudness pass failed with code {}:", rc), "error");
            for line in err_lines.iter().rev().take(14).collect::<Vec<_>>().into_iter().rev() {
                log(&format!("  {}", line), "muted");
            }
            return (false, err_lines.join("\n"));
        }
        return (true, String::new());
    }
    if all_ok && measured.i.is_some() {
        log(
            "Peaks or loudness range need loudnorm's limiter, so it measures again in its own (slower) way.",
            "info",
        );
    } else {
        log("The quick loudness measurement didn't finish, so loudnorm measures instead (slower).", "warning");
    }

    // The measure step is done; loudnorm's own passes both belong to mastering.
    call_status(status, "Analyzing loudness (pass 1 of 2)...");
    let analysis_cmd = loudnorm_analysis_command(ffmpeg, input_path, acx);
    let (rc, err_lines) = run_capture_live(
        runner,
        &analysis_cmd,
        total_dur,
        (82.0, 90.0),
        progress,
        log,
        cancel,
    );
    if rc != 0 {
        for line in err_lines.iter().rev().take(12).collect::<Vec<_>>().into_iter().rev() {
            log(&format!("  {}", line), "muted");
        }
        return (false, err_lines.join("\n"));
    }
    let measured = match parse_loudnorm_json(&err_lines.join("\n")) {
        Ok(m) => m,
        Err(e) => {
            log(&format!("\n✗ ERROR: {}", e), "error");
            return (false, e);
        }
    };

    call_status(status, "Applying loudness correction (pass 2 of 2)...");
    log("Loudnorm: two-pass measured normalization", "muted");
    let cmd = match loudnorm_apply_command(ffmpeg, input_path, output_temp_path, options, &measured) {
        Ok(cmd) => cmd,
        Err(e) => {
            log(&format!("\n✗ ERROR: {}", e), "error");
            return (false, e);
        }
    };
    let (rc, err_lines) = run_live(
        runner,
        &cmd,
        total_dur,
        (90.0, 98.0),
        progress,
        log,
        cancel,
    );
    if rc != 0 {
        log(&format!("✗ Loudnorm pass failed with code {}:", rc), "error");
        for line in err_lines.iter().rev().take(14).collect::<Vec<_>>().into_iter().rev() {
            log(&format!("  {}", line), "muted");
        }
        return (false, err_lines.join("\n"));
    }
    (true, String::new())
}

// ══════════════════════════════════════════════════════════════════
//  CHAPTERS AND M4B
// ══════════════════════════════════════════════════════════════════

/// `_chapter_timeline`: chapter starts, honouring speed, crossfade and gaps, and
/// merging `Chapter 01`, `Chapter 01_2` continuations into one marker.
pub fn chapter_timeline(inputs: &[Input], merge_options: &MergeOptions) -> (Vec<Chapter>, f64) {
    let speed = merge_options.speed.max(0.001);
    let xfade_s = merge_options.crossfade_ms as f64 / 1000.0;
    let gap_s = if xfade_s > 0.0 {
        0.0
    } else {
        merge_options.silence_ms as f64 / 1000.0
    };
    let mut cursor = 0.0f64;
    let mut starts: Vec<f64> = Vec::new();
    for (index, input) in inputs.iter().enumerate() {
        starts.push(cursor / speed);
        let dur = input.duration.max(0.0);
        if index < inputs.len().saturating_sub(1) {
            cursor += (dur - xfade_s).max(0.0) + gap_s;
        } else {
            cursor += dur;
        }
    }
    let total_s = (cursor / speed).max(0.001);

    // "Chapter 01", "Chapter 01_2", "Chapter 01_3" are one audiobook chapter.
    let mut chapters: Vec<(String, i64, i64, Option<String>)> = Vec::new();
    for (index, input) in inputs.iter().enumerate() {
        let stem = Path::new(&input.name)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| input.name.clone());
        let key = chapter_part_key(&stem);
        let title = key.clone().unwrap_or_else(|| stem.clone());
        let start_ms = (starts[index] * 1000.0).round() as i64;
        let end_s = if index < starts.len() - 1 {
            starts[index + 1]
        } else {
            total_s
        };
        let end_ms = ((end_s * 1000.0).round() as i64).max(start_ms + 1);
        match (key.clone(), chapters.last()) {
            (Some(k), Some(last)) if last.3.as_deref() == Some(k.as_str()) => {
                let title = last.0.clone();
                let start = last.1;
                let n = chapters.len();
                chapters[n - 1] = (title, start, end_ms, Some(k));
            }
            _ => chapters.push((title, start_ms, end_ms, key)),
        }
    }
    (
        chapters
            .into_iter()
            .map(|(title, start, end, _)| (title, start, end))
            .collect(),
        total_s,
    )
}

/// `^(.*\bChapter\s+\d+)(?:_\d+)?$`, case insensitive: the group without `_N`,
/// which is what makes `Chapter 01_2` a continuation of `Chapter 01`.
fn chapter_part_key(stem: &str) -> Option<String> {
    // ASCII lowercasing keeps every byte offset valid, which `to_lowercase` does not:
    // "İ" becomes two chars and every slice below would land in the middle of one.
    let lower = stem.to_ascii_lowercase();
    let mut search_end = lower.len();
    while let Some(pos) = lower[..search_end].rfind("chapter") {
        search_end = pos;
        let boundary = match stem[..pos].chars().last() {
            Some(c) => !(c.is_alphanumeric() || c == '_'),
            None => true,
        };
        if !boundary {
            continue;
        }
        let rest = &stem[pos + "chapter".len()..];
        let trimmed = rest.trim_start();
        if trimmed.len() == rest.len() {
            continue; // needs at least one space after the word
        }
        let digits_len = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits_len == 0 {
            continue;
        }
        let after = &trimmed[digits_len..];
        let ok = after.is_empty()
            || (after.starts_with('_')
                && after.len() > 1
                && after[1..].chars().all(|c| c.is_ascii_digit()));
        if ok {
            let spaces = rest.len() - trimmed.len();
            return Some(format!(
                "{}{}",
                &stem[..pos + "chapter".len() + spaces],
                &trimmed[..digits_len]
            ));
        }
    }
    None
}

/// The ffmetadata file body for the chapter markers.
pub fn chapters_metadata(chapters: &[Chapter]) -> String {
    let mut lines = String::from(";FFMETADATA1\n");
    for (title, start_ms, end_ms) in chapters {
        lines.push_str("[CHAPTER]\n");
        lines.push_str("TIMEBASE=1/1000\n");
        lines.push_str(&format!("START={}\n", start_ms));
        lines.push_str(&format!("END={}\n", end_ms));
        lines.push_str(&format!("title={}\n", title));
        lines.push('\n');
    }
    lines
}

/// `export_m4b`: chapter metadata plus a faststart AAC encode.
#[allow(clippy::too_many_arguments)]
pub fn export_m4b(
    runner: &mut dyn Runner,
    ffmpeg: Option<&str>,
    wav_path: &str,
    inputs: &[Input],
    bitrate: u32,
    log: LogCb,
    progress: ProgressCb,
    mut status: Option<&mut dyn FnMut(&str)>,
    cancel: Option<&AtomicBool>,
    merge_options: &MergeOptions,
) -> (bool, Option<String>) {
    let Some(ffmpeg) = ffmpeg else {
        log(
            "✗ FFmpeg not found — install from https://ffmpeg.org/download.html",
            "error",
        );
        return (false, None);
    };
    let path = Path::new(wav_path);
    let base = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".to_string());
    let m4b_path = path.with_extension("m4b");
    let dir = path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));

    let meta_path = dir.join(format!(
        "{}_chapters_{}.txt",
        base,
        temp_token()
    ));
    let temp_m4b = match temp_path_near(&m4b_path.to_string_lossy(), Some(".tmp.m4b")) {
        Ok(p) => p,
        Err(e) => {
            log(&format!("✗ M4B error: {}", e), "error");
            return (false, None);
        }
    };

    log(&"─".repeat(52), "");
    log("Exporting chaptered M4B…", "success");
    call_status(&mut status, "Writing chapter markers…");
    progress(2.0, None, None, None, None);

    let (chapters, total_dur) = chapter_timeline(inputs, merge_options);
    if let Err(e) = std::fs::write(&meta_path, chapters_metadata(&chapters)) {
        log(&format!("✗ M4B error: {}", e), "error");
        cleanup(&[Some(temp_m4b.clone()), Some(meta_path)]);
        return (false, None);
    }
    for (title, start_ms, _end_ms) in &chapters {
        let short: String = title.chars().take(40).collect();
        log(
            &format!("  Ch {}  @{}", short, secs_to_hms(*start_ms as f64 / 1000.0)),
            "muted",
        );
    }
    log(
        &format!(
            "Chapters : {} markers written from {} WAV tracks",
            chapters.len(),
            inputs.len()
        ),
        "muted",
    );
    log(&format!("Bitrate  : {}kbps AAC", bitrate), "muted");
    log(&format!("Output   : {}", m4b_path.display()), "muted");
    call_status(&mut status, &format!("Encoding M4B at {}kbps…", bitrate));
    progress(5.0, None, None, None, None);

    let cmd = m4b_command(
        ffmpeg,
        wav_path,
        &meta_path.to_string_lossy(),
        bitrate,
        &temp_m4b.to_string_lossy(),
    );
    let (rc, err_lines) = run_live(
        runner,
        &cmd,
        total_dur,
        (5.0, 98.0),
        progress,
        log,
        cancel,
    );

    if is_cancelled(cancel) {
        log("✗ M4B export cancelled.", "warning");
        cleanup(&[Some(temp_m4b), Some(meta_path)]);
        return (false, None);
    }
    if rc != 0 {
        log(&format!("✗ FFmpeg M4B error (exit {}):", rc), "error");
        for line in err_lines.iter().rev().take(8).collect::<Vec<_>>().into_iter().rev() {
            log(&format!("  {}", line), "muted");
        }
        cleanup(&[Some(temp_m4b), Some(meta_path)]);
        return (false, None);
    }
    if let Err(e) = atomic_replace(&temp_m4b, &m4b_path) {
        log(&format!("✗ M4B error: {}", e), "error");
        cleanup(&[Some(temp_m4b), Some(meta_path)]);
        return (false, None);
    }
    let size_mb = std::fs::metadata(&m4b_path)
        .map(|m| m.len() as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);
    progress(100.0, None, None, None, None);
    call_status(&mut status, "✓  M4B export complete!");
    log(&format!("✓ M4B export complete!  {:.1} MB", size_mb), "success");
    log(&format!("  Saved to: {}", m4b_path.display()), "success");
    cleanup(&[Some(meta_path)]);
    (true, Some(m4b_path.to_string_lossy().to_string()))
}

// ══════════════════════════════════════════════════════════════════
//  TESTS
// ══════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn test_base(name: &str) -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        let base = PathBuf::from(home)
            .join(".cache/wav-forge-test")
            .join(name);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    fn manifest_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    /// A real, parseable WAV: only the header and duration matter for parity.
    fn ensure_wav(path: &Path, rate: u32, channels: u16, seconds: f64) {
        if let Ok(bytes) = std::fs::read(path) {
            if bytes.len() > 44 && &bytes[22..24] == channels.to_le_bytes() && &bytes[24..28] == rate.to_le_bytes() {
                return;
            }
        }
        let frames = (rate as f64 * seconds.min(0.05)) as u32;
        let data_len = frames * channels as u32 * 2;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * channels as u32 * 2).to_le_bytes());
        out.extend_from_slice(&(channels * 2).to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        out.resize(out.len() + data_len as usize, 0);
        std::fs::write(path, out).unwrap();
    }

    fn parity_inputs(base: &Path) -> Vec<Input> {
        // The same three tracks parity.py uses: one format, equal to the target, so
        // the backend has nothing to convert and the argv is Python's.
        [
            ("Chapter 01.wav", 44100u32, 2u16, 20.0f64),
            ("Chapter 01_2.wav", 44100, 2, 15.0),
            ("Chapter 02.wav", 44100, 2, 10.0),
        ]
        .iter()
        .map(|(name, rate, channels, seconds)| {
            let path = base.join(name);
            ensure_wav(&path, *rate, *channels, *seconds);
            Input {
                name: name.to_string(),
                path: path.to_string_lossy().to_string(),
                duration: *seconds,
                channels: *channels,
                sampwidth: 2,
                framerate: *rate,
            }
        })
        .collect()
    }

    /// Records every command line instead of running it, like parity.py does.
    struct Capture {
        cmds: Vec<Vec<String>>,
    }

    impl Capture {
        fn new() -> Self {
            Capture { cmds: Vec::new() }
        }
    }

    fn touch_output(cmd: &[String]) {
        if let Some(last) = cmd.last() {
            if !last.starts_with('-') {
                if let Some(parent) = Path::new(last).parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(last, vec![0u8; 64]);
            }
        }
    }

    const LOUDNORM_LINES: [&str; 9] = [
        "[Parsed_loudnorm_0 @ 0x55d0]",
        "{",
        "  \"input_i\" : \"-23.50\",",
        "  \"input_tp\" : \"-2.30\",",
        "  \"input_lra\" : \"7.10\",",
        "  \"input_thresh\" : \"-33.90\",",
        "  \"target_offset\" : \"0.20\"",
        "}",
        "",
    ];

    impl Runner for Capture {
        fn execute(
            &mut self,
            cmd: &[String],
            _total: f64,
            _pct: (f64, f64),
            want_stderr: bool,
            _progress: ProgressCb,
            _log: LogCb,
            _cancel: Option<&AtomicBool>,
        ) -> (i32, Vec<String>) {
            self.cmds.push(cmd.to_vec());
            if want_stderr {
                return (0, LOUDNORM_LINES.iter().map(|s| s.to_string()).collect());
            }
            touch_output(cmd);
            (0, Vec::new())
        }

        fn quiet(&mut self, cmd: &[String]) -> Result<(), String> {
            self.cmds.push(cmd.to_vec());
            touch_output(cmd);
            Ok(())
        }
    }

    fn parity_options(name: &str) -> MergeOptions {
        let mut o = MergeOptions {
            tgt_framerate: 44100,
            tgt_channels: 2,
            tgt_sampwidth: 2,
            auto_convert: true,
            acx_master: false,
            ..Default::default()
        };
        o.acx_master = false;
        o.normalize_master = false;
        match name {
            "plain" => {}
            "gap500" => o.silence_ms = 500,
            "crossfade500" => o.crossfade_ms = 500,
            "speed_gain_trim_fades_normalize" => {
                o.speed = 1.25;
                o.gain_db = 3.0;
                o.trim_silence = true;
                o.fade_in_ms = 1000;
                o.fade_out_ms = 1000;
                o.normalize_master = true;
            }
            "acx" => o.acx_master = true,
            other => panic!("unknown case {}", other),
        }
        o
    }

    /// Every command line the Rust engine builds, per case, in the same shape
    /// parity.py prints.
    fn dump_commands(base: &Path) -> Value {
        let inputs = parity_inputs(base);
        let output = base.join("merged_output.wav");
        let output_str = output.to_string_lossy().to_string();
        let mut cases = serde_json::Map::new();

        for name in [
            "plain",
            "gap500",
            "crossfade500",
            "speed_gain_trim_fades_normalize",
            "acx",
        ] {
            let options = parity_options(name);
            let mut capture = Capture::new();
            let mut progress = |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
            let mut log = |_: &str, _: &str| {};
            let mut status = |_: &str| {};
            let (ok, result, _stats) = do_merge(
                &mut capture,
                Some("ffmpeg"),
                &inputs,
                &output_str,
                &options,
                &mut progress,
                &mut log,
                Some(&mut status),
                None,
            );
            cases.insert(
                name.to_string(),
                json!({
                    "ok": ok,
                    "output": Path::new(&result).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                    "commands": capture.cmds,
                }),
            );
        }

        // M4B: encode command plus the exact chapter metadata text
        let acx = parity_options("acx");
        let (chapters, _total) = chapter_timeline(&inputs, &acx);
        let metadata = chapters_metadata(&chapters);
        let wav = base.join("merged_output_ACX_Mastered.wav");
        std::fs::write(&wav, vec![0u8; 64]).unwrap();
        let mut capture = Capture::new();
        let mut progress = |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
        let mut log = |_: &str, _: &str| {};
        let mut status = |_: &str| {};
        let (ok, path) = export_m4b(
            &mut capture,
            Some("ffmpeg"),
            &wav.to_string_lossy(),
            &inputs,
            64,
            &mut log,
            &mut progress,
            Some(&mut status),
            None,
            &acx,
        );
        cases.insert(
            "m4b".to_string(),
            json!({
                "ok": ok,
                "output": path.as_deref().and_then(|p| Path::new(p).file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                "commands": capture.cmds,
                "metadata": metadata,
                "chapters": chapters.iter().map(|(t, s, e)| json!([t, s, e])).collect::<Vec<_>>(),
            }),
        );
        json!(cases)
    }

    /// Replace the temp directory with `<TMP>` and each generated file name with
    /// a stable stand-in, so only real differences remain.
    fn normalize_arg(arg: &str, base: &str) -> String {
        if !arg.starts_with(base) {
            return arg.to_string();
        }
        let rest = &arg[base.len()..];
        match rest.rfind('/') {
            Some(cut) => {
                let dir = &rest[..cut];
                let name = &rest[cut + 1..];
                format!("<TMP>{}/{}", dir, canon_name(name))
            }
            None => format!("<TMP>{}", rest),
        }
    }

    fn canon_name(name: &str) -> String {
        if name.starts_with("concat") {
            return "concat_<R>.txt".to_string();
        }
        if let Some(index) = name.find("_chapters_") {
            return format!("{}_chapters_<R>.txt", &name[..index]);
        }
        if let Some(rest) = name.strip_prefix('.') {
            if let Some(dot) = rest.find('.') {
                let stem = &rest[..dot];
                let tail = &rest[dot..];
                let tail = match tail.find(".tmp") {
                    Some(at) => &tail[at..],
                    None => tail,
                };
                return format!(".{}.<R>{}", stem, tail);
            }
        }
        name.to_string()
    }

    fn normalize_commands(value: &mut Value, base: &str) {
        if let Some(cases) = value.get_mut("cases").and_then(|c| c.as_object_mut()) {
            for (_, case) in cases.iter_mut() {
                if let Some(commands) = case.get_mut("commands").and_then(|c| c.as_array_mut()) {
                    for command in commands.iter_mut() {
                        if let Some(args) = command.as_array_mut() {
                            for arg in args.iter_mut() {
                                if let Some(text) = arg.as_str() {
                                    let normalized = normalize_arg(text, base);
                                    *arg = Value::String(normalized);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn commands_match_the_python_engine() {
        let base = test_base("parity");
        let base_str = base.to_string_lossy().to_string();
        let mut rust = json!({ "cases": dump_commands(&base) });

        let script = manifest_dir().join("../tests/parity.py");
        let output = Command::new("python3")
            .arg(&script)
            .arg("--dir")
            .arg(&base)
            .output()
            .expect("run tests/parity.py");
        assert!(
            output.status.success(),
            "parity.py failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut python: Value = serde_json::from_slice(&output.stdout).expect("parity.py JSON");

        normalize_commands(&mut rust, &base_str);
        normalize_commands(&mut python, &base_str);

        if std::env::var("WAV_FORGE_DUMP").is_ok() {
            for name in ["acx", "gap500"] {
                println!(
                    "=== case '{}' — Rust backend ===\n{}",
                    name,
                    serde_json::to_string_pretty(&rust["cases"][name]).unwrap()
                );
                println!(
                    "=== case '{}' — Python engine ===\n{}",
                    name,
                    serde_json::to_string_pretty(&python["cases"][name]).unwrap()
                );
            }
        }

        // The quick EBU R128 measurement is Rust-only. This runner's fake output
        // can't be read as a meter summary, so the merge falls back to loudnorm's
        // own two passes, and those must still be exactly Python's.
        for (name, case) in rust["cases"].as_object_mut().unwrap() {
            let cmds = case["commands"].as_array_mut().unwrap();
            let before = cmds.len();
            cmds.retain(|c| !c.as_array().unwrap().iter().any(|a| a.as_str().unwrap_or("").contains("ebur128")));
            let loudness = cmds.iter().any(|c| c.to_string().contains("loudnorm"));
            assert_eq!(before != cmds.len(), loudness, "case '{}': quick measurement ran iff loudness is on", name);
        }
        let rust_cases = rust["cases"].as_object().unwrap();
        let python_cases = python["cases"].as_object().unwrap();
        for name in python_cases.keys() {
            let expected = python_cases.get(name).unwrap();
            let actual = rust_cases
                .get(name)
                .unwrap_or_else(|| panic!("Rust has no case {}", name));
            assert_eq!(
                actual, expected,
                "command mismatch in case '{}'\nrust:   {}\npython: {}",
                name,
                serde_json::to_string_pretty(actual).unwrap(),
                serde_json::to_string_pretty(expected).unwrap()
            );
        }
        assert_eq!(rust_cases.len(), python_cases.len());
    }

    // ── end to end with real FFmpeg ─────────────────────────────────────────

    fn ffprobe(args: &[&str]) -> String {
        let output = Command::new("ffprobe")
            .args(args)
            .output()
            .expect("run ffprobe");
        assert!(
            output.status.success(),
            "ffprobe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn probe_stream(path: &str) -> Value {
        let text = ffprobe(&[
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=sample_rate,channels,codec_name,duration",
            "-of",
            "json",
            path,
        ]);
        serde_json::from_str(&text).unwrap()
    }

    fn probe_chapters(path: &str) -> Vec<(f64, f64, String)> {
        let text = ffprobe(&[
            "-v",
            "error",
            "-show_chapters",
            "-of",
            "json",
            path,
        ]);
        let value: Value = serde_json::from_str(&text).unwrap();
        value["chapters"]
            .as_array()
            .map(|list| {
                list.iter()
                    .map(|c| {
                        (
                            c["start_time"].as_str().unwrap_or("0").parse().unwrap_or(0.0),
                            c["end_time"].as_str().unwrap_or("0").parse().unwrap_or(0.0),
                            c["tags"]["title"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn make_tone(path: &Path, seconds: f64, rate: u32, channels: u16) {
        if path.is_file() {
            return;
        }
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=440:duration={}:sample_rate={}", seconds, rate),
                "-ac",
                &channels.to_string(),
                "-ar",
                &rate.to_string(),
                "-c:a",
                "pcm_s16le",
            ])
            .arg(path)
            .status()
            .expect("ffmpeg");
        assert!(status.success(), "could not create {}", path.display());
    }

    fn ffmpeg_bin() -> String {
        find_ffmpeg(&manifest_dir()).expect("ffmpeg on PATH")
    }

    fn run_merge(dir: &Path, inputs: &[Input], options: &MergeOptions) -> (bool, String) {
        std::fs::create_dir_all(dir).unwrap();
        let output = dir.join("merged_output.wav");
        let mut runner = RealRunner;
        let mut progress = |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
        let mut log = |_: &str, _: &str| {};
        let mut status = |_: &str| {};
        let (ok, result, _stats) = do_merge(
            &mut runner,
            Some(&ffmpeg_bin()),
            inputs,
            &output.to_string_lossy(),
            options,
            &mut progress,
            &mut log,
            Some(&mut status),
            None,
        );
        (ok, result)
    }

    fn run_m4b(wav: &str, inputs: &[Input], options: &MergeOptions, bitrate: u32) -> Option<String> {
        let mut runner = RealRunner;
        let mut progress = |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
        let mut log = |_: &str, _: &str| {};
        let mut status = |_: &str| {};
        let (ok, path) = export_m4b(
            &mut runner,
            Some(&ffmpeg_bin()),
            wav,
            inputs,
            bitrate,
            &mut log,
            &mut progress,
            Some(&mut status),
            None,
            options,
        );
        assert!(ok, "m4b export failed");
        path
    }

    fn run_python(fixtures: &Path, out: &Path) -> Value {
        let script = manifest_dir().join("../tests/e2e_python.py");
        let output = Command::new("python3")
            .arg(&script)
            .arg(fixtures)
            .arg(out)
            .output()
            .expect("run tests/e2e_python.py");
        assert!(
            output.status.success(),
            "e2e_python.py failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("python JSON")
    }

    /// 24k mono 20 s, 24k mono 15 s, 44.1k stereo 10 s — the fixture from the brief.
    fn chapter_inputs(dir: &Path, mixed: bool) -> Vec<Input> {
        std::fs::create_dir_all(dir).unwrap();
        (1..=3)
            .map(|n| {
                let name = format!("Chapter {:02}.wav", n);
                let (rate, channels, duration) = match (n, mixed) {
                    (1, _) => (24000, 1, 20.0),
                    (2, _) => (24000, 1, 15.0),
                    (3, true) => (44100, 2, 10.0),
                    (3, false) => (24000, 1, 10.0),
                    _ => unreachable!(),
                };
                let path = dir.join(&name);
                make_tone(&path, duration, rate, channels);
                Input {
                    name,
                    path: path.to_string_lossy().to_string(),
                    duration,
                    channels,
                    sampwidth: 2,
                    framerate: rate,
                }
            })
            .collect()
    }

    fn merge_options() -> MergeOptions {
        MergeOptions {
            tgt_framerate: 24000,
            tgt_channels: 1,
            tgt_sampwidth: 2,
            auto_convert: true,
            acx_master: true,
            silence_ms: 500,
            ..Default::default()
        }
    }

    #[test]
    fn end_to_end_merge_and_m4b_match_python() {
        let base = test_base("e2e");
        let options = merge_options();

        // The uniform fixture is also what the Python cross-check runs on, so it has
        // to exist before that runs.
        let uniform_dir_for_python = base.join("uniform");
        let uniform = chapter_inputs(&uniform_dir_for_python, false);

        // ── the mixed fixture from the brief ───────────────────────────────────
        let mixed_dir = base.join("mixed");
        let mixed = chapter_inputs(&mixed_dir, true);
        let (ok, wav) = run_merge(&base.join("rust"), &mixed, &options);
        assert!(ok, "merge failed: {}", wav);
        assert_eq!(
            Path::new(&wav).file_name().unwrap().to_string_lossy(),
            "merged_output_ACX_Mastered.wav",
            "ACX adds its suffix"
        );
        let rust_m4b = run_m4b(&wav, &mixed, &options, 64).expect("m4b path");
        assert!(Path::new(&rust_m4b).is_file());
        let rust_stream = probe_stream(&wav);
        let rust_duration: f64 = rust_stream["streams"][0]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let rust_chapters = probe_chapters(&rust_m4b);

        // The mixed fixture: the 44.1k stereo track is converted to the base format
        // (24k mono, two of three files), so the timeline is now the real one.
        assert!(
            (rust_duration - 46.0).abs() < 0.2,
            "mixed formats must not stretch the timeline, got {}",
            rust_duration
        );
        assert_eq!(rust_chapters.len(), 3);
        assert!(
            (rust_chapters[2].0 - 36.0).abs() < 0.02,
            "chapter starts {:?}",
            rust_chapters
        );
        // The Python engine keeps the old behaviour, so the cross-check runs on a
        // fixture where both engines agree: one format, equal to the target.
        let python = run_python(&uniform_dir_for_python, &base.join("python"));
        let py_stream = probe_stream(python["wav"].as_str().unwrap());
        let py_duration: f64 = py_stream["streams"][0]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            (rust_duration - py_duration).abs() < 0.1,
            "durations differ: rust {} vs python {}",
            rust_duration,
            py_duration
        );
        let py_chapters = probe_chapters(python["m4b"].as_str().unwrap());
        assert_eq!(py_chapters.len(), rust_chapters.len());
        for (a, b) in rust_chapters.iter().zip(py_chapters.iter()) {
            assert!(
                (a.0 - b.0).abs() < 0.02,
                "chapter starts differ: {:?} vs {:?}",
                a,
                b
            );
            assert_eq!(a.2, b.2, "chapter titles differ: {:?} vs {:?}", a, b);
        }

        // ── uniform 24k mono: the exact numbers the brief asks for ────────────
        let (ok, wav) = run_merge(&base.join("uniform-rust"), &uniform, &options);
        assert!(ok, "uniform merge failed: {}", wav);
        let stream = probe_stream(&wav);
        let s = &stream["streams"][0];
        assert_eq!(s["sample_rate"].as_str().unwrap(), "24000");
        assert_eq!(s["channels"].as_u64().unwrap(), 1);
        assert_eq!(s["codec_name"].as_str().unwrap(), "pcm_s16le");
        let duration: f64 = s["duration"].as_str().unwrap().parse().unwrap();
        assert!(
            (duration - 46.0).abs() < 0.2,
            "expected 45 s of audio + 2 x 0.5 s gap, got {}",
            duration
        );
        let m4b = run_m4b(&wav, &uniform, &options, 64).expect("m4b path");
        let chapters = probe_chapters(&m4b);
        assert_eq!(chapters.len(), 3, "one chapter per track: {:?}", chapters);
        let starts: Vec<f64> = chapters.iter().map(|c| c.0).collect();
        for (got, want) in starts.iter().zip([0.0, 20.5, 36.0]) {
            assert!(
                (got - want).abs() < 0.02,
                "chapter starts {:?}, expected [0, 20.5, 36.0]",
                starts
            );
        }
        assert_eq!(chapters[0].2, "Chapter 01");
        assert_eq!(chapters[2].2, "Chapter 03");
    }


    /// A merge that keeps the log lines, so a test can look at them.
    fn run_merge_with_logs(
        dir: &Path,
        inputs: &[Input],
        options: &MergeOptions,
    ) -> (bool, String, Vec<(String, String)>) {
        std::fs::create_dir_all(dir).unwrap();
        let output = dir.join("merged_output.wav");
        let mut runner = RealRunner;
        let mut progress = |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
        let mut logs: Vec<(String, String)> = Vec::new();
        let mut log = |message: &str, tag: &str| {
            logs.push((tag.to_string(), message.to_string()));
        };
        let mut status = |_: &str| {};
        let (ok, result, _stats) = do_merge(
            &mut runner,
            Some(&ffmpeg_bin()),
            inputs,
            &output.to_string_lossy(),
            options,
            &mut progress,
            &mut log,
            Some(&mut status),
            None,
        );
        (ok, result, logs)
    }

    fn dot_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|n| n.starts_with('.'))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn probe_duration(path: &str) -> (f64, u32, u32) {
        let stream = probe_stream(path);
        let s = &stream["streams"][0];
        (
            s["duration"].as_str().unwrap().parse().unwrap(),
            s["sample_rate"].as_str().unwrap().parse().unwrap(),
            s["channels"].as_u64().unwrap() as u32,
        )
    }

    /// C1: 24k mono + 24k mono + 44.1k stereo, target 44.1k stereo, no gap.
    #[test]
    fn mixed_formats_are_converted_to_the_base_format() {
        let base = test_base("mixed");
        let dir = base.join("fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        let specs = [
            ("Chapter 01.wav", 24000u32, 1u16, 20.0f64),
            ("Chapter 02.wav", 24000, 1, 15.0),
            ("Chapter 03.wav", 44100, 2, 10.0),
        ];
        let inputs: Vec<Input> = specs
            .iter()
            .map(|(name, rate, channels, seconds)| {
                let path = dir.join(name);
                make_tone(&path, *seconds, *rate, *channels);
                Input {
                    name: name.to_string(),
                    path: path.to_string_lossy().to_string(),
                    duration: *seconds,
                    channels: *channels,
                    sampwidth: 2,
                    framerate: *rate,
                }
            })
            .collect();
        assert_eq!(base_format(&inputs), (24000, 1, 2), "two of three are 24k mono");

        let out_dir = base.join("out");
        let options = MergeOptions {
            tgt_framerate: 44100,
            tgt_channels: 2,
            tgt_sampwidth: 2,
            auto_convert: true,
            acx_master: false,
            ..Default::default()
        };
        let (ok, wav, logs) = run_merge_with_logs(&out_dir, &inputs, &options);
        assert!(ok, "merge failed: {}", wav);
        let (duration, rate, channels) = probe_duration(&wav);
        assert!(
            (duration - 45.0).abs() < 0.05,
            "20 + 15 + 10 s must stay 45 s, got {}",
            duration
        );
        assert_eq!((rate, channels), (44100, 2));

        let conversions: Vec<&String> = logs
            .iter()
            .filter(|(tag, message)| tag == "info" && message.starts_with("Converting"))
            .map(|(_, message)| message)
            .collect();
        assert_eq!(conversions.len(), 1, "only the stereo file: {:?}", conversions);
        assert_eq!(
            conversions[0],
            "Converting Chapter 03.wav (44.1k stereo) to match the other chapters"
        );
        assert!(dot_files(&out_dir).is_empty(), "temp files left: {:?}", dot_files(&out_dir));
    }

    /// C2: three 24k mono files, target 44.1k stereo, 500 ms gap: the gap must be
    /// written in the base format, not the target one.
    #[test]
    fn gap_uses_the_base_format_not_the_target() {
        let base = test_base("gap");
        let dir = base.join("fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        let specs = [
            ("Chapter 01.wav", 24000u32, 1u16, 20.0f64),
            ("Chapter 02.wav", 24000, 1, 15.0),
            ("Chapter 03.wav", 24000, 1, 10.0),
        ];
        let inputs: Vec<Input> = specs
            .iter()
            .map(|(name, rate, channels, seconds)| {
                let path = dir.join(name);
                make_tone(&path, *seconds, *rate, *channels);
                Input {
                    name: name.to_string(),
                    path: path.to_string_lossy().to_string(),
                    duration: *seconds,
                    channels: *channels,
                    sampwidth: 2,
                    framerate: *rate,
                }
            })
            .collect();

        let out_dir = base.join("out");
        let options = MergeOptions {
            tgt_framerate: 44100,
            tgt_channels: 2,
            tgt_sampwidth: 2,
            auto_convert: true,
            acx_master: false,
            silence_ms: 500,
            ..Default::default()
        };
        let (ok, wav, logs) = run_merge_with_logs(&out_dir, &inputs, &options);
        assert!(ok, "merge failed: {}", wav);
        let (duration, rate, channels) = probe_duration(&wav);
        assert!(
            (duration - 46.0).abs() < 0.05,
            "45 s + 2 x 0.5 s gap, got {}",
            duration
        );
        assert_eq!((rate, channels), (44100, 2));
        assert!(
            !logs.iter().any(|(_, m)| m.starts_with("Converting")),
            "nothing to convert here"
        );

        let m4b = run_m4b(&wav, &inputs, &options, 64).expect("m4b path");
        let chapters = probe_chapters(&m4b);
        assert_eq!(chapters.len(), 3);
        let starts: Vec<f64> = chapters.iter().map(|c| c.0).collect();
        for (got, want) in starts.iter().zip([0.0, 20.5, 36.0]) {
            assert!(
                (got - want).abs() < 0.02,
                "chapter starts {:?}, expected [0, 20.5, 36.0]",
                starts
            );
        }
        assert!(dot_files(&out_dir).is_empty(), "temp files left: {:?}", dot_files(&out_dir));
    }

    /// C3: stopping while an input is being converted must not leave temp files.
    #[test]
    fn cancel_during_a_conversion_leaves_no_temp_files() {
        let base = test_base("cancel-convert");
        let dir = base.join("fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        // Two short 24k mono files set the base format; the long stereo one has to
        // be converted, which takes long enough to stop in the middle of it.
        make_tone(&dir.join("Chapter 01.wav"), 2.0, 24000, 1);
        make_tone(&dir.join("Chapter 02.wav"), 2.0, 24000, 1);
        make_tone(&dir.join("Chapter 03.wav"), 600.0, 44100, 2);
        let inputs: Vec<Input> = [
            ("Chapter 01.wav", 24000u32, 1u16, 2.0f64),
            ("Chapter 02.wav", 24000, 1, 2.0),
            ("Chapter 03.wav", 44100, 2, 600.0),
        ]
        .iter()
        .map(|(name, rate, channels, duration)| Input {
            name: name.to_string(),
            path: dir.join(name).to_string_lossy().to_string(),
            duration: *duration,
            channels: *channels,
            sampwidth: 2,
            framerate: *rate,
        })
        .collect();
        assert_eq!(base_format(&inputs), (24000, 1, 2));

        let out_dir = base.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let output = out_dir.join("merged_output.wav");
        let options = MergeOptions {
            tgt_framerate: 44100,
            tgt_channels: 2,
            tgt_sampwidth: 2,
            auto_convert: true,
            acx_master: false,
            ..Default::default()
        };

        let cancel = AtomicBool::new(false);
        let flag = &cancel;
        let ffmpeg = ffmpeg_bin();
        let out_str = output.to_string_lossy().to_string();
        let started = std::time::Instant::now();
        let (ok, message, stop_latency, saw_conversion) = std::thread::scope(|scope| {
            let watch_dir = out_dir.clone();
            let handle = scope.spawn(|| {
                let mut runner = RealRunner;
                let mut progress =
                    |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
                let mut log = |_: &str, _: &str| {};
                let mut status = |_: &str| {};
                do_merge(
                    &mut runner,
                    Some(&ffmpeg),
                    &inputs,
                    &out_str,
                    &options,
                    &mut progress,
                    &mut log,
                    Some(&mut status),
                    Some(flag),
                )
            });
            // Wait until the conversion has its temp file, then stop in the middle.
            let mut saw = false;
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while std::time::Instant::now() < deadline {
                if !dot_files(&watch_dir).is_empty() {
                    saw = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(200));
            let stopped_at = std::time::Instant::now();
            cancel.store(true, Ordering::Relaxed);
            let (ok, message, _stats) = handle.join().expect("merge thread");
            (ok, message, stopped_at.elapsed(), saw)
        });
        assert!(saw_conversion, "no conversion temp file appeared");
        assert!(!ok, "a cancelled merge must not report success");
        assert_eq!(message, "Cancelled");
        assert!(
            stop_latency < Duration::from_secs(2),
            "cancel took {:?} (whole run {:?})",
            stop_latency,
            started.elapsed()
        );
        let leftovers = dot_files(&out_dir);
        assert!(leftovers.is_empty(), "temp files left: {:?}", leftovers);
    }

    // ── bug hunt: names, refusals, stops, temp files ────────────────────────

    fn tone_input(dir: &Path, name: &str, seconds: f64) -> Input {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        make_tone(&path, seconds, 24000, 1);
        Input {
            name: name.to_string(),
            path: path.to_string_lossy().to_string(),
            duration: seconds,
            channels: 1,
            sampwidth: 2,
            framerate: 24000,
        }
    }

    /// A2: a name the user typed is used exactly, even with ACX mastering on.
    #[test]
    fn output_name_is_exactly_what_the_user_typed() {
        let base = test_base("naming");
        let dir = base.join("fixtures");
        let inputs = vec![
            tone_input(&dir, "Chapter 01.wav", 3.0),
            tone_input(&dir, "Chapter 02.wav", 3.0),
        ];
        let options = MergeOptions {
            tgt_framerate: 24000,
            tgt_channels: 1,
            acx_master: true, // this used to add "_ACX_Mastered" to any name
            ..Default::default()
        };
        let out_dir = base.join("named");
        let _ = std::fs::remove_dir_all(&out_dir);
        std::fs::create_dir_all(&out_dir).unwrap();
        // what the user typed into "Save to", through the same resolver the UI uses
        let typed = crate::paths::resolve_output_path(
            "Vol. 2",
            &inputs.iter().map(|i| i.path.clone()).collect::<Vec<_>>(),
            &out_dir.join("merged_output.wav").to_string_lossy(),
        );
        let output = std::path::PathBuf::from(&typed);
        assert_eq!(output, out_dir.join("Vol. 2.wav"), "A1: .wav is appended");
        let mut runner = RealRunner;
        let mut progress = |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
        let mut log = |_: &str, _: &str| {};
        let mut status = |_: &str| {};
        let (ok, wav, _stats) = do_merge(
            &mut runner,
            Some(&ffmpeg_bin()),
            &inputs,
            &output.to_string_lossy(),
            &options,
            &mut progress,
            &mut log,
            Some(&mut status),
            None,
        );
        assert!(ok, "merge failed: {}", wav);
        assert_eq!(
            Path::new(&wav).file_name().unwrap().to_string_lossy(),
            "Vol. 2.wav",
            "the typed name must survive ACX"
        );
        let m4b = run_m4b(&wav, &inputs, &options, 64).expect("m4b path");
        assert_eq!(
            Path::new(&m4b).file_name().unwrap().to_string_lossy(),
            "Vol. 2.m4b",
            "the m4b takes the same stem"
        );
        // the default name keeps its suffix, which parity.py still expects
        let (ok, wav) = run_merge(&base.join("default"), &inputs, &options);
        assert!(ok);
        assert_eq!(
            Path::new(&wav).file_name().unwrap().to_string_lossy(),
            "merged_output_ACX_Mastered.wav"
        );
        let leftovers = std::fs::read_dir(&out_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with('.'))
            .collect::<Vec<_>>();
        assert!(leftovers.is_empty(), "temp files left: {:?}", leftovers);
    }

    /// A5: the output must never replace one of the chapters.
    #[test]
    fn output_may_not_overwrite_a_chapter() {
        let base = test_base("overwrite");
        let inputs = vec![
            tone_input(&base.join("in"), "Chapter 01.wav", 2.0),
            tone_input(&base.join("in"), "Chapter 02.wav", 2.0),
        ];
        let mut runner = RealRunner;
        let mut progress = |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
        let mut log = |_: &str, _: &str| {};
        let mut status = |_: &str| {};
        let (ok, message, _stats) = do_merge(
            &mut runner,
            Some(&ffmpeg_bin()),
            &inputs,
            &inputs[0].path,
            &MergeOptions::default(),
            &mut progress,
            &mut log,
            Some(&mut status),
            None,
        );
        assert!(!ok);
        assert_eq!(
            message,
            "The output would overwrite Chapter 01.wav, one of the chapters. Pick another name."
        );
        assert!(Path::new(&inputs[0].path).is_file(), "the chapter is still there");
    }

    /// B3: quotes, apostrophes and unicode in a chapter name survive the concat list.
    #[test]
    fn names_with_quotes_and_unicode_are_escaped() {
        let base = test_base("oddnames");
        let inputs = vec![
            tone_input(&base.join("in"), "It's a \"test\" ünïcode.wav", 2.0),
            tone_input(&base.join("in"), "Chapitre 02 — été.wav", 2.0),
        ];
        let options = MergeOptions {
            tgt_framerate: 24000,
            tgt_channels: 1,
            auto_convert: true,
            ..Default::default()
        };
        let (ok, wav) = run_merge(&base.join("out"), &inputs, &options);
        assert!(ok, "merge failed: {}", wav);
        let (duration, _, _) = probe_duration(&wav);
        assert!((duration - 4.0).abs() < 0.1, "both tracks merged, got {}", duration);
    }

    /// B3: a line break in a name cannot go into the concat list; say so.
    #[test]
    fn line_break_in_a_name_is_refused() {
        let base = test_base("newline");
        let inputs = vec![
            tone_input(&base.join("in"), "Chapter 01.wav", 2.0),
            Input {
                name: "Chapter\n02.wav".to_string(),
                path: base.join("in").join("Chapter\n02.wav").to_string_lossy().to_string(),
                duration: 2.0,
                channels: 1,
                sampwidth: 2,
                framerate: 24000,
            },
        ];
        std::fs::write(&inputs[1].path, std::fs::read(&inputs[0].path).unwrap()).unwrap();
        let mut runner = RealRunner;
        let mut progress = |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
        let mut log = |_: &str, _: &str| {};
        let mut status = |_: &str| {};
        let (ok, message, _stats) = do_merge(
            &mut runner,
            Some(&ffmpeg_bin()),
            &inputs,
            &base.join("out").to_string_lossy(),
            &MergeOptions::default(),
            &mut progress,
            &mut log,
            Some(&mut status),
            None,
        );
        assert!(!ok);
        assert!(message.contains("line break"), "{}", message);
    }

    /// B4: an output folder that cannot be written to fails with a clear message.
    #[test]
    fn read_only_output_folder_fails_cleanly() {
        use std::os::unix::fs::PermissionsExt;
        let base = test_base("readonly");
        let inputs = vec![
            tone_input(&base.join("in"), "Chapter 01.wav", 2.0),
            tone_input(&base.join("in"), "Chapter 02.wav", 2.0),
        ];
        let out_dir = base.join("locked");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::set_permissions(&out_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let out_path = out_dir.join("merged_output.wav");
        let mut runner = RealRunner;
        let mut progress = |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
        let mut log = |_: &str, _: &str| {};
        let mut status = |_: &str| {};
        let (ok, message, _stats) = do_merge(
            &mut runner,
            Some(&ffmpeg_bin()),
            &inputs,
            &out_path.to_string_lossy(),
            &MergeOptions::default(),
            &mut progress,
            &mut log,
            Some(&mut status),
            None,
        );
        std::fs::set_permissions(&out_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!ok);
        assert!(
            message.contains("not writable") || message.contains("Could not create"),
            "unclear message: {}",
            message
        );
        assert!(!out_path.exists(), "nothing may be published");
        let leftovers = dot_files(&out_dir);
        assert!(leftovers.is_empty(), "temp files left: {:?}", leftovers);
    }

    /// B5: stopping during the loudnorm analysis stops promptly and cleans up.
    #[test]
    fn cancel_during_loudnorm_analysis() {
        let base = test_base("cancel-analysis");
        let inputs = vec![
            tone_input(&base.join("in"), "Chapter 01.wav", 40.0),
            tone_input(&base.join("in"), "Chapter 02.wav", 40.0),
        ];
        let out_dir = base.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let options = MergeOptions {
            tgt_framerate: 24000,
            tgt_channels: 1,
            acx_master: true,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let flag = &cancel;
        let ffmpeg = ffmpeg_bin();
        let out_str = out_dir.join("merged_output.wav").to_string_lossy().to_string();
        let started = std::time::Instant::now();
        let (ok, message, stop_latency) = std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                let mut runner = RealRunner;
                let mut progress =
                    |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
                let mut log = |_: &str, _: &str| {};
                let mut stopped_at: Option<std::time::Instant> = None;
                let mut status = |text: &str| {
                    if text.starts_with("Analyzing loudness") && stopped_at.is_none() {
                        flag.store(true, Ordering::Relaxed);
                        stopped_at = Some(std::time::Instant::now());
                    }
                };
                let (ok, message, _stats) = do_merge(
                    &mut runner,
                    Some(&ffmpeg),
                    &inputs,
                    &out_str,
                    &options,
                    &mut progress,
                    &mut log,
                    Some(&mut status),
                    Some(flag),
                );
                (ok, message, stopped_at.map(|at| at.elapsed()))
            });
            handle.join().expect("merge thread")
        });
        assert!(!ok, "a cancelled merge must not report success");
        assert_eq!(message, "Cancelled");
        let latency = stop_latency.expect("the analysis step must have been reached");
        assert!(
            latency < Duration::from_secs(2),
            "stop took {:?} (whole run {:?})",
            latency,
            started.elapsed()
        );
        let leftovers = dot_files(&out_dir);
        assert!(leftovers.is_empty(), "temp files left: {:?}", leftovers);
        assert_eq!(
            crate::state::final_stage(false, true, true, true),
            ("stopped", "Cancelled")
        );
    }

    /// B5: stopping during the M4B encode stops promptly and cleans up.
    #[test]
    fn cancel_during_the_m4b_step() {
        let base = test_base("cancel-m4b");
        let inputs = vec![
            tone_input(&base.join("in"), "Chapter 01.wav", 60.0),
            tone_input(&base.join("in"), "Chapter 02.wav", 60.0),
        ];
        let options = MergeOptions {
            tgt_framerate: 24000,
            tgt_channels: 1,
            auto_convert: true,
            ..Default::default()
        };
        let (ok, wav) = run_merge(&base.join("out"), &inputs, &options);
        assert!(ok, "merge failed: {}", wav);
        let dir = Path::new(&wav).parent().unwrap().to_path_buf();

        let cancel = AtomicBool::new(false);
        let flag = &cancel;
        let ffmpeg = ffmpeg_bin();
        let (m4b_ok, path, stop_latency) = std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                let mut runner = RealRunner;
                let mut progress =
                    |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
                let mut log = |_: &str, _: &str| {};
                let mut stopped_at: Option<std::time::Instant> = None;
                let mut status = |text: &str| {
                    if text.starts_with("Encoding M4B") && stopped_at.is_none() {
                        flag.store(true, Ordering::Relaxed);
                        stopped_at = Some(std::time::Instant::now());
                    }
                };
                let (ok, path) = export_m4b(
                    &mut runner,
                    Some(&ffmpeg),
                    &wav,
                    &inputs,
                    192, // a high bitrate, so the encode is still running when we stop
                    &mut log,
                    &mut progress,
                    Some(&mut status),
                    Some(flag),
                    &options,
                );
                (ok, path, stopped_at.map(|at| at.elapsed()))
            });
            handle.join().expect("m4b thread")
        });
        assert!(!m4b_ok, "a cancelled export must not report success");
        assert!(path.is_none());
        let latency = stop_latency.expect("the encode step must have been reached");
        assert!(latency < Duration::from_secs(2), "stop took {:?}", latency);
        let leftovers = dot_files(&dir);
        assert!(leftovers.is_empty(), "temp files left: {:?}", leftovers);
        assert!(
            !Path::new(&wav).with_extension("m4b").exists(),
            "a cancelled export must not publish"
        );
    }

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(|l| l.to_string()).collect()
    }

    #[test]
    fn overall_percent_maps_back_to_steps() {
        assert_eq!(merge_step(5.0, true, true), ("convert", 0.0));
        assert_eq!(merge_step(8.5, true, true), ("convert", 50.0));
        assert_eq!(merge_step(5.0, false, true), ("join", 0.0));
        assert_eq!(merge_step(41.0, true, true), ("join", 50.0));
        assert_eq!(merge_step(55.0, false, false), ("join", 50.0));
        assert_eq!(merge_step(76.0, false, true), ("measure", 50.0));
        assert_eq!(merge_step(90.0, false, true), ("master", 50.0));
        assert_eq!(merge_step(98.0, false, true), ("master", 100.0));
        assert_eq!(convert_range(0, 2), (5.0, 8.5));
        assert_eq!(convert_range(1, 2), (8.5, 12.0));
    }

    #[test]
    fn ebur128_summary_is_read() {
        let text = "[Parsed_ebur128_0 @ 0x1] t: 9.9 M: -40.0 S: -40.1 I: -41.0 LUFS LRA: 0.0 LU\n\
            [Parsed_ebur128_0 @ 0x1] Summary:\n\n  Integrated loudness:\n    I:         -40.8 LUFS\n    Threshold: -50.8 LUFS\n\n\
            Loudness range:\n    LRA:         0.1 LU\n    Threshold: -60.8 LUFS\n    LRA low:   -40.9 LUFS\n    LRA high:  -40.8 LUFS\n\n\
            True peak:\n    Peak:      -29.4 dBFS";
        let m = parse_ebur128_summary(&lines(text));
        assert_eq!(m, R128 { i: Some(-40.8), thresh: Some(-50.8), lra: Some(0.1), peak: Some(-29.4) });
        assert_eq!(parse_ebur128_summary(&lines("garbage")), R128::default());
    }

    #[test]
    fn linear_gain_follows_loudnorms_own_rule() {
        let m = |i: f64, tp: f64, lra: f64| R128 { i: Some(i), thresh: Some(i - 10.0), lra: Some(lra), peak: Some(tp) };
        // ACX: -20 LUFS, -3 dBTP, LRA 11
        assert_eq!(linear_gain(&m(-24.0, -8.0, 6.0), true), Some(4.0));
        assert_eq!(linear_gain(&m(-16.5, -1.0, 6.0), true), Some(-3.5)); // turning down is always linear
        assert_eq!(linear_gain(&m(-24.0, -5.0, 6.0), true), None, "peaks would pass -3 dBTP");
        assert_eq!(linear_gain(&m(-24.0, -7.0, 6.0), true), None, "on the ceiling: inside the safety margin");
        assert!(linear_gain(&m(-24.0, -7.2, 6.0), true).is_some());
        assert_eq!(linear_gain(&m(-24.0, -8.0, 11.5), true), None, "range too wide for linear mode");
        assert_eq!(linear_gain(&m(-24.0, -8.0, 0.0), true), None, "loudnorm's LRA sentinel");
        assert_eq!(linear_gain(&R128 { peak: None, ..m(-24.0, -8.0, 6.0) }, true), None);
        // plain normalize: -23 LUFS, -1.5 dBTP
        assert_eq!(linear_gain(&m(-26.0, -6.0, 6.0), false), Some(3.0));
    }

    /// Speech-like level changes (LRA > 0) take the quick path, and land on ACX's
    /// numbers exactly like loudnorm's linear mode would.
    #[test]
    fn acx_quick_path_hits_the_targets() {
        let base = test_base("acx-fast");
        let dir = base.join("in");
        std::fs::create_dir_all(&dir).unwrap();
        let mut inputs = Vec::new();
        for (k, name) in ["Chapter 01.wav", "Chapter 02.wav"].iter().enumerate() {
            let path = dir.join(name);
            let status = Command::new("ffmpeg")
                .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
                .arg(format!(
                    "sine=frequency={}:duration=20:sample_rate=24000,volume='0.04+0.03*abs(sin(2*PI*t*0.4))':eval=frame",
                    200 + k * 50
                ))
                .args(["-c:a", "pcm_s16le"])
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success());
            inputs.push(Input {
                name: name.to_string(),
                path: path.to_string_lossy().to_string(),
                duration: 20.0,
                channels: 1,
                sampwidth: 2,
                framerate: 24000,
            });
        }
        let out_dir = base.join("out");
        let _ = std::fs::remove_dir_all(&out_dir);
        std::fs::create_dir_all(&out_dir).unwrap();
        let options = MergeOptions { acx_master: true, ..MergeOptions::default() };
        let mut runner = RealRunner;
        let mut seen: Vec<f64> = Vec::new();
        let mut progress = |pct: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| seen.push(pct);
        let mut logged: Vec<String> = Vec::new();
        let mut log = |m: &str, _: &str| logged.push(m.to_string());
        let output = out_dir.join("merged_output.wav");
        let (ok, wav, _) = do_merge(
            &mut runner,
            Some(&ffmpeg_bin()),
            &inputs,
            &output.to_string_lossy(),
            &options,
            &mut progress,
            &mut log,
            None,
            None,
        );
        assert!(ok, "merge failed: {}\n{}", wav, logged.join("\n"));
        assert!(
            logged.iter().any(|l| l.contains("loudnorm's linear mode")),
            "expected the quick path:\n{}",
            logged.join("\n")
        );
        assert!(!logged.iter().any(|l| l.contains("Analyzing loudness")));
        let check = Command::new("ffmpeg")
            .args(["-hide_banner", "-nostats", "-i", &wav, "-af", "ebur128=peak=true:framelog=quiet", "-f", "null", "-"])
            .output()
            .unwrap();
        let m = parse_ebur128_summary(&lines(&String::from_utf8_lossy(&check.stderr)));
        let (i, tp) = (m.i.unwrap(), m.peak.unwrap());
        assert!((i + 20.0).abs() <= 0.1, "integrated loudness {} should be -20 LUFS", i);
        assert!(tp <= -3.0, "true peak {} must stay under -3 dBTP", tp);
        let mut previous = 0.0;
        for pct in &seen {
            assert!(*pct >= previous - 0.001, "progress went backwards: {:?}", seen);
            previous = *pct;
        }
        assert_eq!(dot_files(&out_dir), Vec::<String>::new());
    }

    /// B6-3: with a crossfade the expected length already has the overlaps taken
    /// off, so the bar does not jump to the end before the file is done.
    #[test]
    fn crossfade_length_and_progress_are_honest() {
        let base = test_base("crossfade");
        let inputs = vec![
            tone_input(&base.join("in"), "Chapter 01.wav", 3.0),
            tone_input(&base.join("in"), "Chapter 02.wav", 3.0),
            tone_input(&base.join("in"), "Chapter 03.wav", 3.0),
        ];
        let out_dir = base.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let options = MergeOptions {
            tgt_framerate: 24000,
            tgt_channels: 1,
            auto_convert: true,
            crossfade_ms: 500,
            ..Default::default()
        };
        let mut runner = RealRunner;
        let mut seen: Vec<(f64, Option<f64>, Option<f64>)> = Vec::new();
        let mut progress = |pct: f64, elapsed: Option<f64>, total: Option<f64>, _s: Option<f64>, _m: Option<f64>| {
            seen.push((pct, elapsed, total));
        };
        let mut log = |_: &str, _: &str| {};
        let mut status = |_: &str| {};
        let output = out_dir.join("merged_output.wav");
        let (ok, wav, _stats) = do_merge(
            &mut runner,
            Some(&ffmpeg_bin()),
            &inputs,
            &output.to_string_lossy(),
            &options,
            &mut progress,
            &mut log,
            Some(&mut status),
            None,
        );
        assert!(ok, "merge failed: {}", wav);
        let (duration, _, _) = probe_duration(&wav);
        // 3 x 3 s minus two 0.5 s crossfades
        assert!(
            (duration - 8.0).abs() < 0.05,
            "crossfaded length should be 8 s, got {}",
            duration
        );
        assert_eq!(seen.last().map(|s| s.0), Some(100.0));
        let before_the_end = &seen[..seen.len() - 1];
        assert!(
            before_the_end.iter().all(|(pct, _, _)| *pct < 99.0),
            "the bar reached the end early: {:?}",
            before_the_end
        );
        let mut previous = 0.0;
        for (pct, _, _) in &seen {
            assert!(*pct >= previous - 0.001, "progress went backwards: {:?}", seen);
            previous = *pct;
        }
        // the total it reports is the real output length
        let reported = seen
            .iter()
            .filter_map(|(_, elapsed, total)| match (elapsed, total) {
                (Some(_), Some(total)) => Some(*total),
                _ => None,
            })
            .next();
        assert!(
            reported.map(|total| (total - 8.0).abs() < 0.05).unwrap_or(false),
            "progress total should be 8 s, got {:?}",
            reported
        );
    }

    /// B6-5: temp names are reserved, not created empty.
    #[test]
    fn temp_names_are_not_created_up_front() {
        let base = test_base("tempnames");
        let target = base.join("merged_output.wav");
        let first = temp_path_near(&target.to_string_lossy(), None).unwrap();
        let second = temp_path_near(&target.to_string_lossy(), None).unwrap();
        assert_ne!(first, second);
        assert!(!first.exists(), "nothing to clean up if the merge never starts");
        assert!(!second.exists());
        assert_eq!(first.parent().unwrap(), base.as_path());
        // it never creates folders either: preflight is what makes them, with a
        // message the user can read
        let missing = base.join("nope").join("x.wav");
        let _ = temp_path_near(&missing.to_string_lossy(), None);
        assert!(!base.join("nope").exists(), "no folder may appear here");
    }

    /// B1: a stem with non-ASCII letters must not panic in the chapter rule.
    #[test]
    fn chapter_names_with_non_ascii_do_not_panic() {
        for name in ["İChapter 01.wav", "ÄÖÜ chapter 02.wav", "chapter 3_2.wav"] {
            let input = Input {
                name: name.to_string(),
                duration: 1.0,
                ..Default::default()
            };
            let (chapters, _total) = chapter_timeline(&[input], &MergeOptions::default());
            assert_eq!(chapters.len(), 1);
            assert!(!chapters[0].0.is_empty());
        }
        // the continuation rule still works on plain ASCII
        let parts: Vec<Input> = ["Chapter 01.wav", "Chapter 01_2.wav", "Chapter 02.wav"]
            .iter()
            .map(|n| Input {
                name: n.to_string(),
                duration: 10.0,
                ..Default::default()
            })
            .collect();
        let (chapters, _total) = chapter_timeline(&parts, &MergeOptions::default());
        assert_eq!(chapters.len(), 2, "01 and 01_2 stay one chapter: {:?}", chapters);
        assert_eq!(chapters[0].0, "Chapter 01");
    }

    // ── cancel ──────────────────────────────────────────────────────────────

    #[test]
    fn cancel_stops_promptly_and_leaves_no_temp_files() {
        let base = test_base("cancel");
        let input = base.join("long.wav");
        make_tone(&input, 600.0, 24000, 1); // ten minutes
        let out_dir = base.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let output = out_dir.join("merged_output.wav");

        let inputs = vec![Input {
            name: "long.wav".into(),
            path: input.to_string_lossy().to_string(),
            duration: 600.0,
            channels: 1,
            sampwidth: 2,
            framerate: 24000,
        }];
        let options = MergeOptions {
            tgt_framerate: 24000,
            tgt_channels: 1,
            auto_convert: true,
            acx_master: true, // two loudnorm passes: plenty of time to cancel
            silence_ms: 0,
            ..Default::default()
        };

        let cancel = AtomicBool::new(false);
        let flag = &cancel;
        let out_str = output.to_string_lossy().to_string();
        let ffmpeg = find_ffmpeg(&manifest_dir()).expect("ffmpeg");
        let started = std::time::Instant::now();
        let result = std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                let mut runner = RealRunner;
                let mut progress =
                    |_: f64, _: Option<f64>, _: Option<f64>, _: Option<f64>, _: Option<f64>| {};
                let mut log = |_: &str, _: &str| {};
                let mut status = |_: &str| {};
                do_merge(
                    &mut runner,
                    Some(&ffmpeg),
                    &inputs,
                    &out_str,
                    &options,
                    &mut progress,
                    &mut log,
                    Some(&mut status),
                    Some(flag),
                )
            });
            std::thread::sleep(Duration::from_millis(1000));
            let stopped_at = std::time::Instant::now();
            cancel.store(true, Ordering::Relaxed);
            let value = handle.join().expect("merge thread");
            (value, stopped_at.elapsed(), started.elapsed())
        });
        let ((ok, message, _stats), stop_latency, total) = result;
        println!(
            "cancel: launched, stopped after 1 s, merge returned in {:?} (whole run {:?})",
            stop_latency, total
        );
        assert!(!ok, "a cancelled merge must not report success");
        assert_eq!(message, "Cancelled");
        assert!(
            stop_latency < Duration::from_secs(2),
            "cancel took {:?} (whole run {:?})",
            stop_latency,
            total
        );

        // Nothing left behind next to the output.
        let leftovers: Vec<String> = std::fs::read_dir(&out_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n != "merged_output.wav")
            .collect();
        println!(
            "cancel: exit ok={} message={:?}, files left next to the output: {:?}",
            ok, message, leftovers
        );
        assert!(leftovers.is_empty(), "temp files left: {:?}", leftovers);
        assert!(
            !output.exists() || std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0) == 0,
            "a cancelled run must not publish a partial file"
        );

        // The stage the window ends up in.
        assert_eq!(
            crate::state::final_stage(false, true, false, false),
            ("stopped", "Cancelled")
        );
    }
}
