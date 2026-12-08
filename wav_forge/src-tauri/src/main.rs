//! WAV Forge — Tauri v2 shell around the merge engine.
//!
//! Commands mirror what the old Python web UI could do (`wav_web.py`'s
//! `Handler.action`), and the window renders `ui/index.html`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod paths;
mod state;
mod wavinfo;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, DragDropEvent, Emitter, Manager, WindowEvent};
use tauri_plugin_dialog::DialogExt;

use state::{format_progress_detail, AppState, Options, StateJson, StepJson};

/// At most this often are "state" events sent while a merge runs.
const EMIT_INTERVAL: Duration = Duration::from_millis(125);

#[derive(Clone)]
pub struct Shared {
    app: AppHandle,
    state: Arc<Mutex<AppState>>,
    last_emit: Arc<Mutex<Instant>>,
    drop_hover: Arc<Mutex<bool>>,
}

impl Shared {
    fn new(app: AppHandle) -> Self {
        Shared {
            app,
            state: Arc::new(Mutex::new(AppState::default())),
            last_emit: Arc::new(Mutex::new(Instant::now() - EMIT_INTERVAL)),
            drop_hover: Arc::new(Mutex::new(false)),
        }
    }

    fn snapshot(&self) -> StateJson {
        state::lock_recovering(&self.state).snapshot()
    }

    /// Send the state to the window. Throttled, except for the final one.
    fn emit_state(&self, force: bool) {
        {
            let mut last = state::lock_recovering(&self.last_emit);
            if !force && last.elapsed() < EMIT_INTERVAL {
                return;
            }
            *last = Instant::now();
        }
        let snapshot = self.snapshot();
        let _ = self.app.emit("state", snapshot);
    }

    fn log(&self, message: &str, tag: &str) {
        let _ = self.app.emit(
            "log",
            serde_json::json!({ "time": now_hms(), "message": message, "tag": tag }),
        );
    }

    fn set_drop_hover(&self, value: bool) {
        let mut hover = state::lock_recovering(&self.drop_hover);
        if *hover == value {
            return;
        }
        *hover = value;
        let _ = self.app.emit("drop-hover", value);
    }
}

