//! The app's state and the JSON the UI draws.
//!
//! Port of the state half of `wav_merger/wav_web.py` (`STATE`, `snapshot`,
//! `file_payload`, `format_progress_detail`) plus the list operations from
//! `Handler.action` / `move_selected`.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::engine::{Input, MergeOptions};
use crate::paths;
use crate::wavinfo::{get_wav_info, secs_to_hms, WavInfo};

/// One file in the list.
#[derive(Clone, Debug)]
pub struct Track {
    pub info: WavInfo,
}

impl Track {
    pub fn as_input(&self) -> Input {
        Input {
            name: self.info.name.clone(),
            path: self.info.path.clone(),
            duration: self.info.duration,
            channels: self.info.channels,
            sampwidth: self.info.sampwidth,
            framerate: self.info.framerate,
        }
    }
}

/// The UI's merge options — the same keys the web page posted.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Options {
    pub sample_rate: u32,
    pub channels: u32,
    pub bit_depth: u32,
    pub speed: f64,
    pub gain: f64,
    pub auto_convert: bool,
    pub acx: bool,
    pub m4b: bool,
    pub bitrate: u32,
    pub normalize_master: bool,
    pub trim_silence: bool,
    pub trim_threshold: f64,
    pub headroom: f64,
    pub fade_in_ms: u32,
    pub fade_out_ms: u32,
    pub gap_ms: u32,
    pub crossfade_ms: u32,
}

impl Default for Options {
    /// `config()` in wav_web.py with the page's default checkboxes.
    fn default() -> Self {
        Options {
            sample_rate: 44100,
            channels: 2,
            bit_depth: 16,
            speed: 1.0,
            gain: 0.0,
            auto_convert: true,
            acx: true,
            m4b: false,
            bitrate: 64,
            normalize_master: false,
            trim_silence: false,
            trim_threshold: -55.0,
            headroom: -1.0,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gap_ms: 0,
            crossfade_ms: 0,
        }
    }
}