/// `HH:MM:SS` in local time, like Python's `time.strftime("%H:%M:%S")`.
fn now_hms() -> String {
    #[repr(C)]
    struct Tm {
        tm_sec: i32,
        tm_min: i32,
        tm_hour: i32,
        tm_mday: i32,
        tm_mon: i32,
        tm_year: i32,
        tm_wday: i32,
        tm_yday: i32,
        tm_isdst: i32,
        tm_gmtoff: i64,
        tm_zone: *const i8,
    }
    extern "C" {
        fn localtime_r(time: *const i64, result: *mut Tm) -> *mut Tm;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut tm = Tm {
        tm_sec: 0,
        tm_min: 0,
        tm_hour: 0,
        tm_mday: 0,
        tm_mon: 0,
        tm_year: 0,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null(),
    };
    let ok = unsafe { !localtime_r(&now, &mut tm).is_null() };
    if !ok {
        return String::from("00:00:00");
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

// ══════════════════════════════════════════════════════════════════
//  COMMANDS
// ══════════════════════════════════════════════════════════════════

#[derive(Serialize)]
pub struct AddResult {
    state: StateJson,
    message: String,
}

/// Commands that change the list are refused while a merge is running: the worker
/// already holds its own copy, so the change would not even reach the merge.
fn refusal(shared: &Shared) -> Option<StateJson> {
    let message = state::lock_recovering(&shared.state).mutation_refusal();
    message.map(|message| {
        shared.log(&message, "warning");
        shared.snapshot()
    })
}

#[tauri::command]
fn get_state(shared: tauri::State<Shared>) -> StateJson {
    shared.snapshot()
}

/// Files and folders from the drop handler, the dialog or the command line.
#[tauri::command]
fn add_paths(shared: tauri::State<Shared>, paths: Vec<String>) -> AddResult {
    if let Some(snapshot) = refusal(&shared) {
        return AddResult {
            state: snapshot,
            message: "A merge is running. Stop it before changing the file list.".to_string(),
        };
    }
    let message = {
        let mut st = state::lock_recovering(&shared.state);
        let (added, not_wav, _other) = st.add_paths(&paths);
        let mut message = if added > 0 {
            format!("Added {} files.", added)
        } else {
            "Nothing new to add.".to_string()
        };
        if not_wav > 0 {
            message.push_str(&format!(" Skipped {} that aren't WAV files.", not_wav));
        }
        if added > 0 {
            shared.log(&format!("Added {} file(s).", added), "success");
        }
        message
    };
    shared.emit_state(true);
    AddResult {
        state: shared.snapshot(),
        message,
    }
}

async fn pick_dialog_paths(shared: &tauri::State<'_, Shared>, kind: &str) -> Result<Vec<String>, String> {
    let (folder, output) = {
        let st = state::lock_recovering(&shared.state);
        (paths::default_folder(&st.paths()), st.output.clone())
    };
    let dialog = shared.app.dialog().file();
    let picked: Vec<String> = match kind {
        "files" => dialog
            .set_directory(&folder)
            .add_filter("WAV files", &["wav"])
            .blocking_pick_files()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| p.into_path().ok())
            .map(|p| p.to_string_lossy().to_string())
            .collect(),
        "folder" => dialog
            .set_directory(&folder)
            .blocking_pick_folder()
            .and_then(|p| p.into_path().ok())
            .map(|p| vec![p.to_string_lossy().to_string()])
            .unwrap_or_default(),
        _ => {
            let start = if output.is_empty() {
                folder.join("merged_output.wav")
            } else {
                std::path::PathBuf::from(&output)
            };
            dialog
                .set_directory(start.parent().map(|p| p.to_path_buf()).unwrap_or(folder))
                .set_file_name(
                    start
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "merged_output.wav".to_string()),
                )
                .add_filter("WAV files", &["wav"])
                .blocking_save_file()
                .and_then(|p| p.into_path().ok())
                .map(|p| vec![p.to_string_lossy().to_string()])
                .unwrap_or_default()
        }
    };
    Ok(picked)
}

#[tauri::command]
async fn pick_files(shared: tauri::State<'_, Shared>) -> Result<StateJson, String> {
    if let Some(snapshot) = refusal(&shared) {
        return Ok(snapshot);
    }
    let picked = pick_dialog_paths(&shared, "files").await?;
    if !picked.is_empty() {
        let mut st = state::lock_recovering(&shared.state);
        st.add_paths(&picked);
        drop(st);
        shared.emit_state(true);
    }
    Ok(shared.snapshot())
}

#[tauri::command]
async fn pick_folder(shared: tauri::State<'_, Shared>) -> Result<StateJson, String> {
    if let Some(snapshot) = refusal(&shared) {
        return Ok(snapshot);
    }
    let picked = pick_dialog_paths(&shared, "folder").await?;
    for folder in picked {
        let found = paths::wav_files_in_folder(std::path::Path::new(&folder)).unwrap_or_default();
        {
            let mut st = state::lock_recovering(&shared.state);
            if found.is_empty() {
                shared.log(&format!("No WAV files found in folder: {}", folder), "warning");
            } else {
                st.add_paths(&found);
                let name = std::path::Path::new(&folder)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| folder.clone());
                shared.log(&format!("Added WAV files from folder: {}", name), "success");
            }
        }
    }
    shared.emit_state(true);
    Ok(shared.snapshot())
}

#[tauri::command]
async fn pick_output(shared: tauri::State<'_, Shared>) -> Result<StateJson, String> {
    if let Some(snapshot) = refusal(&shared) {
        return Ok(snapshot);
    }
    let picked = pick_dialog_paths(&shared, "output").await?;
    if let Some(path) = picked.first() {
        {
            let mut st = state::lock_recovering(&shared.state);
            let files = st.paths();
            let current = st.output.clone();
            st.output = paths::resolve_output_path(path, &files, &current);
        }
        shared.emit_state(true);
    }
    Ok(shared.snapshot())
}

#[tauri::command]
fn set_output(shared: tauri::State<Shared>, value: String) -> StateJson {
    if let Some(snapshot) = refusal(&shared) {
        return snapshot;
    }
    {
        let mut st = state::lock_recovering(&shared.state);
        let files = st.paths();
        let current = st.output.clone();
        st.output = paths::resolve_output_path(&value, &files, &current);
    }
    shared.emit_state(true);
    shared.snapshot()
}

#[tauri::command]
fn remove(shared: tauri::State<Shared>, indices: Vec<usize>) -> StateJson {
    if let Some(snapshot) = refusal(&shared) {
        return snapshot;
    }
    {
        let mut st = state::lock_recovering(&shared.state);
        st.remove(&indices);
        shared.log("Removed selected file(s).", "muted");
    }
    shared.emit_state(true);
    shared.snapshot()
}

#[tauri::command]
fn move_items(shared: tauri::State<Shared>, indices: Vec<usize>, delta: i32) -> StateJson {
    if let Some(snapshot) = refusal(&shared) {
        return snapshot;
    }
    {
        let mut st = state::lock_recovering(&shared.state);
        st.move_items(&indices, delta);
    }
    shared.emit_state(true);
    shared.snapshot()
}

#[tauri::command]
fn reorder(shared: tauri::State<Shared>, from: usize, to: usize) -> StateJson {
    if let Some(snapshot) = refusal(&shared) {
        return snapshot;
    }
    {
        let mut st = state::lock_recovering(&shared.state);
        st.reorder(from, to);
    }
    shared.emit_state(true);
    shared.snapshot()
}

#[tauri::command]
fn sort(shared: tauri::State<Shared>) -> StateJson {
    if let Some(snapshot) = refusal(&shared) {
        return snapshot;
    }
    {
        let mut st = state::lock_recovering(&shared.state);
        st.sort();
        shared.log("Sorted files.", "muted");
    }
    shared.emit_state(true);
    shared.snapshot()
}

#[tauri::command]
fn shuffle(shared: tauri::State<Shared>) -> StateJson {
    if let Some(snapshot) = refusal(&shared) {
        return snapshot;
    }
    {
        let mut st = state::lock_recovering(&shared.state);
        st.shuffle();
        shared.log("Shuffled files.", "muted");
    }
    shared.emit_state(true);
    shared.snapshot()
}

#[tauri::command]
fn clear(shared: tauri::State<Shared>) -> StateJson {
    if let Some(snapshot) = refusal(&shared) {
        return snapshot;
    }
    {
        let mut st = state::lock_recovering(&shared.state);
        st.clear();
        shared.log("Cleared file list.", "muted");
    }
    shared.emit_state(true);
    shared.snapshot()
}

/// The steps a merge with these inputs and options goes through, plus whether it
/// converts and whether it runs the loudness passes.
fn plan_steps(inputs: &[engine::Input], mo: &engine::MergeOptions, do_m4b: bool) -> (Vec<StepJson>, bool, bool) {
    let step = |id: &str, label: String| StepJson { id: id.into(), label };
    let plural = |n: usize, one: &str, many: &str| format!("{} {}", n, if n == 1 { one } else { many });
    let base = engine::base_format(inputs);
    let odd = if mo.auto_convert && mo.crossfade_ms == 0 {
        inputs
            .iter()
            .filter(|i| (i.framerate, i.channels as u32, i.sampwidth as u32) != base)
            .count()
    } else {
        0
    };
    let do_loudnorm = mo.acx_master || mo.normalize_master;
    let mut steps = Vec::new();
    if odd > 0 {
        steps.push(step("convert", format!("Convert {}", plural(odd, "file", "files"))));
    }
    let verb = if mo.crossfade_ms > 0 { "Crossfade" } else { "Join" };
    steps.push(step("join", format!("{} {}", verb, plural(inputs.len(), "chapter", "chapters"))));
    if do_loudnorm {
        steps.push(step("measure", "Measure loudness".into()));
        steps.push(step(
            "master",
            if mo.acx_master { "Master for ACX".into() } else { "Normalize loudness".into() },
        ));
    }
    if do_m4b {
        steps.push(step("m4b", "Encode M4B".into()));
    }
    (steps, odd > 0, do_loudnorm)
}