impl Options {
    /// Exactly the dict `Handler.start` builds.
    pub fn to_merge_options(&self) -> MergeOptions {
        MergeOptions {
            tgt_framerate: self.sample_rate,
            tgt_channels: self.channels,
            tgt_sampwidth: self.bit_depth / 8,
            auto_convert: self.auto_convert,
            normalize_master: self.normalize_master,
            trim_silence: self.trim_silence,
            trim_threshold_db: self.trim_threshold as i64,
            headroom_db: self.headroom,
            gain_db: self.gain,
            fade_in_ms: self.fade_in_ms,
            fade_out_ms: self.fade_out_ms,
            silence_ms: self.gap_ms,
            crossfade_ms: self.crossfade_ms,
            acx_master: self.acx,
            speed: if self.speed == 0.0 { 1.0 } else { self.speed },
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileJson {
    pub index: usize,
    pub name: String,
    pub path: String,
    pub duration: String,
    pub seconds: f64,
    pub sample_rate: u32,
    pub channels: u32,
    pub bits: u32,
    pub size: u64,
    pub size_text: String,
    pub mismatch: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepJson {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StateJson {
    pub files: Vec<FileJson>,
    pub count: usize,
    pub duration: String,
    pub seconds: f64,
    pub size_bytes: u64,
    pub size_text: String,
    pub output: String,
    pub output_name: String,
    pub output_dir: String,
    pub running: bool,
    pub stage: String,
    pub status: String,
    pub progress: f64,
    pub m4b_progress: f64,
    pub progress_detail: String,
    pub m4b_detail: String,
    pub speed: f64,
    pub eta_seconds: Option<f64>,
    pub exit_code: Option<i32>,
    pub wav_ready: bool,
    pub last_wav: String,
    pub m4b_output: String,
    pub ffmpeg_found: bool,
    /// The steps this run does, in order, and where it is in them.
    pub steps: Vec<StepJson>,
    pub step: String,
    pub step_progress: f64,
    pub step_elapsed: Option<f64>,
    pub step_total: Option<f64>,
}

/// `format_progress_detail` from wav_web.py.
pub fn format_progress_detail(
    elapsed: Option<f64>,
    total: Option<f64>,
    speed: Option<f64>,
    size_mb: Option<f64>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let (Some(elapsed), Some(total)) = (elapsed, total) {
        if total != 0.0 {
            parts.push(format!("{} / {}", secs_to_hms(elapsed), secs_to_hms(total)));
        }
    }
    if let Some(speed) = speed {
        if speed != 0.0 {
            parts.push(format!("{:.1}x", speed));
        }
    }
    if let Some(size_mb) = size_mb {
        parts.push(format!("{} MB", thousands(size_mb.round() as i64)));
    }
    if let (Some(elapsed), Some(speed), Some(total)) = (elapsed, speed, total) {
        if elapsed != 0.0 && speed > 0.0 && total != 0.0 && elapsed < total {
            parts.push(format!("ETA {}", secs_to_hms((total - elapsed) / speed)));
        }
    }
    parts.join(" · ")
}

/// Lock a mutex even if a panic happened while it was held: recovering the last
/// consistent state beats panicking every later command.
pub fn lock_recovering<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The stage/status pair a finished run ends in (`run_merge` in main.rs).
pub fn final_stage(
    ok: bool,
    cancelled: bool,
    wav_ready: bool,
    do_m4b: bool,
) -> (&'static str, &'static str) {
    if ok && !cancelled {
        ("done", "Complete")
    } else if cancelled {
        ("stopped", "Cancelled")
    } else if wav_ready && do_m4b {
        ("error", "WAV complete — M4B export failed")
    } else {
        ("error", "Error")
    }
}

/// `1,234` like Python's `{:,.0f}`.
fn thousands(value: i64) -> String {
    let text = value.abs().to_string();
    let mut out = String::new();
    for (i, ch) in text.chars().enumerate() {
        if i > 0 && (text.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if value < 0 {
        format!("-{}", out)
    } else {
        out
    }
}

/// Everything the window shows and the worker changes.
pub struct AppState {
    pub files: Vec<Track>,
    pub output: String,
    pub running: bool,
    pub stage: String,
    pub status: String,
    pub progress: f64,
    pub m4b_progress: f64,
    pub progress_detail: String,
    pub m4b_detail: String,
    pub speed: f64,
    pub eta_seconds: Option<f64>,
    pub exit_code: Option<i32>,
    pub wav_ready: bool,
    pub last_wav: String,
    pub m4b_output: String,
    pub cancel: Option<Arc<AtomicBool>>,
    pub ffmpeg: Option<String>,
    pub merge_options: MergeOptions,
    pub steps: Vec<StepJson>,
    pub step: String,
    pub step_progress: f64,
    pub step_elapsed: Option<f64>,
    pub step_total: Option<f64>,
}

impl Default for AppState {
    fn default() -> Self {
        let root = paths::repo_root();
        AppState {
            files: Vec::new(),
            output: String::new(),
            running: false,
            stage: "idle".into(),
            status: "Ready".into(),
            progress: 0.0,
            m4b_progress: 0.0,
            progress_detail: String::new(),
            m4b_detail: String::new(),
            speed: 0.0,
            eta_seconds: None,
            exit_code: None,
            wav_ready: false,
            last_wav: String::new(),
            m4b_output: String::new(),
            cancel: None,
            ffmpeg: crate::engine::find_ffmpeg(&root),
            merge_options: MergeOptions::default(),
            steps: Vec::new(),
            step: String::new(),
            step_progress: 0.0,
            step_elapsed: None,
            step_total: None,
        }
    }
}

impl AppState {
    pub fn paths(&self) -> Vec<String> {
        self.files.iter().map(|f| f.info.path.clone()).collect()
    }

    pub fn snapshot(&self) -> StateJson {
        let total_seconds: f64 = self.files.iter().map(|f| f.info.duration).sum();
        let total_size: u64 = self.files.iter().map(|f| f.info.size).sum();
        let first = self.files.first();
        let files: Vec<FileJson> = self
            .files
            .iter()
            .enumerate()
            .map(|(index, track)| {
                let info = &track.info;
                let bits = info.sampwidth as u32 * 8;
                let mismatch = match first {
                    Some(first) => {
                        first.info.framerate != info.framerate
                            || first.info.channels != info.channels
                            || first.info.sampwidth != info.sampwidth
                    }
                    None => false,
                };
                FileJson {
                    index,
                    name: info.name.clone(),
                    path: info.path.clone(),
                    duration: secs_to_hms(info.duration),
                    seconds: info.duration,
                    sample_rate: info.framerate,
                    channels: info.channels as u32,
                    bits,
                    size: info.size,
                    size_text: format!("{:.1} MB", info.size as f64 / (1024.0 * 1024.0)),
                    mismatch,
                }
            })
            .collect();
        let output_name = Path::new(&self.output)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let output_dir = Path::new(&self.output)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        StateJson {
            count: files.len(),
            files,
            duration: secs_to_hms(total_seconds),
            seconds: total_seconds,
            size_bytes: total_size,
            size_text: format!("{:.1} MB", total_size as f64 / (1024.0 * 1024.0)),
            output: self.output.clone(),
            output_name,
            output_dir,
            running: self.running,
            stage: self.stage.clone(),
            status: self.status.clone(),
            progress: self.progress,
            m4b_progress: self.m4b_progress,
            progress_detail: self.progress_detail.clone(),
            m4b_detail: self.m4b_detail.clone(),
            speed: self.speed,
            eta_seconds: self.eta_seconds,
            exit_code: self.exit_code,
            wav_ready: self.wav_ready,
            last_wav: self.last_wav.clone(),
            m4b_output: self.m4b_output.clone(),
            ffmpeg_found: self.ffmpeg.is_some(),
            steps: self.steps.clone(),
            step: self.step.clone(),
            step_progress: self.step_progress,
            step_elapsed: self.step_elapsed,
            step_total: self.step_total,
        }
    }

    /// Add WAV files and folders. Returns (added, skipped for not being WAVs,
    /// skipped for another reason).
    pub fn add_paths(&mut self, raw_paths: &[String]) -> (usize, usize, usize) {
        let mut wanted: Vec<String> = Vec::new();
        let mut not_wav = 0usize;
        for raw in raw_paths {
            let path = PathBuf::from(raw);
            if path.is_dir() {
                match paths::wav_files_in_folder(&path) {
                    Ok(found) => wanted.extend(found),
                    Err(_) => not_wav += 1,
                }
            } else if path.is_file() {
                if path
                    .extension()
                    .map(|e| e.to_string_lossy().eq_ignore_ascii_case("wav"))
                    .unwrap_or(false)
                {
                    wanted.push(path.to_string_lossy().to_string());
                } else {
                    not_wav += 1;
                }
            } else {
                not_wav += 1;
            }
        }

        let mut added = 0usize;
        let mut other_skipped = 0usize;
        for raw in wanted {
            let path = PathBuf::from(&raw);
            let abs = if path.is_absolute() {
                path.clone()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(&path))
                    .unwrap_or(path.clone())
            };
            let abs_str = abs.to_string_lossy().to_string();
            if self.files.iter().any(|f| f.info.path == abs_str) {
                other_skipped += 1; // already in the list
                continue;
            }
            match get_wav_info(&abs) {
                Ok(info) => {
                    self.files.push(Track { info });
                    added += 1;
                }
                Err(_) => other_skipped += 1,
            }
        }

        if added > 0 && self.output.is_empty() {
            let folder = paths::default_folder(&self.paths());
            self.output = folder
                .join("merged_output.wav")
                .to_string_lossy()
                .to_string();
        }
        (added, not_wav, other_skipped)
    }

    pub fn remove(&mut self, indices: &[usize]) {
        let mut sorted: Vec<usize> = indices.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        for index in sorted.into_iter().rev() {
            if index < self.files.len() {
                self.files.remove(index);
            }
        }
    }

    /// `move_selected`: the selection moves as one block and keeps its order, the
    /// way a list widget does it. A gappy selection stays gappy-free: rows between
    /// the picked ones keep their place relative to the block only if they were
    /// already outside it.
    pub fn move_items(&mut self, indices: &[usize], delta: i32) {
        if indices.is_empty() || delta == 0 {
            return;
        }
        let len = self.files.len();
        let mut picked: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|i| *i < len)
            .collect::<std::collections::BTreeSet<usize>>()
            .into_iter()
            .collect();
        if picked.is_empty() {
            return;
        }
        let start = (picked[0] as i64 + delta as i64)
            .clamp(0, (len - picked.len()) as i64) as usize;
        if start == picked[0] {
            return; // already against the edge
        }
        let block: Vec<Track> = picked.iter().map(|i| self.files[*i].clone()).collect();
        for index in picked.iter().rev() {
            self.files.remove(*index);
        }
        for (offset, item) in block.into_iter().enumerate() {
            self.files.insert(start + offset, item);
        }
        picked.clear();
    }

    /// Move one row from `from` to `to` (insert before `to`), like drag-reorder.
    pub fn reorder(&mut self, from: usize, to: usize) {
        if from >= self.files.len() || to > self.files.len() || from == to {
            return;
        }
        let item = self.files.remove(from);
        let target = if to > from { to - 1 } else { to };
        self.files.insert(target.min(self.files.len()), item);
    }

    /// Natural order by name (`Track 2` before `Track 10`).
    pub fn sort(&mut self) {
        self.files.sort_by(|a, b| {
            paths::natural_key(&a.info.name).cmp(&paths::natural_key(&b.info.name))
        });
    }

    pub fn shuffle(&mut self) {
        fastrand::shuffle(&mut self.files);
    }

    pub fn clear(&mut self) {
        self.files.clear();
    }

    /// Commands that change the list are refused while a merge is running: the
    /// worker holds its own copy, so the merge would not even use the new order.
    pub fn mutation_refusal(&self) -> Option<String> {
        if self.running {
            Some("A merge is running. Stop it before changing the file list.".to_string())
        } else {
            None
        }
    }

    /// Where "Open output" goes: the finished WAV, else the chosen output, else the
    /// folder new files land in. None when there is nowhere to go yet.
    pub fn output_folder(&self) -> Option<PathBuf> {
        if !self.last_wav.is_empty() {
            if let Some(parent) = Path::new(&self.last_wav).parent() {
                return Some(parent.to_path_buf());
            }
        }
        if !self.output.is_empty() {
            let expanded = crate::paths::expand_home(&self.output);
            if let Some(parent) = Path::new(&expanded).parent() {
                if !parent.as_os_str().is_empty() {
                    return Some(parent.to_path_buf());
                }
            }
        }
        if self.files.is_empty() {
            return None;
        }
        Some(crate::paths::default_folder(&self.paths()))
    }

    /// A run that died (a panic, or a worker that could not finish) must not leave
    /// the window stuck on "running".
    pub fn end_with_error(&mut self, message: &str) {
        self.running = false;
        self.cancel = None;
        self.exit_code = Some(1);
        self.stage = "error".to_string();
        self.status = message.to_string();
        self.progress_detail.clear();
        self.m4b_detail.clear();
        self.speed = 0.0;
        self.eta_seconds = None;
    }

    pub fn cancel_flag(&self) -> Option<Arc<AtomicBool>> {
        self.cancel.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wavinfo::WavInfo;

    fn track(name: &str) -> Track {
        Track {
            info: WavInfo {
                path: format!("/tmp/{}", name),
                name: name.to_string(),
                channels: 1,
                sampwidth: 2,
                framerate: 24000,
                n_frames: 24000,
                duration: 1.0,
                size: 48044,
            },
        }
    }

    fn state_with(names: &[&str]) -> AppState {
        let mut state = AppState::default();
        state.files = names.iter().map(|n| track(n)).collect();
        state
    }

    fn names(state: &AppState) -> Vec<String> {
        state.files.iter().map(|f| f.info.name.clone()).collect()
    }

    #[test]
    fn move_selected_up_and_down() {
        let mut s = state_with(&["a", "b", "c", "d"]);
        s.move_items(&[1], -1);
        assert_eq!(names(&s), vec!["b", "a", "c", "d"]);
        s.move_items(&[0], -1); // already at the top
        assert_eq!(names(&s), vec!["b", "a", "c", "d"]);
        s.move_items(&[3], 1); // already at the bottom
        assert_eq!(names(&s), vec!["b", "a", "c", "d"]);
        s.move_items(&[2], 1);
        assert_eq!(names(&s), vec!["b", "a", "d", "c"]);
        // a contiguous block moves together
        let mut s = state_with(&["a", "b", "c", "d"]);
        s.move_items(&[1, 2], -1);
        assert_eq!(names(&s), vec!["b", "c", "a", "d"]);
        s.move_items(&[0, 1], 1);
        assert_eq!(names(&s), vec!["a", "b", "c", "d"]);
        // out of range indices are ignored
        let mut s = state_with(&["a", "b"]);
        s.move_items(&[5], -1);
        s.move_items(&[], 1);
        assert_eq!(names(&s), vec!["a", "b"]);
    }

    #[test]
    fn reorder_and_remove() {
        let mut s = state_with(&["a", "b", "c", "d"]);
        s.reorder(0, 3); // a before index 3 -> after c
        assert_eq!(names(&s), vec!["b", "c", "a", "d"]);
        s.reorder(3, 0);
        assert_eq!(names(&s), vec!["d", "b", "c", "a"]);
        s.reorder(1, 1);
        s.reorder(9, 0);
        assert_eq!(names(&s), vec!["d", "b", "c", "a"]);
        s.remove(&[1, 2]);
        assert_eq!(names(&s), vec!["d", "a"]);
        s.remove(&[99]);
        assert_eq!(names(&s), vec!["d", "a"]);
    }

    #[test]
    fn sort_is_natural_and_clear_empties() {
        let mut s = state_with(&["Track 10.wav", "Track 2.wav", "track 1.wav"]);
        s.sort();
        assert_eq!(names(&s), vec!["track 1.wav", "Track 2.wav", "Track 10.wav"]);
        s.clear();
        assert!(s.files.is_empty());
        assert_eq!(s.snapshot().count, 0);
    }

    #[test]
    fn first_add_picks_the_output_next_to_the_files() {
        let dir = std::env::temp_dir().join(format!("wav-forge-add-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["Track 2.wav", "Track 10.wav"] {
            let path = dir.join(name);
            let data_len = 2400u32 * 2;
            let mut out = Vec::new();
            out.extend_from_slice(b"RIFF");
            out.extend_from_slice(&(36 + data_len).to_le_bytes());
            out.extend_from_slice(b"WAVEfmt ");
            out.extend_from_slice(&16u32.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&24000u32.to_le_bytes());
            out.extend_from_slice(&48000u32.to_le_bytes());
            out.extend_from_slice(&2u16.to_le_bytes());
            out.extend_from_slice(&16u16.to_le_bytes());
            out.extend_from_slice(b"data");
            out.extend_from_slice(&data_len.to_le_bytes());
            out.resize(out.len() + data_len as usize, 0);
            std::fs::write(&path, out).unwrap();
        }
        let mut state = AppState::default();
        assert!(state.output.is_empty());
        // a folder is added with its WAVs in natural order, and the output lands beside them
        let (added, not_wav, _) = state.add_paths(&[dir.to_string_lossy().to_string()]);
        assert_eq!((added, not_wav), (2, 0));
        assert_eq!(names(&state), vec!["Track 2.wav", "Track 10.wav"]);
        assert_eq!(state.output, dir.join("merged_output.wav").to_string_lossy());
        // adding the same files again changes nothing
        let (added, _, skipped) = state.add_paths(&[dir.to_string_lossy().to_string()]);
        assert_eq!((added, skipped), (0, 2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B6-4: a gappy selection moves as one block and keeps its order.
    #[test]
    fn move_selection_as_a_block() {
        let mut s = state_with(&["a", "b", "c", "d", "e"]);
        s.move_items(&[0, 2], 1);
        assert_eq!(names(&s), vec!["b", "a", "c", "d", "e"]);
        // the picked rows kept their relative order and are now adjacent
        assert_eq!(names(&s)[0..2], ["b", "a"]);
        // b and d jump over a and c as one block, in their own order
        let mut s = state_with(&["a", "b", "c", "d", "e"]);
        s.move_items(&[1, 3], -1);
        assert_eq!(names(&s), vec!["b", "d", "a", "c", "e"]);
        // c and e slide up past b together, keeping c before e
        let mut s = state_with(&["a", "b", "c", "d", "e"]);
        s.move_items(&[2, 4], -1);
        assert_eq!(names(&s), vec!["a", "c", "e", "b", "d"]);
        // a selection against an edge does not move
        let mut s = state_with(&["a", "b", "c"]);
        s.move_items(&[0, 1], -1);
        assert_eq!(names(&s), vec!["a", "b", "c"]);
        s.move_items(&[1, 2], 1);
        assert_eq!(names(&s), vec!["a", "b", "c"]);
        // duplicates and out-of-range indices are harmless
        let mut s = state_with(&["a", "b"]);
        s.move_items(&[1, 1, 9], -1);
        assert_eq!(names(&s), vec!["b", "a"]);
    }

    /// B3: three hundred files in one folder is a normal audiobook.
    #[test]
    fn a_three_hundred_file_list_works() {
        let dir = std::env::temp_dir().join(format!("wav-forge-many-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let data_len = 2400u32 * 2;
        let mut header = Vec::new();
        header.extend_from_slice(b"RIFF");
        header.extend_from_slice(&(36 + data_len).to_le_bytes());
        header.extend_from_slice(b"WAVEfmt ");
        header.extend_from_slice(&16u32.to_le_bytes());
        header.extend_from_slice(&1u16.to_le_bytes());
        header.extend_from_slice(&1u16.to_le_bytes());
        header.extend_from_slice(&24000u32.to_le_bytes());
        header.extend_from_slice(&48000u32.to_le_bytes());
        header.extend_from_slice(&2u16.to_le_bytes());
        header.extend_from_slice(&16u16.to_le_bytes());
        header.extend_from_slice(b"data");
        header.extend_from_slice(&data_len.to_le_bytes());
        header.resize(header.len() + data_len as usize, 0);
        for n in 1..=300 {
            std::fs::write(dir.join(format!("Chapter {}.wav", n)), &header).unwrap();
        }
        let mut state = AppState::default();
        let (added, not_wav, _) = state.add_paths(&[dir.to_string_lossy().to_string()]);
        assert_eq!((added, not_wav), (300, 0));
        state.sort();
        // natural order: Chapter 2 before Chapter 10
        assert_eq!(names(&state)[1], "Chapter 2.wav");
        assert_eq!(names(&state)[9], "Chapter 10.wav");
        // shuffle and back to a stable order
        state.shuffle();
        assert_eq!(state.files.len(), 300);
        state.sort();
        assert_eq!(names(&state)[0], "Chapter 1.wav");
        // moving the ends around does not lose a file
        state.move_items(&[0], 1);
        assert_eq!(names(&state)[1], "Chapter 1.wav");
        state.move_items(&[299], -1);
        assert_eq!(names(&state)[298], "Chapter 300.wav");
        state.remove(&[0]);
        assert_eq!(state.files.len(), 299);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B2: the list cannot change under a running merge.
    #[test]
    fn list_changes_are_refused_while_running() {
        let mut s = state_with(&["a.wav"]);
        assert!(s.mutation_refusal().is_none());
        s.running = true;
        let message = s.mutation_refusal().expect("refused while running");
        assert!(message.contains("merge is running"));
        s.running = false;
        assert!(s.mutation_refusal().is_none());
    }

    /// B7: "Open output" always has somewhere to go once there is work on screen.
    #[test]
    fn open_output_finds_a_folder() {
        let mut s = AppState::default();
        assert!(s.output_folder().is_none(), "nothing to open yet");
        let dir = std::env::temp_dir().join(format!("wav-forge-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // only the output is set: the folder is still opened
        s.output = dir.join("merged_output.wav").to_string_lossy().to_string();
        assert_eq!(s.output_folder(), Some(dir.clone()));
        // a finished file wins over the typed name
        s.last_wav = dir.join("Book.wav").to_string_lossy().to_string();
        assert_eq!(s.output_folder(), Some(dir.clone()));
        // with neither, the folder of the first listed file
        let mut s = AppState::default();
        s.files = vec![track("a.wav")];
        s.output.clear();
        assert_eq!(s.output_folder(), Some(std::path::PathBuf::from("/tmp")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B1: a panic while the state was held must not poison every later command.
    #[test]
    fn poisoned_lock_still_works() {
        let mutex = std::sync::Mutex::new(state_with(&["a.wav"]));
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let armed = flag.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let guard = mutex.lock().unwrap();
            armed.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = &*guard;
            panic!("something inside the lock went wrong")
        }));
        assert!(flag.load(std::sync::atomic::Ordering::SeqCst));
        assert!(mutex.is_poisoned(), "the test must actually poison it");
        let guard = lock_recovering(&mutex);
        assert_eq!(guard.snapshot().count, 1, "state recovered, not lost");
    }

    /// B1: however a run dies, the window must not stay on "running".
    #[test]
    fn a_dead_run_ends_as_an_error() {
        let mut s = state_with(&["a.wav"]);
        s.running = true;
        s.stage = "merge".into();
        s.end_with_error("The merge stopped with an internal error.");
        let snapshot = s.snapshot();
        assert!(!snapshot.running);
        assert_eq!(snapshot.stage, "error");
        assert_eq!(snapshot.exit_code, Some(1));
        assert!(snapshot.status.contains("internal error"));
        // and the file list is untouched, so the user can retry
        assert_eq!(snapshot.count, 1);
    }

    #[test]
    fn progress_detail_like_the_web_ui() {
        assert_eq!(
            format_progress_detail(Some(12.5), Some(65.0), Some(2.34), Some(1234.4)),
            "0:12.50 / 1:05.00 · 2.3x · 1,234 MB · ETA 0:22.44"
        );
        assert_eq!(format_progress_detail(None, None, None, None), "");
        // the speed is still shown; the ETA is not, because the run is at its end
        assert_eq!(
            format_progress_detail(Some(1.0), Some(1.0), Some(1.0), None),
            "0:01.00 / 0:01.00 · 1.0x"
        );
    }

    #[test]
    fn snapshot_reports_mismatches_and_totals() {
        let mut s = state_with(&["a.wav", "b.wav"]);
        s.files[1].info.framerate = 44100;
        s.files[1].info.channels = 2;
        let snap = s.snapshot();
        assert_eq!(snap.count, 2);
        assert!(snap.files[1].mismatch);
        assert!(!snap.files[0].mismatch);
        assert_eq!(snap.duration, "0:02.00");
        assert_eq!(snap.seconds, 2.0);
        assert_eq!(snap.size_bytes, 96088);
        assert_eq!(snap.stage, "idle");
        assert_eq!(snap.exit_code, None);
    }
}