#[tauri::command]
fn start(shared: tauri::State<Shared>, options: Options) -> Result<StateJson, String> {
    let (inputs, output, ffmpeg) = {
        let st = state::lock_recovering(&shared.state);
        if st.running {
            return Err("Merge already running.".to_string());
        }
        if st.files.is_empty() {
            return Err("Add WAV files first.".to_string());
        }
        let inputs: Vec<engine::Input> = st.files.iter().map(|f| f.as_input()).collect();
        let files = st.paths();
        let output = paths::resolve_output_path("", &files, &st.output);
        // A5: the output must never be one of the chapters.
        if let Some(clash) = st
            .files
            .iter()
            .find(|f| std::path::Path::new(&f.info.path) == std::path::Path::new(&output))
        {
            return Err(format!(
                "The output would overwrite {}, one of the chapters. Pick another name.",
                clash.info.name
            ));
        }
        (inputs, output, st.ffmpeg.clone())
    };
    let merge_options = options.to_merge_options();
    let do_m4b = options.m4b;
    let bitrate = if options.bitrate == 0 { 64 } else { options.bitrate };
    let cancel = Arc::new(AtomicBool::new(false));

    {
        let mut st = state::lock_recovering(&shared.state);
        st.running = true;
        st.stage = "merge".into();
        st.status = "Preparing...".into();
        st.progress = 0.0;
        st.m4b_progress = 0.0;
        st.progress_detail.clear();
        st.m4b_detail.clear();
        st.speed = 0.0;
        st.eta_seconds = None;
        st.exit_code = None;
        st.wav_ready = false;
        st.m4b_output.clear();
        st.output = output.clone();
        st.merge_options = merge_options.clone();
        st.cancel = Some(cancel.clone());
        let (steps, _, _) = plan_steps(&inputs, &merge_options, do_m4b);
        st.step = steps.first().map(|s| s.id.clone()).unwrap_or_default();
        st.steps = steps;
        st.step_progress = 0.0;
        st.step_elapsed = None;
        st.step_total = None;
    }
    shared.log("Starting merge...", "success");
    shared.emit_state(true);

    let worker = shared.inner().clone();
    std::thread::spawn(move || {
        let panic_target = worker.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_merge(
                worker,
                inputs,
                output,
                merge_options,
                do_m4b,
                bitrate,
                cancel,
                ffmpeg,
            );
        }));
        if outcome.is_err() {
            let message = "The merge stopped with an internal error. Nothing was published.";
            state::lock_recovering(&panic_target.state).end_with_error(message);
            panic_target.log(message, "error");
            panic_target.emit_state(true);
        }
    });
    Ok(shared.snapshot())
}

#[tauri::command]
fn stop(shared: tauri::State<Shared>) -> StateJson {
    {
        let st = state::lock_recovering(&shared.state);
        if let Some(flag) = st.cancel_flag() {
            flag.store(true, Ordering::Relaxed);
        }
    }
    {
        let mut st = state::lock_recovering(&shared.state);
        if st.running {
            st.status = "Stopping...".into();
        }
    }
    shared.emit_state(true);
    shared.snapshot()
}

#[tauri::command]
fn open_output(shared: tauri::State<Shared>) -> StateJson {
    let folder = {
        let st = state::lock_recovering(&shared.state);
        st.output_folder()
    };
    let Some(folder) = folder else {
        shared.log("Nowhere to open yet: add a WAV file or pick an output first.", "warning");
        return shared.snapshot();
    };
    // The file may not exist yet; the folder is what matters, and it is created if
    // the merge has not needed it yet. Opening it is a detached spawn, so the UI
    // never waits for the desktop.
    if !folder.is_dir() {
        if let Err(error) = std::fs::create_dir_all(&folder) {
            shared.log(
                &format!("Could not open {}: {}", folder.display(), error),
                "warning",
            );
            return shared.snapshot();
        }
    }
    match std::process::Command::new("xdg-open")
        .arg(&folder)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .stdin(std::process::Stdio::null())
        .spawn()
    {
        Ok(_) => {}
        Err(error) => shared.log(
            &format!("Could not open {}: {}", folder.display(), error),
            "warning",
        ),
    }
    shared.snapshot()
}

/// The merge, then (if asked) the M4B export, on a worker thread.
#[allow(clippy::too_many_arguments)]
fn run_merge(
    shared: Shared,
    inputs: Vec<engine::Input>,
    output: String,
    merge_options: engine::MergeOptions,
    do_m4b: bool,
    bitrate: u32,
    cancel: Arc<AtomicBool>,
    ffmpeg: Option<String>,
) {
    let mut runner = engine::RealRunner;
    let (_, has_convert, do_loudnorm) = plan_steps(&inputs, &merge_options, do_m4b);

    let progress_shared = shared.clone();
    let mut progress = move |pct: f64,
                              elapsed: Option<f64>,
                              total: Option<f64>,
                              speed: Option<f64>,
                              size_mb: Option<f64>| {
        {
            let mut st = state::lock_recovering(&progress_shared.state);
            st.progress = pct;
            let (step, within) = engine::merge_step(pct, has_convert, do_loudnorm);
            if st.step != step {
                st.step = step.to_string();
                st.step_elapsed = None;
                st.step_total = None;
            }
            st.step_progress = within;
            if elapsed.is_some() {
                st.step_elapsed = elapsed;
                st.step_total = total;
            }
            st.progress_detail = format_progress_detail(elapsed, total, speed, size_mb);
            st.speed = speed.unwrap_or(0.0);
            st.eta_seconds = match (elapsed, total, speed) {
                (Some(elapsed), Some(total), Some(speed)) if speed > 0.0 && elapsed < total => {
                    Some((total - elapsed) / speed)
                }
                _ => None,
            };
            if let (Some(elapsed), Some(total)) = (elapsed, total) {
                if total > 0.0 {
                    st.status = format!(
                        "Merging {} / {}",
                        wavinfo::secs_to_hms(elapsed),
                        wavinfo::secs_to_hms(total)
                    );
                }
            }
        }
        progress_shared.emit_state(false);
    };

    let m4b_shared = shared.clone();
    let mut m4b_progress = move |pct: f64,
                                 elapsed: Option<f64>,
                                 total: Option<f64>,
                                 speed: Option<f64>,
                                 size_mb: Option<f64>| {
        {
            let mut st = state::lock_recovering(&m4b_shared.state);
            st.m4b_progress = pct;
            st.m4b_detail = format_progress_detail(elapsed, total, speed, size_mb);
            st.step = "m4b".into();
            st.step_progress = (((pct - 5.0) / 93.0) * 100.0).clamp(0.0, 100.0);
            if elapsed.is_some() {
                st.step_elapsed = elapsed;
                st.step_total = total;
            }
            st.speed = speed.unwrap_or(st.speed);
            st.eta_seconds = match (elapsed, total, speed) {
                (Some(elapsed), Some(total), Some(speed)) if speed > 0.0 && elapsed < total => {
                    Some((total - elapsed) / speed)
                }
                _ => st.eta_seconds,
            };
            if let (Some(elapsed), Some(total)) = (elapsed, total) {
                if total > 0.0 {
                    st.status = format!(
                        "Exporting M4B {} / {}",
                        wavinfo::secs_to_hms(elapsed),
                        wavinfo::secs_to_hms(total)
                    );
                }
            }
        }
        m4b_shared.emit_state(false);
    };

    let log_shared = shared.clone();
    let mut log_cb = move |message: &str, tag: &str| {
        log_shared.log(message, tag);
    };

    let status_shared = shared.clone();
    let mut status_cb = move |message: &str| {
        {
            let mut st = state::lock_recovering(&status_shared.state);
            st.status = message.to_string();
        }
        status_shared.emit_state(false);
    };

    {
        let mut st = state::lock_recovering(&shared.state);
        st.stage = "merge".into();
    }
    let (mut ok, result, _stats) = engine::do_merge(
        &mut runner,
        ffmpeg.as_deref(),
        &inputs,
        &output,
        &merge_options,
        &mut progress,
        &mut log_cb,
        Some(&mut status_cb),
        Some(&cancel),
    );

    let mut wav_result = if ok { result } else { String::new() };
    let mut m4b_path: Option<String> = None;

    if ok && !wav_result.is_empty() && !cancel.load(Ordering::Relaxed) {
        {
            let mut st = state::lock_recovering(&shared.state);
            st.last_wav = wav_result.clone();
            st.wav_ready = true;
            st.status = if do_m4b {
                "WAV complete — M4B export continuing".into()
            } else {
                "WAV complete".into()
            };
            if !do_m4b {
                st.stage = "done".into();
            }
        }
        log_cb(
            "✓ WAV complete. You can copy/listen now; M4B export continues.",
            "success",
        );
        shared.emit_state(true);
    }

    if ok && do_m4b && !cancel.load(Ordering::Relaxed) {
        {
            let mut st = state::lock_recovering(&shared.state);
            st.stage = "m4b".into();
            st.status = "Exporting M4B...".into();
            st.step = "m4b".into();
            st.step_progress = 0.0;
            st.step_elapsed = None;
            st.step_total = None;
        }
        shared.emit_state(true);
        let (m4b_ok, path) = engine::export_m4b(
            &mut runner,
            ffmpeg.as_deref(),
            &wav_result,
            &inputs,
            bitrate,
            &mut log_cb,
            &mut m4b_progress,
            Some(&mut status_cb),
            Some(&cancel),
            &merge_options,
        );
        ok = m4b_ok;
        m4b_path = path;
    }

    let cancelled = cancel.load(Ordering::Relaxed);
    {
        let mut st = state::lock_recovering(&shared.state);
        st.running = false;
        st.cancel = None;
        st.exit_code = Some(if ok && !cancelled { 0 } else { 1 });
        let (stage, status) = state::final_stage(ok, cancelled, st.wav_ready, do_m4b);
        st.stage = stage.to_string();
        st.status = status.to_string();
        if ok && !cancelled {
            if let Some(path) = m4b_path.clone() {
                st.m4b_output = path;
            }
            st.progress = 100.0;
            if do_m4b {
                st.m4b_progress = 100.0;
            }
        }
        st.progress_detail.clear();
        st.m4b_detail.clear();
        st.speed = 0.0;
        st.eta_seconds = None;
    }
    log_cb(
        if ok && !cancelled { "Done." } else { "Stopped." },
        if ok && !cancelled { "success" } else { "warning" },
    );
    wav_result.clear();
    shared.emit_state(true);
}

// ══════════════════════════════════════════════════════════════════
//  MAIN
// ══════════════════════════════════════════════════════════════════

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let shared = Shared::new(app.handle().clone());
            app.manage(shared.clone());
            // Paths on the command line are added at startup, like a drop would.
            let args: Vec<String> = std::env::args()
                .skip(1)
                .filter(|a| !a.starts_with('-'))
                .collect();
            if !args.is_empty() {
                let mut st = state::lock_recovering(&shared.state);
                st.add_paths(&args);
            }
            shared.emit_state(true);
            Ok(())
        })
        .on_window_event(|window, event| {
            let shared = window.app_handle().state::<Shared>().inner().clone();
            match event {
                WindowEvent::DragDrop(DragDropEvent::Enter { .. })
                | WindowEvent::DragDrop(DragDropEvent::Over { .. }) => {
                    shared.set_drop_hover(true);
                }
                WindowEvent::DragDrop(DragDropEvent::Leave) => {
                    shared.set_drop_hover(false);
                }
                WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) => {
                    shared.set_drop_hover(false);
                    let picked: Vec<String> = paths
                        .iter()
                        .map(|p| p.to_string_lossy().to_string())
                        .collect();
                    if refusal(&shared).is_some() {
                        let _ = shared.app.emit(
                            "dropped",
                            serde_json::json!({
                                "message": "A merge is running. Stop it before changing the file list."
                            }),
                        );
                        return;
                    }
                    let message = {
                        let mut st = state::lock_recovering(&shared.state);
                        let (added, not_wav, _other) = st.add_paths(&picked);
                        let mut message = if added > 0 {
                            format!("Added {} files.", added)
                        } else {
                            "Nothing new to add.".to_string()
                        };
                        if not_wav > 0 {
                            message.push_str(&format!(
                                " Skipped {} that aren't WAV files.",
                                not_wav
                            ));
                        }
                        message
                    };
                    shared.emit_state(true);
                    let _ = shared
                        .app
                        .emit("dropped", serde_json::json!({ "message": message }));
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            add_paths,
            pick_files,
            pick_folder,
            pick_output,
            set_output,
            remove,
            move_items,
            reorder,
            sort,
            shuffle,
            clear,
            start,
            stop,
            open_output
        ])
        .run(tauri::generate_context!())
        .expect("error while running WAV Forge");
}
