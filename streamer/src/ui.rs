use crate::config::{
    ALLOWED_ENCODERS, ALLOWED_FIT_MODES, ALLOWED_RESOLUTIONS, DEFAULT_CA_FILE, DEFAULT_CAM_DEVICE,
    DEFAULT_SEGMENT_SEC, DEFAULT_VAAPI_DEVICE, Result, SCENE_COMING_SOON, SCENE_INTRO, SCENE_LIVE,
    SCENE_LIVE_CAM, SCENE_OUTRO, SCENE_WINDOW, SelectableWindow, StreamOptions, StreamTarget,
    TuckError, config_dir, create_private_dir, default_ad_dir, default_clip_sessions_dir,
    display_regex, format_utc_iso_and_stamp, generated_assets_dir, load_stream_targets,
    prepare_session_dir, redact_secrets, resolve_default_config_path, resolve_kick_clipper_bin,
    runtime_temp_base, scene_label, stream_key_regex,
};
use crate::feeder::{
    CamFeedConfig, CamPipeFeeder, MobileFeedConfig, MobilePipeFeeder, WindowPipeFeeder,
};
use crate::pipeline::{
    FfmpegBuildInput, InstanceLock, PreflightResult, apply_pdeathsig_pre_exec,
    build_ffmpeg_command, build_ffmpeg_env, build_scrcpy_command, default_bitrate_kbps,
    mobile_feed_dimensions, resolve_stream_resolution, run_preflight, terminate_child,
};
use crate::x11::{
    ScenePolicyInput, WindowInspector, X11Inspector, detect_x11_screen_size, evaluate_scene_policy,
};
use crate::zmq_ctrl::{SceneController, ZmqFilterController};
use clap::{Parser, ValueEnum};
use std::collections::{HashSet, VecDeque};
use std::ffi::CString;
use std::fs;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static GLOBAL_IMMEDIATE_STOP: AtomicBool = AtomicBool::new(false);
static GLOBAL_GRACEFUL_QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_posix_signal(sig: libc::c_int) {
    if sig == libc::SIGUSR1 {
        GLOBAL_GRACEFUL_QUIT.store(true, Ordering::SeqCst);
    } else {
        GLOBAL_IMMEDIATE_STOP.store(true, Ordering::SeqCst);
    }
}

struct SignalGuard {
    prev_int: libc::sigaction,
    prev_term: libc::sigaction,
    prev_usr1: libc::sigaction,
}

impl SignalGuard {
    fn install() -> Self {
        GLOBAL_IMMEDIATE_STOP.store(false, Ordering::SeqCst);
        GLOBAL_GRACEFUL_QUIT.store(false, Ordering::SeqCst);
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            let mut prev_int: libc::sigaction = std::mem::zeroed();
            let mut prev_term: libc::sigaction = std::mem::zeroed();
            let mut prev_usr1: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle_posix_signal as *const () as usize;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigaction(libc::SIGINT, &sa, &mut prev_int);
            libc::sigaction(libc::SIGTERM, &sa, &mut prev_term);
            libc::sigaction(libc::SIGUSR1, &sa, &mut prev_usr1);
            Self {
                prev_int,
                prev_term,
                prev_usr1,
            }
        }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        unsafe {
            libc::sigaction(libc::SIGINT, &self.prev_int, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &self.prev_term, std::ptr::null_mut());
            libc::sigaction(libc::SIGUSR1, &self.prev_usr1, std::ptr::null_mut());
        }
    }
}

fn write_private_file(path: &Path, data: &[u8]) -> Result<()> {
    let mut f = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| TuckError::Runtime(format!("Failed writing {}: {e}", path.display())))?;
    f.write_all(data)
        .map_err(|e| TuckError::Runtime(format!("Failed writing {}: {e}", path.display())))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| TuckError::Runtime(format!("Failed chmod 600 on {}: {e}", path.display())))?;
    Ok(())
}

fn drain_escape_sequence(tty_fd: i32) {
    let mut first = 0u8;
    let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
    unsafe {
        libc::FD_ZERO(&mut rfds);
        libc::FD_SET(tty_fd, &mut rfds);
    }
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 20_000,
    };
    if unsafe {
        libc::select(
            tty_fd + 1,
            &mut rfds,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut tv,
        )
    } <= 0
    {
        return;
    }
    if unsafe { libc::read(tty_fd, (&mut first as *mut u8).cast(), 1) } <= 0 {
        return;
    }
    if first != b'[' && first != b'O' {
        return;
    }
    for _ in 0..16 {
        let mut rfds2: libc::fd_set = unsafe { std::mem::zeroed() };
        unsafe {
            libc::FD_ZERO(&mut rfds2);
            libc::FD_SET(tty_fd, &mut rfds2);
        }
        let mut tv2 = libc::timeval {
            tv_sec: 0,
            tv_usec: 10_000,
        };
        if unsafe {
            libc::select(
                tty_fd + 1,
                &mut rfds2,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut tv2,
            )
        } <= 0
        {
            break;
        }
        let mut b = 0u8;
        if unsafe { libc::read(tty_fd, (&mut b as *mut u8).cast(), 1) } <= 0 {
            break;
        }
        if (0x40..=0x7E).contains(&b) {
            break;
        }
    }
}

pub struct KeyListener {
    stopping: Arc<AtomicBool>,
    fd: Option<i32>,
    old_termios: Option<libc::termios>,
    handle: Option<JoinHandle<()>>,
}

impl KeyListener {
    pub fn start_with_fd(
        stopping: Arc<AtomicBool>,
        fd: Option<i32>,
        on_key: Arc<dyn Fn(char) + Send + Sync>,
    ) -> Self {
        let mut old_termios = None;
        let mut active_fd = None;

        if let Some(raw_fd) = fd
            && unsafe { libc::isatty(raw_fd) } == 1
        {
            let mut orig: libc::termios = unsafe { std::mem::zeroed() };
            if unsafe { libc::tcgetattr(raw_fd, &mut orig) } == 0 {
                let mut raw = orig;
                raw.c_lflag &= !(libc::ICANON | libc::ECHO);
                raw.c_cc[libc::VMIN] = 1;
                raw.c_cc[libc::VTIME] = 0;
                if unsafe { libc::tcsetattr(raw_fd, libc::TCSAFLUSH, &raw) } == 0 {
                    old_termios = Some(orig);
                    active_fd = Some(raw_fd);
                }
            }
        }

        let handle = active_fd.map(|tty_fd| {
            let stop_c = Arc::clone(&stopping);
            thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
                    unsafe {
                        libc::FD_ZERO(&mut rfds);
                        libc::FD_SET(tty_fd, &mut rfds);
                    }
                    let mut tv = libc::timeval {
                        tv_sec: 0,
                        tv_usec: 100_000,
                    };
                    let ready = unsafe {
                        libc::select(
                            tty_fd + 1,
                            &mut rfds,
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            &mut tv,
                        )
                    };
                    if ready <= 0 {
                        continue;
                    }
                    let mut ch: u8 = 0;
                    let n = unsafe { libc::read(tty_fd, (&mut ch as *mut u8).cast(), 1) };
                    if n <= 0 {
                        break;
                    }
                    if ch == 0x1b {
                        drain_escape_sequence(tty_fd);
                        continue;
                    }
                    let c = (ch as char).to_ascii_lowercase();
                    if matches!(c, '1'..='9' | 'c' | 'a' | 'v' | 'x' | 'm' | 'r' | 'q') {
                        on_key(c);
                    }
                }
            })
        });

        Self {
            stopping,
            fd: active_fd,
            old_termios,
            handle,
        }
    }

    pub fn start(stopping: Arc<AtomicBool>, on_key: Arc<dyn Fn(char) + Send + Sync>) -> Self {
        let fd = if io::stdin().is_terminal() {
            Some(libc::STDIN_FILENO)
        } else {
            None
        };
        Self::start_with_fd(stopping, fd, on_key)
    }

    pub fn stop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        if let (Some(fd), Some(orig)) = (self.fd, self.old_termios.take()) {
            unsafe {
                libc::tcsetattr(fd, libc::TCSADRAIN, &orig);
            }
        }
    }
}

impl Drop for KeyListener {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LiveToggles {
    pub cam: Option<bool>,
    pub audio: bool,
    pub mic: Option<bool>,
    pub auto_clip: Option<bool>,
}

impl Default for LiveToggles {
    fn default() -> Self {
        Self {
            cam: Some(false),
            audio: true,
            mic: Some(false),
            auto_clip: Some(false),
        }
    }
}

fn toggle_label(val: Option<bool>) -> &'static str {
    match val {
        Some(true) => "ON",
        Some(false) => "OFF",
        None => "N/A",
    }
}

pub struct DashboardState<'a> {
    pub resolution: &'a str,
    pub fps: u32,
    pub active_scene: i16,
    pub wanted_slot: u8,
    pub windows: &'a [SelectableWindow],
    pub status_reason: &'a str,
    pub phase: &'a str,
    pub toggles: &'a LiveToggles,
}

pub fn render_dashboard(state: &DashboardState<'_>) -> String {
    let DashboardState {
        resolution,
        fps,
        active_scene,
        wanted_slot,
        windows,
        status_reason,
        phase,
        toggles,
    } = state;
    let badge = match *active_scene {
        x if x == i16::from(SCENE_INTRO) => "INTRO",
        x if x == i16::from(SCENE_LIVE) => "LIVE: Mobile Screen",
        x if x == i16::from(SCENE_LIVE_CAM) => "LIVE: Mobile + Cam",
        x if x == i16::from(SCENE_COMING_SOON) => "COMING SOON",
        x if x == i16::from(SCENE_OUTRO) => "OUTRO",
        x if x == i16::from(SCENE_WINDOW) => "LIVE: Desktop App",
        _ => "STARTING",
    };

    let mut lines = vec![
        format!("TuckFeed  |  {phase}  |  {resolution}@{fps}  |  Output: {badge}"),
        "-".repeat(76),
        format!(
            "  {} [1] Coming Soon        (Privacy Screen)",
            if *wanted_slot == 1 { '*' } else { ' ' }
        ),
        format!(
            "  {} [2] Mobile Screen",
            if *wanted_slot == 2 { '*' } else { ' ' }
        ),
    ];
    for (idx, win) in windows.iter().take(7).enumerate() {
        let slot = (idx + 3) as u8;
        let mark = if *wanted_slot == slot { '*' } else { ' ' };
        lines.push(format!("  {mark} [{slot}] {}", win.label));
    }
    if windows.is_empty() {
        lines.push("    [-] No other open app windows".into());
    }
    lines.push("-".repeat(76));
    lines.push(format!("  State  : {status_reason}"));
    lines.push(format!(
        "  Toggles: [c] Cam: {:<3}  [a] Audio: {:<3}  [v] Mic: {:<3}  [x] Auto-Clip: {}",
        toggle_label(toggles.cam),
        if toggles.audio { "ON" } else { "OFF" },
        toggle_label(toggles.mic),
        toggle_label(toggles.auto_clip),
    ));
    lines.push(
        "  Keys   : [1-9] Screen  [c] Cam  [a] Audio  [v] Mic  [x] Auto-Clip  [m] Mark  [r] Refresh  [q] Stop"
            .into(),
    );
    format!("{}\n", lines.join("\n"))
}

pub struct SessionLogger {
    dir: PathBuf,
    started_at: Instant,
    events_file: Mutex<fs::File>,
}

impl SessionLogger {
    pub fn create(base_dir: &Path, opts: &StreamOptions, targets: &[StreamTarget]) -> Result<Self> {
        let now = SystemTime::now();
        let sess_dir = prepare_session_dir(base_dir, now, std::process::id())?;
        let (started_iso, _, started_epoch_ms) = format_utc_iso_and_stamp(now);
        let target_names: Vec<&str> = targets.iter().map(|t| t.name.as_str()).collect();
        let meta = serde_json::json!({
            "version": 1,
            "started_iso": started_iso,
            "started_epoch_ms": started_epoch_ms,
            "resolution": opts.resolution,
            "fps": opts.fps,
            "segment_sec": opts.segment_sec.clamp(5, 120),
            "targets": target_names,
        });
        let meta_path = sess_dir.join("session.json");
        let meta_txt = serde_json::to_string_pretty(&meta)
            .map_err(|e| TuckError::Runtime(format!("Failed serializing session metadata: {e}")))?;
        write_private_file(&meta_path, meta_txt.as_bytes())?;

        let events_path = sess_dir.join("events.jsonl");
        let events_file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&events_path)
            .map_err(|e| {
                TuckError::Runtime(format!("Failed creating {}: {e}", events_path.display()))
            })?;
        fs::set_permissions(&events_path, fs::Permissions::from_mode(0o600)).map_err(|e| {
            TuckError::Runtime(format!(
                "Failed chmod 600 on {}: {e}",
                events_path.display()
            ))
        })?;

        let logger = Self {
            dir: sess_dir,
            started_at: Instant::now(),
            events_file: Mutex::new(events_file),
        };
        logger.append_json(serde_json::json!({
            "type": "stream_start",
            "offset_sec": 0.0,
            "ts_ms": started_epoch_ms,
        }));
        Ok(logger)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn elapsed_sec(&self) -> f64 {
        (self.started_at.elapsed().as_secs_f64() * 1000.0).round() / 1000.0
    }

    fn now_ms() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    }

    fn append_json(&self, val: serde_json::Value) {
        if let Ok(mut fd) = self.events_file.lock() {
            let _ = writeln!(fd, "{val}");
            let _ = fd.flush();
        }
    }

    pub fn log_scene(&self, scene: u8) {
        self.append_json(serde_json::json!({
            "type": "scene",
            "offset_sec": self.elapsed_sec(),
            "scene": scene,
            "label": scene_label(scene),
            "ts_ms": Self::now_ms(),
        }));
    }

    pub fn log_mark(&self, scene: i16, note: &str) -> f64 {
        let offset = self.elapsed_sec();
        self.append_json(serde_json::json!({
            "type": "mark",
            "offset_sec": offset,
            "scene": scene,
            "note": note,
            "ts_ms": Self::now_ms(),
        }));
        offset
    }

    pub fn log_stop(&self) {
        self.append_json(serde_json::json!({
            "type": "stream_stop",
            "offset_sec": self.elapsed_sec(),
            "ts_ms": Self::now_ms(),
        }));
    }
}

fn format_hms(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

fn draw_dashboard(text: &str, use_ansi: bool) {
    let mut out = io::stdout().lock();
    if use_ansi {
        let _ = write!(out, "\x1b[2J\x1b[H{text}");
    } else {
        let _ = write!(out, "\n{text}");
    }
    let _ = out.flush();
}

pub struct AutoClipManager {
    session_dir: PathBuf,
    child: Mutex<Option<Child>>,
    reapers: Mutex<Vec<JoinHandle<()>>>,
    ever_used: AtomicBool,
}

impl AutoClipManager {
    pub fn new(session_dir: PathBuf) -> Self {
        Self {
            session_dir,
            child: Mutex::new(None),
            reapers: Mutex::new(Vec::new()),
            ever_used: AtomicBool::new(false),
        }
    }

    pub fn mark_used(&self) {
        self.ever_used.store(true, Ordering::Release);
    }

    pub fn is_used(&self) -> bool {
        self.ever_used.load(Ordering::Acquire)
    }

    pub fn is_available() -> bool {
        resolve_kick_clipper_bin().is_some()
    }

    pub fn set_enabled(&self, enable: bool) -> std::result::Result<bool, String> {
        let mut guard = self
            .child
            .lock()
            .map_err(|_| "Auto-clipper lock error".to_string())?;
        if enable {
            if let Some(ch) = guard.as_mut()
                && matches!(ch.try_wait(), Ok(None))
            {
                self.ever_used.store(true, Ordering::Release);
                return Ok(true);
            }
            let Some(clip_bin) = resolve_kick_clipper_bin() else {
                return Err("kick-clipper binary not found in PATH".into());
            };
            let log_path = self.session_dir.join("clipper.log");
            let log_file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&log_path)
                .map_err(|e| format!("Failed opening {}: {e}", log_path.display()))?;
            let _ = fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600));
            let err_file = log_file
                .try_clone()
                .map_err(|e| format!("Failed cloning log fd: {e}"))?;
            let mut clip_cmd = Command::new(&clip_bin);
            clip_cmd
                .args(["watch", "--session-dir"])
                .arg(&self.session_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::from(log_file))
                .stderr(Stdio::from(err_file));
            unsafe {
                apply_pdeathsig_pre_exec(&mut clip_cmd);
            }
            let child = clip_cmd
                .spawn()
                .map_err(|e| format!("Failed starting kick-clipper: {e}"))?;
            *guard = Some(child);
            self.ever_used.store(true, Ordering::Release);
            Ok(true)
        } else {
            let child_opt = guard.take();
            drop(guard);
            if let Some(mut child) = child_opt {
                let handle = thread::spawn(move || {
                    terminate_child(&mut child, "kick-clipper");
                });
                if let Ok(mut reapers) = self.reapers.lock() {
                    reapers.push(handle);
                } else {
                    let _ = handle.join();
                }
            }
            Ok(false)
        }
    }

    pub fn prune_idle_segments(&self, keep_recent: usize) {
        if let Ok(mut guard) = self.child.lock()
            && guard
                .as_mut()
                .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
        {
            return;
        }
        let Ok(rd) = fs::read_dir(&self.session_dir) else {
            return;
        };
        let mut segs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("seg_") && n.ends_with(".ts"))
            })
            .collect();
        if segs.len() <= keep_recent {
            return;
        }
        segs.sort();
        let drop_n = segs.len() - keep_recent;
        for old in segs.into_iter().take(drop_n) {
            let _ = fs::remove_file(old);
        }
    }

    pub fn finish_and_cleanup(&self, keep_session: bool) {
        let pending_reapers = self
            .reapers
            .lock()
            .map(|mut r| std::mem::take(&mut *r))
            .unwrap_or_default();
        for h in pending_reapers {
            let _ = h.join();
        }
        let child_opt = self.child.lock().ok().and_then(|mut g| g.take());
        if let Some(mut clip_child) = child_opt {
            if GLOBAL_IMMEDIATE_STOP.load(Ordering::Relaxed) {
                terminate_child(&mut clip_child, "kick-clipper");
            } else {
                println!("[*] Finishing final agy auto-clip pass...");
                let deadline = Instant::now() + Duration::from_secs(45);
                while Instant::now() < deadline {
                    if GLOBAL_IMMEDIATE_STOP.load(Ordering::Relaxed)
                        || !matches!(clip_child.try_wait(), Ok(None))
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(150));
                }
                if matches!(clip_child.try_wait(), Ok(None)) {
                    terminate_child(&mut clip_child, "kick-clipper");
                }
            }
        }
        if !keep_session && !self.ever_used.load(Ordering::Acquire) {
            let _ = fs::remove_dir_all(&self.session_dir);
        }
    }
}

pub struct GuardLoopContext<'a> {
    pub opts: &'a StreamOptions,
    pub scrcpy_pid: Option<u32>,
    pub scrcpy_exited: &'a AtomicBool,
    pub ctrl: &'a dyn SceneController,
    pub inspector: &'a dyn WindowInspector,
    pub feeder: Option<&'a WindowPipeFeeder>,
    pub cam_feeder: Option<&'a CamPipeFeeder>,
    pub cam_lost: &'a AtomicBool,
    pub cam_available: bool,
    pub mic_available: bool,
    pub auto_clip_mgr: Option<&'a AutoClipManager>,
    pub initial_auto_clip: bool,
    pub key_rx: &'a mpsc::Receiver<char>,
    pub stopping: &'a AtomicBool,
    pub quit_requested: &'a AtomicBool,
    pub skip_outro: &'a AtomicBool,
    pub status_errors: &'a Mutex<VecDeque<(String, Instant)>>,
    pub session_logger: Option<&'a SessionLogger>,
    pub on_outro_done: &'a dyn Fn(),
}

pub fn run_privacy_guard_loop(ctx: GuardLoopContext<'_>) {
    let GuardLoopContext {
        opts,
        scrcpy_pid,
        scrcpy_exited,
        ctrl,
        inspector,
        feeder,
        cam_feeder,
        cam_lost,
        cam_available,
        mic_available,
        auto_clip_mgr,
        initial_auto_clip,
        key_rx,
        stopping,
        quit_requested,
        skip_outro,
        status_errors,
        session_logger,
        on_outro_done,
    } = ctx;
    let use_ansi = io::stdout().is_terminal();
    let start_live =
        (opts.mode == "pipe" || opts.mode == "v4l2") && (!opts.hide_on_switch || opts.no_preview);
    let mut cam_enabled = opts.enable_cam && cam_available && cam_feeder.is_some();
    let mut game_audio_on = true;
    let mut mic_on = opts.enable_mic && mic_available;
    let mut auto_clip_on = initial_auto_clip;
    let ready_scene = if opts.intro_sec > 0.0 {
        SCENE_INTRO
    } else if start_live && cam_enabled {
        SCENE_LIVE_CAM
    } else if start_live {
        SCENE_LIVE
    } else {
        SCENE_COMING_SOON
    };
    let ready_audio = if opts.intro_sec > 0.0 {
        opts.keep_audio_on_brb
    } else {
        start_live || opts.keep_audio_on_brb
    };

    if let Some(cf) = cam_feeder {
        cf.set_enabled(cam_enabled && ready_scene == SCENE_LIVE_CAM);
    }

    let mut handshake_ok = false;
    while !stopping.load(Ordering::Relaxed)
        && !quit_requested.load(Ordering::Relaxed)
        && !GLOBAL_IMMEDIATE_STOP.load(Ordering::Relaxed)
    {
        if GLOBAL_GRACEFUL_QUIT.load(Ordering::Relaxed) {
            quit_requested.store(true, Ordering::Release);
            break;
        }
        if ctrl.set_scene(ready_scene, ready_audio) {
            handshake_ok = true;
            if let Some(lg) = session_logger {
                lg.log_scene(ready_scene);
            }
            break;
        }
        thread::sleep(Duration::from_millis(150));
    }

    let mut windows = inspector.list_selectable_windows(&opts.window_title);
    let mut wanted_slot: u8 = 2;
    let mut selected_wid: Option<u32> = None;
    let mut last_render = String::new();
    let init_snap = inspector.snapshot(None);
    let mut known_terminals: HashSet<u32> = init_snap.terminal_windows.into_iter().collect();
    let mut terminal_latched = false;
    let auto_clip_supported =
        auto_clip_mgr.is_some() && (auto_clip_on || AutoClipManager::is_available());

    let current_toggles = |cam_on: bool, aud_on: bool, m_on: bool, clip_on: bool| LiveToggles {
        cam: if cam_available && cam_feeder.is_some() {
            Some(cam_on)
        } else {
            None
        },
        audio: aud_on,
        mic: if mic_available { Some(m_on) } else { None },
        auto_clip: if auto_clip_supported {
            Some(clip_on)
        } else {
            None
        },
    };

    if handshake_ok
        && opts.intro_sec > 0.0
        && !quit_requested.load(Ordering::Relaxed)
        && !stopping.load(Ordering::Relaxed)
    {
        let toggles = current_toggles(cam_enabled, game_audio_on, mic_on, auto_clip_on);
        let view = render_dashboard(&DashboardState {
            resolution: &opts.resolution,
            fps: opts.fps,
            active_scene: i16::from(SCENE_INTRO),
            wanted_slot,
            windows: &windows,
            status_reason: &format!("Auto Intro ({}s)", opts.intro_sec),
            phase: "INTRO",
            toggles: &toggles,
        });
        draw_dashboard(&view, use_ansi);
        let intro_end = Instant::now() + Duration::from_secs_f64(opts.intro_sec);
        while Instant::now() < intro_end
            && !stopping.load(Ordering::Relaxed)
            && !quit_requested.load(Ordering::Relaxed)
            && !GLOBAL_IMMEDIATE_STOP.load(Ordering::Relaxed)
        {
            if GLOBAL_GRACEFUL_QUIT.load(Ordering::Relaxed) {
                quit_requested.store(true, Ordering::Release);
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    let mut current_scene: i16 = if handshake_ok {
        i16::from(ready_scene)
    } else {
        -1
    };
    let mut last_audio_on = ready_audio;
    let mut last_refresh = Instant::now();
    let mut last_prune = Instant::now();
    let mut mark_flash: Option<(String, Instant)> = None;

    while !stopping.load(Ordering::Relaxed)
        && !quit_requested.load(Ordering::Relaxed)
        && !GLOBAL_IMMEDIATE_STOP.load(Ordering::Relaxed)
    {
        if GLOBAL_GRACEFUL_QUIT.load(Ordering::Relaxed) {
            quit_requested.store(true, Ordering::Release);
            break;
        }
        let mut refresh_requested = false;
        while let Ok(key) = key_rx.try_recv() {
            match key {
                'r' => refresh_requested = true,
                'c' => {
                    if cam_available && cam_feeder.is_some() {
                        cam_enabled = !cam_enabled;
                        cam_lost.store(false, Ordering::Release);
                        mark_flash = Some((
                            format!("Camera {}", if cam_enabled { "ON" } else { "OFF" }),
                            Instant::now() + Duration::from_secs(2),
                        ));
                    } else {
                        mark_flash = Some((
                            "No camera device ready".into(),
                            Instant::now() + Duration::from_secs(3),
                        ));
                    }
                }
                'a' => {
                    game_audio_on = !game_audio_on;
                    let _ = ctrl.set_game_audio(game_audio_on);
                    mark_flash = Some((
                        format!(
                            "Stream Audio {}",
                            if game_audio_on { "ON" } else { "MUTED" }
                        ),
                        Instant::now() + Duration::from_secs(2),
                    ));
                }
                'v' => {
                    if mic_available {
                        mic_on = !mic_on;
                        let _ = ctrl.set_mic_audio(mic_on);
                        mark_flash = Some((
                            format!("Mic {}", if mic_on { "ON" } else { "MUTED" }),
                            Instant::now() + Duration::from_secs(2),
                        ));
                    } else {
                        mark_flash = Some((
                            "No microphone detected".into(),
                            Instant::now() + Duration::from_secs(3),
                        ));
                    }
                }
                'x' => {
                    if let Some(mgr) = auto_clip_mgr {
                        match mgr.set_enabled(!auto_clip_on) {
                            Ok(state) => {
                                auto_clip_on = state;
                                mark_flash = Some((
                                    format!(
                                        "Auto-Clipper {}",
                                        if state { "ON (agy)" } else { "OFF" }
                                    ),
                                    Instant::now() + Duration::from_secs(2),
                                ));
                            }
                            Err(msg) => {
                                mark_flash = Some((msg, Instant::now() + Duration::from_secs(3)));
                            }
                        }
                    } else {
                        mark_flash = Some((
                            "Session recording unavailable".into(),
                            Instant::now() + Duration::from_secs(3),
                        ));
                    }
                }
                'm' => {
                    if let Some(lg) = session_logger {
                        if let Some(mgr) = auto_clip_mgr {
                            mgr.mark_used();
                        }
                        let off = lg.log_mark(current_scene, "manual_hotkey");
                        mark_flash = Some((
                            format!("Highlight marked at {}", format_hms(off)),
                            Instant::now() + Duration::from_secs(3),
                        ));
                    } else {
                        mark_flash = Some((
                            "Session recording unavailable".into(),
                            Instant::now() + Duration::from_secs(3),
                        ));
                    }
                }
                '1' => {
                    wanted_slot = 1;
                    selected_wid = None;
                    terminal_latched = false;
                }
                '2' => {
                    wanted_slot = 2;
                    selected_wid = None;
                    terminal_latched = false;
                }
                '3'..='9' => {
                    let idx = (key as u8 - b'3') as usize;
                    if let Some(w) = windows.get(idx) {
                        wanted_slot = key as u8 - b'0';
                        selected_wid = Some(w.window_id);
                        refresh_requested = false;
                    }
                }
                _ => {}
            }
        }

        if refresh_requested || last_refresh.elapsed() >= Duration::from_millis(1500) {
            windows = inspector.list_selectable_windows(&opts.window_title);
            last_refresh = Instant::now();
            if wanted_slot >= 3
                && let Some(sw) = selected_wid
            {
                if let Some(pos) = windows.iter().position(|w| w.window_id == sw) {
                    wanted_slot = (pos + 3) as u8;
                } else {
                    wanted_slot = 1;
                    selected_wid = None;
                    mark_flash = Some((
                        "Selected window closed; holding Coming Soon".into(),
                        Instant::now() + Duration::from_secs(3),
                    ));
                }
            }
        }

        if cam_lost.swap(false, Ordering::AcqRel) && cam_enabled {
            cam_enabled = false;
            mark_flash = Some((
                "Camera busy or disconnected; toggled OFF".into(),
                Instant::now() + Duration::from_secs(3),
            ));
        }

        if !opts.record_session && !auto_clip_on && last_prune.elapsed() >= Duration::from_secs(30)
        {
            if let Some(mgr) = auto_clip_mgr
                && !mgr.is_used()
            {
                mgr.prune_idle_segments(15);
            }
            last_prune = Instant::now();
        }

        let snap = inspector.snapshot(selected_wid);
        let cur_terms: HashSet<u32> = snap.terminal_windows.iter().copied().collect();
        let new_term_opened = cur_terms.difference(&known_terminals).next().is_some();
        if new_term_opened {
            terminal_latched = true;
        }
        if cur_terms.is_empty()
            || (!new_term_opened
                && known_terminals.difference(&cur_terms).next().is_some()
                && !snap.active_is_terminal
                && !snap.terminal_above_active
                && !snap.selected_covered_by_terminal)
        {
            terminal_latched = false;
        }
        known_terminals = cur_terms;

        let (mut target_scene, mut reason, audio_on) =
            if wanted_slot == 2 && scrcpy_exited.load(Ordering::Relaxed) {
                (
                    SCENE_COMING_SOON,
                    "Mobile connection closed".to_string(),
                    false,
                )
            } else {
                let (sc, rsn, aud) = evaluate_scene_policy(&ScenePolicyInput {
                    wanted_slot,
                    selected_window_id: selected_wid,
                    snapshot: Some(&snap),
                    expected_scrcpy_title: &opts.window_title,
                    scrcpy_pid,
                    mode: &opts.mode,
                    hide_on_switch: opts.hide_on_switch,
                    no_preview: opts.no_preview,
                    terminal_trigger_latched: terminal_latched,
                });
                (sc, rsn.to_string(), aud)
            };

        if target_scene == SCENE_LIVE && cam_enabled && cam_feeder.is_some() {
            target_scene = SCENE_LIVE_CAM;
        }

        if let Some(cf) = cam_feeder {
            cf.set_enabled(cam_enabled && target_scene == SCENE_LIVE_CAM);
        }

        if let Some(fd) = feeder {
            fd.set_target(if target_scene == SCENE_WINDOW {
                selected_wid
            } else {
                None
            });
        }

        let scene_audio_on = audio_on || opts.keep_audio_on_brb;
        if (i16::from(target_scene) != current_scene || scene_audio_on != last_audio_on)
            && ctrl.set_scene(target_scene, scene_audio_on)
        {
            current_scene = i16::from(target_scene);
            last_audio_on = scene_audio_on;
            if let Some(lg) = session_logger {
                lg.log_scene(target_scene);
            }
        }

        if let Some((msg, until)) = &mark_flash {
            if Instant::now() < *until {
                reason = msg.clone();
            } else {
                mark_flash = None;
            }
        }

        if let Ok(mut errs) = status_errors.lock() {
            let now = Instant::now();
            while errs.front().is_some_and(|(_, until)| now >= *until) {
                errs.pop_front();
            }
            if mark_flash.is_none()
                && let Some((last, _)) = errs.back()
            {
                reason = last.clone();
            }
        }

        let toggles = current_toggles(cam_enabled, game_audio_on, mic_on, auto_clip_on);
        let view = render_dashboard(&DashboardState {
            resolution: &opts.resolution,
            fps: opts.fps,
            active_scene: current_scene,
            wanted_slot,
            windows: &windows,
            status_reason: &reason,
            phase: "LIVE",
            toggles: &toggles,
        });
        if view != last_render {
            draw_dashboard(&view, use_ansi);
            last_render = view;
        }

        thread::sleep(Duration::from_millis(50));
    }

    if let Some(cf) = cam_feeder {
        cf.set_enabled(false);
    }
    if let Some(fd) = feeder {
        fd.set_target(None);
    }

    if quit_requested.load(Ordering::Relaxed)
        && !stopping.load(Ordering::Relaxed)
        && !GLOBAL_IMMEDIATE_STOP.load(Ordering::Relaxed)
    {
        if opts.outro_sec > 0.0 {
            let toggles = current_toggles(false, game_audio_on, mic_on, auto_clip_on);
            let view = render_dashboard(&DashboardState {
                resolution: &opts.resolution,
                fps: opts.fps,
                active_scene: i16::from(SCENE_OUTRO),
                wanted_slot: 1,
                windows: &[],
                status_reason: &format!(
                    "Auto Outro ({}s) — press 'q' again to skip",
                    opts.outro_sec
                ),
                phase: "OUTRO",
                toggles: &toggles,
            });
            draw_dashboard(&view, use_ansi);
            let outro_end = Instant::now() + Duration::from_secs_f64(opts.outro_sec);
            let mut outro_applied = false;
            while Instant::now() < outro_end
                && !stopping.load(Ordering::Relaxed)
                && !skip_outro.load(Ordering::Relaxed)
                && !GLOBAL_IMMEDIATE_STOP.load(Ordering::Relaxed)
            {
                if !outro_applied {
                    outro_applied = ctrl.set_scene(SCENE_OUTRO, false);
                    if outro_applied && let Some(lg) = session_logger {
                        lg.log_scene(SCENE_OUTRO);
                    }
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
        on_outro_done();
    }
}

struct RuntimeTempDir(PathBuf);

impl RuntimeTempDir {
    fn create(base: &Path) -> Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = base.join(format!("tuckfeed-{}-{nanos}", std::process::id()));
        create_private_dir(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for RuntimeTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildDropGuard(Option<Child>, &'static str);

impl ChildDropGuard {
    fn terminate(&mut self) {
        if let Some(mut child) = self.0.take() {
            terminate_child(&mut child, self.1);
        }
    }
}

impl Drop for ChildDropGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn make_fifo(path: &Path) -> Result<()> {
    let cpath = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| TuckError::Validation("Invalid FIFO path".into()))?;
    if unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) } != 0 {
        return Err(TuckError::Runtime(format!(
            "mkfifo failed for {}: {}",
            path.display(),
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

pub fn run_stream(
    opts: &StreamOptions,
    targets: &[StreamTarget],
    preflight: &PreflightResult,
) -> Result<i32> {
    let _sig = SignalGuard::install();

    if !opts.skip_countdown {
        println!("[*] Starting broadcast in 3s... (Ctrl+C to cancel)");
        for _ in 0..30 {
            if GLOBAL_IMMEDIATE_STOP.load(Ordering::Relaxed) {
                println!("\n[*] Cancelled.");
                return Ok(130);
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    let _lock = InstanceLock::acquire(None)?;
    let runtime_base = runtime_temp_base();
    let temp = RuntimeTempDir::create(&runtime_base)?;

    let use_mobile_bridge = opts.privacy_shield && opts.mode == "pipe";
    let (pipe_path, mobile_v_pipe, mobile_a_pipe, bridge_a_pipe) = if opts.mode == "pipe" {
        if use_mobile_bridge {
            let sc_mkv = temp.path().join("scrcpy.mkv");
            let mv = temp.path().join("mobile_v.yuv");
            let ma = temp.path().join("mobile_a.pcm");
            let ba = temp.path().join("bridge_a.pcm");
            make_fifo(&sc_mkv)?;
            make_fifo(&mv)?;
            make_fifo(&ma)?;
            make_fifo(&ba)?;
            (Some(sc_mkv), Some(mv), Some(ma), Some(ba))
        } else {
            let p = temp.path().join("mobile.mkv");
            make_fifo(&p)?;
            (Some(p), None, None, None)
        }
    } else {
        (None, None, None, None)
    };

    let win_pipe = if opts.privacy_shield {
        let p = temp.path().join("win.yuv");
        make_fifo(&p)?;
        Some(p)
    } else {
        None
    };

    let cam_pipe = if opts.privacy_shield && preflight.cam_available {
        let p = temp.path().join("cam.yuv");
        make_fifo(&p)?;
        Some(p)
    } else {
        None
    };

    let video_sock = if opts.privacy_shield {
        Some(temp.path().join("video.sock"))
    } else {
        None
    };
    let audio_sock = if opts.privacy_shield {
        Some(temp.path().join("audio.sock"))
    } else {
        None
    };

    let stopping = Arc::new(AtomicBool::new(false));
    let quit_requested = Arc::new(AtomicBool::new(false));
    let skip_outro = Arc::new(AtomicBool::new(false));
    let scrcpy_exited = Arc::new(AtomicBool::new(false));
    let cam_lost = Arc::new(AtomicBool::new(false));
    let status_errors = Arc::new(Mutex::new(VecDeque::<(String, Instant)>::new()));

    let mut scrcpy_guard = ChildDropGuard(None, "scrcpy");
    if !opts.no_scrcpy {
        println!("[*] Connecting mobile capture & encoder...");
        let sc_cmd = build_scrcpy_command(opts, pipe_path.as_deref())?;
        let mut cmd = Command::new(&sc_cmd[0]);
        cmd.args(&sc_cmd[1..])
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        unsafe {
            apply_pdeathsig_pre_exec(&mut cmd);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| TuckError::Validation(format!("Failed to start scrcpy: {e}")))?;
        let wait_ms = if opts.mode == "pipe" { 350 } else { 2000 };
        thread::sleep(Duration::from_millis(wait_ms));
        if let Ok(Some(st)) = child.try_wait() {
            let mut err_buf = String::new();
            if let Some(mut se) = child.stderr.take() {
                use std::io::Read;
                let _ = se.read_to_string(&mut err_buf);
            }
            let detail = err_buf.trim();
            return Err(TuckError::Validation(format!(
                "scrcpy exited prematurely ({st}){}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            )));
        }
        if let Some(mut se) = child.stderr.take() {
            thread::spawn(move || {
                let _ = io::copy(&mut se, &mut io::sink());
            });
        }
        scrcpy_guard.0 = Some(child);
    }

    let (key_tx, key_rx) = mpsc::channel::<char>();
    let ff_env = build_ffmpeg_env();

    let aux_fps = opts.fps.min(30);
    let feeder = if let Some(wp) = win_pipe.clone() {
        let tx_lost = key_tx.clone();
        Some(Arc::new(WindowPipeFeeder::start_with_fps(
            wp,
            opts.display.clone(),
            aux_fps,
            ff_env.clone(),
            Arc::clone(&stopping),
            Some(Arc::new(move || {
                let _ = tx_lost.send('1');
            })),
        )))
    } else {
        None
    };

    let mobile_feeder = if use_mobile_bridge
        && let (Some(sc_mkv), Some(mv), Some(ma), Some(ba)) = (
            pipe_path.clone(),
            mobile_v_pipe.clone(),
            mobile_a_pipe.clone(),
            bridge_a_pipe.clone(),
        ) {
        let (mw, mh) = mobile_feed_dimensions(opts)?;
        let vaapi_opt = if preflight.encoder == "h264_vaapi" {
            Some(opts.vaapi_device.clone())
        } else {
            None
        };
        let sc_ex_c = Arc::clone(&scrcpy_exited);
        let mf = Arc::new(MobilePipeFeeder::start(MobileFeedConfig {
            scrcpy_mkv_pipe: sc_mkv,
            video_pipe: mv,
            audio_pipe: ma,
            bridge_audio_pipe: ba,
            vaapi_device: vaapi_opt,
            out_w: mw,
            out_h: mh,
            fps: opts.fps,
            fit_mode: opts.fit_mode.clone(),
            pad_top: opts.fit_mode == "contain" && opts.use_banners,
            output_nv12: preflight.encoder == "h264_vaapi" || preflight.encoder == "h264_qsv",
            ff_env: ff_env.clone(),
            stopping: Arc::clone(&stopping),
            on_mobile_lost: Some(Arc::new(move || {
                sc_ex_c.store(true, Ordering::Release);
            })),
        }));
        mf.set_active(true);
        Some(mf)
    } else {
        None
    };

    let cam_feeder = if let Some(cp) = cam_pipe.clone() {
        let (cw, ch) = if let Some(slot) = &preflight.cam_slot {
            (slot.w, slot.h)
        } else {
            (320, 240)
        };
        let cam_lost_cb = Arc::clone(&cam_lost);
        Some(Arc::new(CamPipeFeeder::start(CamFeedConfig {
            pipe_path: cp,
            cam_device: opts.cam_device.to_string_lossy().into_owned(),
            cap_size: preflight.cam_capture_size.clone(),
            out_w: cw,
            out_h: ch,
            fps: aux_fps,
            ff_env: ff_env.clone(),
            stopping: Arc::clone(&stopping),
            on_cam_lost: Some(Arc::new(move || {
                cam_lost_cb.store(true, Ordering::Release);
            })),
        })))
    } else {
        None
    };

    let create_session = opts.record_session || opts.privacy_shield;
    let session_logger = if create_session {
        let base_dir = opts
            .clip_dir
            .clone()
            .unwrap_or_else(default_clip_sessions_dir);
        let lg = Arc::new(SessionLogger::create(&base_dir, opts, targets)?);
        if opts.record_session {
            println!("[ok] Recording live clip session: {}", lg.dir().display());
        }
        Some(lg)
    } else {
        None
    };

    let auto_clip_mgr = session_logger
        .as_ref()
        .map(|lg| Arc::new(AutoClipManager::new(lg.dir().to_path_buf())));
    if opts.record_session
        && let Some(mgr) = &auto_clip_mgr
    {
        mgr.mark_used();
    }

    let mobile_v_sz = if mobile_v_pipe.is_some() {
        let (mw, mh) = mobile_feed_dimensions(opts)?;
        Some(format!("{mw}x{mh}"))
    } else {
        None
    };
    let mic_for_ffmpeg = if opts.privacy_shield || opts.enable_mic {
        preflight.mic.as_deref()
    } else {
        None
    };

    let ff_cmd = build_ffmpeg_command(
        opts,
        targets,
        &FfmpegBuildInput {
            monitor_source: preflight.monitor.as_deref(),
            mic_source: mic_for_ffmpeg,
            pipe_path: pipe_path.as_deref(),
            mobile_v_pipe: mobile_v_pipe.as_deref(),
            mobile_a_pipe: mobile_a_pipe.as_deref(),
            mobile_v_size: mobile_v_sz.as_deref(),
            video_sock: video_sock.as_deref(),
            audio_sock: audio_sock.as_deref(),
            win_pipe: win_pipe.as_deref(),
            cam_pipe: cam_pipe.as_deref(),
            session_dir: session_logger.as_deref().map(SessionLogger::dir),
            banner_bot_cam_path: preflight.banner_bot_cam_path.as_deref(),
            cam_slot: preflight.cam_slot.clone(),
            cam_frame_path: preflight.cam_frame_path.as_deref(),
            cam_capture_size: Some(&preflight.cam_capture_size),
            ffmpeg_bin: &preflight.ffmpeg_bin,
            encoder: &preflight.encoder,
            loglevel: "error",
        },
    )?;
    let mut ff_proc_cmd = Command::new(&ff_cmd[0]);
    ff_proc_cmd
        .args(&ff_cmd[1..])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (k, v) in &ff_env {
        ff_proc_cmd.env(k, v);
    }
    unsafe {
        apply_pdeathsig_pre_exec(&mut ff_proc_cmd);
    }
    let mut ff_child = ff_proc_cmd
        .spawn()
        .map_err(|e| TuckError::Validation(format!("Failed to start ffmpeg: {e}")))?;

    let mut initial_auto_clip = false;
    if opts.auto_clip
        && let Some(mgr) = &auto_clip_mgr
    {
        match mgr.set_enabled(true) {
            Ok(true) => {
                initial_auto_clip = true;
                if let Some(lg) = &session_logger {
                    println!(
                        "[ok] Auto-clipper active via agy CLI (log: {})",
                        lg.dir().join("clipper.log").display()
                    );
                }
            }
            Ok(false) => {}
            Err(e) => eprintln!("[warn] --auto-clip requested, but failed: {e}"),
        }
    }

    let ff_pid = ff_child.id() as libc::pid_t;
    let ff_reaped = Arc::new(AtomicBool::new(false));
    let ff_stderr = ff_child.stderr.take();

    let qr_c = Arc::clone(&quit_requested);
    let so_c = Arc::clone(&skip_outro);
    let st_c = Arc::clone(&stopping);
    let reaped_key = Arc::clone(&ff_reaped);
    let priv_flag = opts.privacy_shield;
    let key_tx_cb = key_tx.clone();
    let lg_key = session_logger.clone();
    let mut key_listener = KeyListener::start(
        Arc::clone(&stopping),
        Arc::new(move |ch| {
            if ch == 'q' {
                if qr_c.swap(true, Ordering::SeqCst) {
                    so_c.store(true, Ordering::SeqCst);
                } else if !priv_flag {
                    st_c.store(true, Ordering::SeqCst);
                    if !reaped_key.load(Ordering::Acquire) {
                        unsafe {
                            libc::kill(ff_pid, libc::SIGTERM);
                        }
                    }
                }
            } else if ch == 'm' && !priv_flag {
                if let Some(lg) = &lg_key {
                    let off = lg.log_mark(i16::from(SCENE_LIVE), "manual_hotkey");
                    println!("\n[mark] Highlight marked at {}", format_hms(off));
                }
            } else {
                let _ = key_tx_cb.send(ch);
            }
        }),
    );

    let sc_pid = scrcpy_guard.0.as_ref().map(Child::id);
    let guard_handle = if opts.privacy_shield {
        let opts_c = opts.clone();
        let vs_c = video_sock.clone().unwrap();
        let as_c = audio_sock.clone().unwrap();
        let st_c = Arc::clone(&stopping);
        let qr_c = Arc::clone(&quit_requested);
        let so_c = Arc::clone(&skip_outro);
        let se_c = Arc::clone(&scrcpy_exited);
        let errs_c = Arc::clone(&status_errors);
        let feeder_c = feeder.clone();
        let cam_feeder_c = cam_feeder.clone();
        let cam_lost_c = Arc::clone(&cam_lost);
        let cam_avail = preflight.cam_available;
        let mic_avail = preflight.mic.is_some();
        let clip_mgr_c = auto_clip_mgr.clone();
        let lg_guard = session_logger.clone();
        let reaped_guard = Arc::clone(&ff_reaped);
        Some(thread::spawn(move || {
            let kill_ff_if_alive = || {
                if !reaped_guard.load(Ordering::Acquire) {
                    unsafe {
                        libc::kill(ff_pid, libc::SIGTERM);
                    }
                }
            };
            let abort_guard = |msg: &str| {
                eprintln!("\n[error] {msg}");
                st_c.store(true, Ordering::Release);
                kill_ff_if_alive();
            };
            for _ in 0..120 {
                if st_c.load(Ordering::Relaxed) || GLOBAL_IMMEDIATE_STOP.load(Ordering::Relaxed) {
                    return;
                }
                if vs_c.exists() && as_c.exists() {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            if !vs_c.exists() || !as_c.exists() {
                abort_guard("FFmpeg ZMQ sockets did not initialize within 6s");
                return;
            }
            let ctrl = match ZmqFilterController::connect(&vs_c, &as_c) {
                Ok(c) => c,
                Err(e) => {
                    abort_guard(&format!("ZMQ control connect failed: {e}"));
                    return;
                }
            };
            let x11 = match X11Inspector::open(&opts_c.display) {
                Ok(x) => x,
                Err(e) => {
                    abort_guard(&format!("X11 display open failed: {e}"));
                    return;
                }
            };
            let done_stop = Arc::clone(&st_c);
            run_privacy_guard_loop(GuardLoopContext {
                opts: &opts_c,
                scrcpy_pid: sc_pid,
                scrcpy_exited: &se_c,
                ctrl: &ctrl,
                inspector: &x11,
                feeder: feeder_c.as_deref(),
                cam_feeder: cam_feeder_c.as_deref(),
                cam_lost: &cam_lost_c,
                cam_available: cam_avail,
                mic_available: mic_avail,
                auto_clip_mgr: clip_mgr_c.as_deref(),
                initial_auto_clip,
                key_rx: &key_rx,
                stopping: &st_c,
                quit_requested: &qr_c,
                skip_outro: &so_c,
                status_errors: &errs_c,
                session_logger: lg_guard.as_deref(),
                on_outro_done: &move || {
                    done_stop.store(true, Ordering::Release);
                    kill_ff_if_alive();
                },
            });
        }))
    } else {
        None
    };

    let secrets: Vec<String> = targets.iter().map(|t| t.stream_key.clone()).collect();
    let errs_stderr = Arc::clone(&status_errors);
    let qr_stderr = Arc::clone(&quit_requested);
    let stderr_handle = ff_stderr.map(|pipe| {
        thread::spawn(move || {
            let reader = BufReader::new(pipe);
            let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
            let mut recent = VecDeque::with_capacity(5);
            for line in reader.lines().map_while(|l| l.ok()) {
                let clean = redact_secrets(&line, &secret_refs);
                if !clean.is_empty() && !qr_stderr.load(Ordering::Relaxed) {
                    if recent.len() >= 5 {
                        recent.pop_front();
                    }
                    recent.push_back(clean.clone());
                    if let Ok(mut list) = errs_stderr.lock() {
                        let snippet: String = clean.chars().take(120).collect();
                        if list.len() >= 10 {
                            list.pop_front();
                        }
                        list.push_back((
                            format!("Encoder notice: {snippet}"),
                            Instant::now() + Duration::from_secs(5),
                        ));
                    }
                }
            }
            recent
        })
    });

    let mut exit_code = 0;
    loop {
        if GLOBAL_IMMEDIATE_STOP.load(Ordering::Relaxed) {
            stopping.store(true, Ordering::Release);
            println!("\n[*] Stopping stream immediately...");
            break;
        }
        if GLOBAL_GRACEFUL_QUIT.load(Ordering::Relaxed) && !opts.privacy_shield {
            quit_requested.store(true, Ordering::Release);
            stopping.store(true, Ordering::Release);
            break;
        }
        if let Some(sc) = scrcpy_guard.0.as_mut()
            && let Ok(Some(sc_status)) = sc.try_wait()
        {
            scrcpy_guard.0 = None;
            scrcpy_exited.store(true, Ordering::Release);
            if let Some(mf) = &mobile_feeder {
                mf.set_active(false);
            }
            let pipe_not_ready =
                opts.mode == "pipe" && video_sock.as_ref().is_some_and(|vs| !vs.exists());
            if pipe_not_ready {
                eprintln!("\n[error] Mobile capture (scrcpy) exited before stream initialized.");
                exit_code = sc_status.code().filter(|c| *c != 0).unwrap_or(1);
                break;
            }
            if !opts.privacy_shield && !stopping.load(Ordering::Relaxed) {
                eprintln!("\n[error] Mobile capture (scrcpy) exited unexpectedly ({sc_status}).");
                exit_code = sc_status.code().filter(|c| *c != 0).unwrap_or(1);
                break;
            }
        }
        match ff_child.try_wait() {
            Ok(Some(st)) => {
                ff_reaped.store(true, Ordering::Release);
                exit_code = st.code().unwrap_or(1);
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(80)),
            Err(_) => {
                ff_reaped.store(true, Ordering::Release);
                exit_code = 1;
                break;
            }
        }
    }

    stopping.store(true, Ordering::Release);
    key_listener.stop();
    if let Some(h) = guard_handle {
        let _ = h.join();
    }
    ff_reaped.store(true, Ordering::Release);
    terminate_child(&mut ff_child, "ffmpeg");
    scrcpy_guard.terminate();
    if let Some(cf) = cam_feeder
        && let Ok(mut own) = Arc::try_unwrap(cf)
    {
        own.stop();
    }
    if let Some(fd) = feeder
        && let Ok(mut own) = Arc::try_unwrap(fd)
    {
        own.stop();
    }
    if let Some(mf) = mobile_feeder
        && let Ok(mut own) = Arc::try_unwrap(mf)
    {
        own.stop();
    }
    let recent_ff_errs = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if let Some(lg) = &session_logger {
        lg.log_stop();
    }
    if let Some(mgr) = auto_clip_mgr {
        mgr.finish_and_cleanup(opts.record_session || opts.auto_clip || opts.clip_dir.is_some());
    }

    if quit_requested.load(Ordering::Relaxed) && !GLOBAL_IMMEDIATE_STOP.load(Ordering::Relaxed) {
        if opts.privacy_shield {
            println!("\n[*] Outro finished. Stream stopped cleanly.");
        } else {
            println!("\n[*] Stream stopped cleanly.");
        }
        return Ok(0);
    }
    if GLOBAL_IMMEDIATE_STOP.load(Ordering::Relaxed) {
        return Ok(130);
    }
    if exit_code != 0 && !recent_ff_errs.is_empty() {
        eprintln!("\n[error] FFmpeg exited ({exit_code}):");
        for line in recent_ff_errs {
            eprintln!("  {line}");
        }
    }
    Ok(exit_code)
}

#[derive(Debug, Clone, ValueEnum)]
enum ModeArg {
    Pipe,
    V4l2,
    Screen,
}

impl ModeArg {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Pipe => "pipe",
            Self::V4l2 => "v4l2",
            Self::Screen => "screen",
        }
    }
}

#[derive(Debug, Clone, ValueEnum)]
enum FitArg {
    Contain,
    Blur,
    Stretch,
    Zoom,
}

impl FitArg {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Contain => "contain",
            Self::Blur => "blur",
            Self::Stretch => "stretch",
            Self::Zoom => "zoom",
        }
    }
}

#[derive(Debug, Clone, ValueEnum)]
enum CamPosArg {
    Bar,
    Br,
    Bl,
    Tr,
    Tl,
}

impl CamPosArg {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Bar => "bar",
            Self::Br => "br",
            Self::Bl => "bl",
            Self::Tr => "tr",
            Self::Tl => "tl",
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "tuckfeed",
    about = "TuckFeed: lightweight Linux scrcpy & desktop Kick/YouTube streamer with live terminal controls."
)]
pub struct CliArgs {
    #[arg(short = 'i', long, help = "Run Kick/YouTube setup wizard")]
    init: bool,
    #[arg(long, hide = true)]
    config: Option<PathBuf>,
    #[arg(
        short = 'c',
        long,
        help = "Run pre-flight system, device & stream checks"
    )]
    check: bool,
    #[arg(long, hide = true, value_enum, default_value_t = ModeArg::Pipe)]
    mode: ModeArg,
    #[arg(long, hide = true)]
    v4l2_device: Option<PathBuf>,
    #[arg(long, hide = true)]
    no_preview: bool,
    #[arg(long, hide = true)]
    windowed: bool,
    #[arg(long, hide = true)]
    no_scrcpy: bool,
    #[arg(long, hide = true)]
    keep_live: bool,
    #[arg(long, hide = true)]
    hide_on_switch: bool,
    #[arg(long, hide = true)]
    no_privacy_shield: bool,
    #[arg(long, hide = true)]
    coming_soon: Option<PathBuf>,
    #[arg(long, hide = true)]
    intro: Option<PathBuf>,
    #[arg(long, hide = true)]
    outro: Option<PathBuf>,
    #[arg(long, hide = true, default_value_t = 4.0)]
    intro_sec: f64,
    #[arg(long, hide = true, default_value_t = 5.0)]
    outro_sec: f64,
    #[arg(long, hide = true)]
    ad_dir: Option<PathBuf>,
    #[arg(long, hide = true)]
    no_banners: bool,
    #[arg(long, hide = true)]
    keep_audio_on_brb: bool,
    #[arg(long, hide = true, default_value = "auto")]
    resolution: String,
    #[arg(long, hide = true, value_enum, default_value_t = FitArg::Contain)]
    fit: FitArg,
    #[arg(long, hide = true, default_value_t = 60)]
    fps: u32,
    #[arg(long, hide = true)]
    bitrate: Option<u32>,
    #[arg(long, hide = true)]
    mic: bool,
    #[arg(long, hide = true)]
    mic_source: Option<String>,
    #[arg(long, hide = true)]
    audio_monitor: Option<String>,
    #[arg(long, hide = true)]
    cam: bool,
    #[arg(long, hide = true)]
    cam_device: Option<PathBuf>,
    #[arg(long, hide = true, value_enum, default_value_t = CamPosArg::Bar)]
    cam_pos: CamPosArg,
    #[arg(long, hide = true)]
    adb_serial: Option<String>,
    #[arg(long, hide = true)]
    display: Option<String>,
    #[arg(long, hide = true)]
    vaapi_device: Option<PathBuf>,
    #[arg(long, hide = true)]
    ca_file: Option<PathBuf>,
    #[arg(long, hide = true)]
    allow_host: Vec<String>,
    #[arg(long, hide = true)]
    allow_insecure_rtmp: bool,
    #[arg(long, hide = true, default_value = "auto")]
    encoder: String,
    #[arg(long, hide = true)]
    title: Option<String>,
    #[arg(long, hide = true)]
    social: Vec<String>,
    #[arg(long, hide = true)]
    yes: bool,
    #[arg(long, hide = true)]
    record_session: bool,
    #[arg(long, hide = true)]
    auto_clip: bool,
    #[arg(long, hide = true)]
    clip_dir: Option<PathBuf>,
    #[arg(long, hide = true, default_value_t = DEFAULT_SEGMENT_SEC)]
    segment_sec: u32,
}

pub fn run_cli_with<I, T>(itr: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let args = match CliArgs::try_parse_from(itr) {
        Ok(a) => a,
        Err(e) => {
            let code = e.exit_code();
            let _ = e.print();
            return code;
        }
    };

    if args.no_scrcpy && !matches!(args.mode, ModeArg::Screen) {
        eprintln!("[error] --no-scrcpy requires --mode screen");
        return 2;
    }

    match run_parsed(args) {
        Ok(code) => code,
        Err(e) => {
            let msg = redact_secrets(&e.to_string(), &[]);
            eprintln!("[error] {msg}");
            match e {
                TuckError::Validation(_) => 2,
                TuckError::Runtime(_) => 1,
            }
        }
    }
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout()
        .flush()
        .map_err(|e| TuckError::Runtime(e.to_string()))?;
    let mut buf = String::new();
    io::stdin()
        .read_line(&mut buf)
        .map_err(|e| TuckError::Runtime(e.to_string()))?;
    Ok(buf.trim().to_string())
}

fn prompt_secret(prompt: &str) -> Result<String> {
    use std::os::fd::AsRawFd;
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return prompt_line(prompt);
    }
    let fd = stdin.as_raw_fd();
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    let restored = unsafe { libc::tcgetattr(fd, &mut orig) == 0 };
    if restored {
        let mut hidden = orig;
        hidden.c_lflag &= !libc::ECHO;
        unsafe {
            libc::tcsetattr(fd, libc::TCSANOW, &hidden);
        }
    }
    struct EchoGuard(i32, libc::termios, bool);
    impl Drop for EchoGuard {
        fn drop(&mut self) {
            if self.2 {
                unsafe {
                    libc::tcsetattr(self.0, libc::TCSANOW, &self.1);
                }
            }
        }
    }
    let _guard = EchoGuard(fd, orig, restored);
    let res = prompt_line(prompt);
    drop(_guard);
    println!();
    res
}

fn validate_wizard_target(server: &str, key: &str, label: &str) -> Result<()> {
    let parsed = url::Url::parse(server.trim())
        .map_err(|e| TuckError::Validation(format!("Invalid {label} server URL: {e}")))?;
    if !matches!(parsed.scheme(), "rtmps" | "rtmp") || parsed.host_str().is_none() {
        return Err(TuckError::Validation(format!(
            "{label} server must be an rtmps:// or rtmp:// URL with a host"
        )));
    }
    if !stream_key_regex().is_match(key.trim()) {
        return Err(TuckError::Validation(format!(
            "Invalid {label} stream key format (expected 8-256 safe characters)"
        )));
    }
    Ok(())
}

fn run_init_wizard() -> Result<i32> {
    let dir = config_dir();
    create_private_dir(&dir)?;

    println!("TuckFeed Setup (Kick & YouTube)");
    println!("  1) Kick only");
    println!("  2) YouTube only");
    println!("  3) Kick + YouTube (multistream)");
    let choice = prompt_line("Select target [1/2/3]: ")?;

    let mut targets = Vec::new();
    if choice == "1" || choice == "3" {
        let mut srv = prompt_line("Kick RTMPS server (Enter for default global ingest): ")?;
        if srv.is_empty() {
            srv = "rtmps://fa723fc1b171.global-contribute.live-video.net/app".to_string();
        }
        let key = prompt_secret("Kick stream key: ")?;
        if !key.is_empty() {
            validate_wizard_target(&srv, &key, "Kick")?;
            targets.push(serde_json::json!({ "name": "Kick", "server": srv, "key": key }));
        }
    }
    if choice == "2" || choice == "3" {
        let mut srv =
            prompt_line("YouTube RTMPS server (Enter for rtmps://a.rtmps.youtube.com/live2): ")?;
        if srv.is_empty() {
            srv = "rtmps://a.rtmps.youtube.com/live2".to_string();
        }
        let key = prompt_secret("YouTube stream key: ")?;
        if !key.is_empty() {
            validate_wizard_target(&srv, &key, "YouTube")?;
            targets.push(serde_json::json!({ "name": "YouTube", "server": srv, "key": key }));
        }
    }
    if targets.is_empty() {
        return Err(TuckError::Validation(
            "Setup aborted: no stream targets configured".into(),
        ));
    }

    let svc_path = dir.join("service.json");
    let svc_json = if targets.len() == 1 {
        serde_json::json!({ "type": "rtmp_custom", "settings": targets[0] })
    } else {
        serde_json::json!({ "targets": targets })
    };
    let svc_text = serde_json::to_string_pretty(&svc_json)
        .map_err(|e| TuckError::Runtime(format!("JSON serialize failed: {e}")))?;
    write_private_file(&svc_path, svc_text.as_bytes())?;
    println!("[ok] Saved stream config (0600): {}", svc_path.display());

    let title = prompt_line("Bottom-bar display title (Enter for TUCKFEED): ")?;
    let x_handle = prompt_line("X handle (optional, e.g. @myhandle, Enter to skip): ")?;
    let ig_handle = prompt_line("Instagram handle (optional, e.g. @myhandle, Enter to skip): ")?;
    let logo_src = prompt_line("Custom logo PNG path (optional, Enter for default emblem): ")?;
    let font_src = prompt_line("Custom font .otf/.ttf path (optional, Enter for system font): ")?;

    let mut socials = Vec::new();
    if !x_handle.is_empty() {
        socials.push(serde_json::json!({ "platform": "x", "handle": x_handle }));
    }
    if !ig_handle.is_empty() {
        socials.push(serde_json::json!({ "platform": "instagram", "handle": ig_handle }));
    }

    if !title.is_empty() || !socials.is_empty() {
        let brand_path = dir.join("brand.json");
        let brand_json = serde_json::json!({
            "title": if title.is_empty() { "TUCKFEED" } else { &title },
            "accent_rgb": [40, 224, 248],
            "socials": socials
        });
        let brand_text = serde_json::to_string_pretty(&brand_json)
            .map_err(|e| TuckError::Runtime(format!("JSON serialize failed: {e}")))?;
        write_private_file(&brand_path, brand_text.as_bytes())?;
        println!("[ok] Saved brand config (0600): {}", brand_path.display());
    }

    if !logo_src.is_empty() || !font_src.is_empty() {
        let brand_dir = dir.join("brand");
        create_private_dir(&brand_dir)?;

        if !logo_src.is_empty() {
            let src = Path::new(&logo_src);
            if !src.is_file() {
                return Err(TuckError::Validation(format!(
                    "Logo file not found: {logo_src}"
                )));
            }
            let bytes = fs::read(src)
                .map_err(|e| TuckError::Runtime(format!("Failed reading logo: {e}")))?;
            let dst = brand_dir.join("logo.png");
            write_private_file(&dst, &bytes)?;
            println!("[ok] Saved custom logo (0600): {}", dst.display());
        }
        if !font_src.is_empty() {
            let src = Path::new(&font_src);
            if !src.is_file() {
                return Err(TuckError::Validation(format!(
                    "Font file not found: {font_src}"
                )));
            }
            let ext = src.extension().and_then(|s| s.to_str()).unwrap_or("otf");
            if !ext.eq_ignore_ascii_case("otf") && !ext.eq_ignore_ascii_case("ttf") {
                return Err(TuckError::Validation(
                    "Custom font must be .otf or .ttf".into(),
                ));
            }
            let bytes = fs::read(src)
                .map_err(|e| TuckError::Runtime(format!("Failed reading font: {e}")))?;
            let dst = brand_dir.join(format!("font.{}", ext.to_ascii_lowercase()));
            write_private_file(&dst, &bytes)?;
            println!("[ok] Saved custom font (0600): {}", dst.display());
        }
    }
    Ok(0)
}

fn run_parsed(args: CliArgs) -> Result<i32> {
    if args.init {
        return run_init_wizard();
    }
    if !ALLOWED_ENCODERS.contains(&args.encoder.as_str()) {
        return Err(TuckError::Validation(format!(
            "Unsupported --encoder '{}'; expected auto, vaapi, nvenc, qsv, or x264",
            args.encoder
        )));
    }
    let display = args
        .display
        .unwrap_or_else(|| std::env::var("DISPLAY").unwrap_or_else(|_| ":0.0".into()));
    if !display_regex().is_match(&display) {
        return Err(TuckError::Validation(format!(
            "Invalid X11 display string: {display}"
        )));
    }
    if !(0.0..=60.0).contains(&args.intro_sec) {
        return Err(TuckError::Validation(
            "--intro-sec must be between 0 and 60".into(),
        ));
    }
    if !(0.0..=60.0).contains(&args.outro_sec) {
        return Err(TuckError::Validation(
            "--outro-sec must be between 0 and 60".into(),
        ));
    }
    if args.resolution != "auto" && !ALLOWED_RESOLUTIONS.contains(&args.resolution.as_str()) {
        return Err(TuckError::Validation(format!(
            "Unsupported resolution: {}",
            args.resolution
        )));
    }
    if !crate::config::ALLOWED_FPS.contains(&args.fps) {
        return Err(TuckError::Validation("--fps must be 30 or 60".into()));
    }
    if !(5..=120).contains(&args.segment_sec) {
        return Err(TuckError::Validation(
            "--segment-sec must be between 5 and 120".into(),
        ));
    }

    let mode_s = args.mode.as_str().to_string();
    let (sw, sh) = detect_x11_screen_size(&display)?;
    let resolved_res = resolve_stream_resolution(&args.resolution, &mode_s, sw, sh)?;
    let resolved_bitrate = args
        .bitrate
        .unwrap_or_else(|| default_bitrate_kbps(&resolved_res, args.fps));
    let gen_dir = generated_assets_dir();
    let fit_s = args.fit.as_str();
    if !ALLOWED_FIT_MODES.contains(&fit_s) {
        return Err(TuckError::Validation(format!("Invalid fit mode: {fit_s}")));
    }

    let banner_bot_path = gen_dir.join("banner_bot.png");

    let opts = StreamOptions {
        config_path: args.config.unwrap_or_else(resolve_default_config_path),
        mode: mode_s,
        resolution: resolved_res.clone(),
        fps: args.fps,
        bitrate_kbps: resolved_bitrate,
        enable_mic: args.mic,
        enable_cam: args.cam,
        cam_device: args
            .cam_device
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CAM_DEVICE)),
        cam_pos: args.cam_pos.as_str().to_string(),
        v4l2_device: args.v4l2_device,
        vaapi_device: args
            .vaapi_device
            .unwrap_or_else(|| PathBuf::from(DEFAULT_VAAPI_DEVICE)),
        ca_file: args
            .ca_file
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CA_FILE)),
        display,
        fullscreen: !args.windowed,
        no_scrcpy: args.no_scrcpy,
        no_preview: args.no_preview,
        adb_serial: args.adb_serial,
        audio_monitor: args.audio_monitor,
        audio_mic: args.mic_source,
        allow_hosts: args.allow_host,
        allow_insecure_rtmp: args.allow_insecure_rtmp,
        encoder: args.encoder,
        brand_title: args.title,
        brand_socials: args.social,
        skip_countdown: args.yes,
        privacy_shield: !args.no_privacy_shield && !args.no_scrcpy,
        hide_on_switch: args.hide_on_switch && !args.keep_live,
        coming_soon_path: args
            .coming_soon
            .unwrap_or_else(|| gen_dir.join("coming_soon.png")),
        keep_audio_on_brb: args.keep_audio_on_brb,
        window_title: format!("tuckfeed-scrcpy-{}", std::process::id()),
        fit_mode: fit_s.to_string(),
        use_banners: !args.no_banners,
        ad_dir: args.ad_dir.unwrap_or_else(default_ad_dir),
        banner_bot_path,
        intro_path: args.intro.unwrap_or_else(|| gen_dir.join("intro.png")),
        outro_path: args.outro.unwrap_or_else(|| gen_dir.join("outro.png")),
        intro_sec: args.intro_sec,
        outro_sec: args.outro_sec,
        record_session: args.record_session || args.auto_clip || args.clip_dir.is_some(),
        auto_clip: args.auto_clip,
        clip_dir: args.clip_dir,
        segment_sec: args.segment_sec,
    };

    println!(
        "[ok] Profile: {resolved_res}@{} CBR {}k (fit={})",
        opts.fps, opts.bitrate_kbps, opts.fit_mode
    );
    let targets = load_stream_targets(
        &opts.config_path,
        &opts.allow_hosts,
        opts.allow_insecure_rtmp,
    )?;
    let preflight = run_preflight(&opts, &targets)?;
    if args.check {
        println!("[ok] Pre-flight passed; ready to stream.");
        return Ok(0);
    }
    run_stream(&opts, &targets, &preflight)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::X11WindowSnapshot;
    use std::sync::Condvar;

    fn test_opts(
        mode: &str,
        hide_on_switch: bool,
        intro_sec: f64,
        outro_sec: f64,
    ) -> StreamOptions {
        StreamOptions {
            config_path: PathBuf::from("/tmp/s.json"),
            mode: mode.into(),
            resolution: "1920x1080".into(),
            fps: 60,
            bitrate_kbps: 5000,
            enable_mic: false,
            enable_cam: false,
            cam_device: PathBuf::from("/dev/video0"),
            cam_pos: "br".into(),
            v4l2_device: None,
            vaapi_device: PathBuf::from("/dev/dri/renderD128"),
            ca_file: PathBuf::from(DEFAULT_CA_FILE),
            display: ":0.0".into(),
            fullscreen: true,
            no_scrcpy: false,
            no_preview: false,
            adb_serial: None,
            audio_monitor: None,
            audio_mic: None,
            allow_hosts: vec![],
            allow_insecure_rtmp: false,
            encoder: "auto".into(),
            brand_title: None,
            brand_socials: vec![],
            skip_countdown: true,
            privacy_shield: true,
            hide_on_switch,
            coming_soon_path: PathBuf::from("/tmp/cs.png"),
            keep_audio_on_brb: false,
            window_title: "tuckfeed-scrcpy-1".into(),
            fit_mode: "contain".into(),
            use_banners: true,
            ad_dir: PathBuf::from("/tmp"),
            banner_bot_path: PathBuf::from("/tmp/bb.png"),
            intro_path: PathBuf::from("/tmp/in.png"),
            outro_path: PathBuf::from("/tmp/out.png"),
            intro_sec,
            outro_sec,
            record_session: false,
            auto_clip: false,
            clip_dir: None,
            segment_sec: 20,
        }
    }

    struct MockCtrl {
        calls: Mutex<Vec<(u8, bool)>>,
        calls_cv: Condvar,
        game_audio: Mutex<Vec<bool>>,
        audio_cv: Condvar,
        mic_audio: Mutex<Vec<bool>>,
        mic_cv: Condvar,
        fail_first: AtomicBool,
    }

    impl MockCtrl {
        fn new(fail_first: bool) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                calls_cv: Condvar::new(),
                game_audio: Mutex::new(Vec::new()),
                audio_cv: Condvar::new(),
                mic_audio: Mutex::new(Vec::new()),
                mic_cv: Condvar::new(),
                fail_first: AtomicBool::new(fail_first),
            }
        }

        fn wait_calls(&self, count: usize) {
            let mut g = self.calls.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while g.len() < count {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !rem.is_zero(),
                    "timed out waiting for {count} scene calls; got {:?}",
                    *g
                );
                g = self.calls_cv.wait_timeout(g, rem).unwrap().0;
            }
        }

        fn wait_game_audio(&self, count: usize) {
            let mut g = self.game_audio.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while g.len() < count {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !rem.is_zero(),
                    "timed out waiting for {count} game_audio calls"
                );
                g = self.audio_cv.wait_timeout(g, rem).unwrap().0;
            }
        }

        fn wait_mic_audio(&self, count: usize) {
            let mut g = self.mic_audio.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while g.len() < count {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !rem.is_zero(),
                    "timed out waiting for {count} mic_audio calls"
                );
                g = self.mic_cv.wait_timeout(g, rem).unwrap().0;
            }
        }
    }

    impl SceneController for MockCtrl {
        fn set_scene(&self, scene_idx: u8, audio_on: bool) -> bool {
            if self.fail_first.swap(false, Ordering::SeqCst) {
                return false;
            }
            self.calls.lock().unwrap().push((scene_idx, audio_on));
            self.calls_cv.notify_all();
            true
        }

        fn set_game_audio(&self, on: bool) -> bool {
            self.game_audio.lock().unwrap().push(on);
            self.audio_cv.notify_all();
            true
        }

        fn set_mic_audio(&self, on: bool) -> bool {
            self.mic_audio.lock().unwrap().push(on);
            self.mic_cv.notify_all();
            true
        }
    }

    struct MockInspector {
        mode: Mutex<u8>, // 0=mobile, 1=terminal, 2=desktop window #3
    }

    impl WindowInspector for MockInspector {
        fn list_selectable_windows(&self, _excl: &str) -> Vec<SelectableWindow> {
            vec![SelectableWindow {
                window_id: 0x444,
                label: "Web Browser".into(),
                width: 1920,
                height: 1080,
            }]
        }
        fn snapshot(&self, sel: Option<u32>) -> X11WindowSnapshot {
            let m = *self.mode.lock().unwrap();
            if m == 1 {
                X11WindowSnapshot {
                    active_is_terminal: true,
                    terminal_windows: vec![99, 100],
                    terminal_above_active: true,
                    selected_viewable: sel.is_some(),
                    selected_covered_by_terminal: true,
                    ..Default::default()
                }
            } else {
                X11WindowSnapshot {
                    active_window: 101,
                    active_title: "tuckfeed-scrcpy-1".into(),
                    active_pid: Some(500),
                    active_viewable: true,
                    active_width: 1920,
                    active_height: 1080,
                    screen_width: 1920,
                    screen_height: 1080,
                    terminal_windows: vec![99],
                    selected_viewable: sel == Some(0x444),
                    ..Default::default()
                }
            }
        }
    }

    #[test]
    fn dashboard_hides_secrets_and_raw_titles() {
        let wins = [SelectableWindow {
            window_id: 0xabc,
            label: "Web Browser".into(),
            width: 1920,
            height: 1080,
        }];
        let toggles = LiveToggles::default();
        let out = render_dashboard(&DashboardState {
            resolution: "1920x1080",
            fps: 60,
            active_scene: i16::from(SCENE_WINDOW),
            wanted_slot: 3,
            windows: &wins,
            status_reason: "Selected desktop window live",
            phase: "LIVE",
            toggles: &toggles,
        });
        assert!(out.contains("[1] Coming Soon"));
        assert!(out.contains("[2] Mobile Screen"));
        assert!(out.contains("[3] Web Browser"));
        assert!(out.contains("[c] Cam: OFF"));
        assert!(out.contains("[a] Audio: ON"));
        assert!(out.contains("[v] Mic: OFF"));
        assert!(out.contains("[x] Auto-Clip: OFF"));
        assert!(!out.contains("0xabc"));
        assert!(!out.contains("sk_"));
        assert!(!out.contains("live-video.net"));
    }

    #[test]
    fn key_listener_reads_13rq_on_real_pty() {
        let mut master: i32 = -1;
        let mut slave: i32 = -1;
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        let stopping = Arc::new(AtomicBool::new(false));
        let keys = Arc::new(Mutex::new(Vec::new()));
        let kc = Arc::clone(&keys);
        let mut kl = KeyListener::start_with_fd(
            Arc::clone(&stopping),
            Some(slave),
            Arc::new(move |c| kc.lock().unwrap().push(c)),
        );
        let msg = b"\x1b[A\x1b[C\x1bOA\x1b[5~13CAVXM\x1bORrq";
        unsafe {
            libc::write(master, msg.as_ptr().cast(), msg.len());
        }
        for _ in 0..30 {
            if keys.lock().unwrap().len() >= 9 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        kl.stop();
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
        assert_eq!(
            *keys.lock().unwrap(),
            vec!['1', '3', 'c', 'a', 'v', 'x', 'm', 'r', 'q']
        );
    }

    #[test]
    fn guard_loop_transitions_intro_mobile_terminal_window_outro() {
        let ctrl = MockCtrl::new(true); // Proves retry on early startup handshake
        let insp = MockInspector {
            mode: Mutex::new(0),
        };
        let (tx, rx) = mpsc::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let quit = Arc::new(AtomicBool::new(false));
        let skip = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        let cam_lost = Arc::new(AtomicBool::new(false));
        let errs = Mutex::new(VecDeque::new());

        let opts = test_opts("pipe", true, 0.1, 0.1);

        let sess_td = std::env::temp_dir().join(format!(
            "tuckfeed_ui_sess_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let logger = SessionLogger::create(&sess_td, &opts, &[]).unwrap();

        thread::scope(|s| {
            let q_c = Arc::clone(&quit);
            let m_insp = &insp;
            let opts_r = &opts;
            let ctrl_r = &ctrl;
            let st_r = &stopping;
            let sk_r = &skip;
            let err_r = &errs;
            let lg_r = &logger;
            s.spawn(move || {
                run_privacy_guard_loop(GuardLoopContext {
                    opts: opts_r,
                    scrcpy_pid: Some(500),
                    scrcpy_exited: &exited,
                    ctrl: ctrl_r,
                    inspector: m_insp,
                    feeder: None,
                    cam_feeder: None,
                    cam_lost: &cam_lost,
                    cam_available: false,
                    mic_available: false,
                    auto_clip_mgr: None,
                    initial_auto_clip: false,
                    key_rx: &rx,
                    stopping: st_r,
                    quit_requested: &q_c,
                    skip_outro: sk_r,
                    status_errors: err_r,
                    session_logger: Some(lg_r),
                    on_outro_done: &|| {},
                });
            });
            ctrl.wait_calls(2); // Past Intro + Mobile LIVE
            *insp.mode.lock().unwrap() = 1; // Terminal opens -> Auto Coming Soon
            ctrl.wait_calls(3);
            *insp.mode.lock().unwrap() = 0; // Leave terminal -> Mobile resumes
            ctrl.wait_calls(4);
            let _ = tx.send('m'); // Manual highlight mark
            let _ = tx.send('3'); // Select Web Browser [3]
            ctrl.wait_calls(5);
            quit.store(true, Ordering::Release); // Quit -> Auto Outro
            ctrl.wait_calls(6);
        });
        logger.log_stop();

        let seq: Vec<u8> = ctrl.calls.lock().unwrap().iter().map(|c| c.0).collect();
        assert_eq!(
            seq,
            vec![
                SCENE_INTRO,
                SCENE_LIVE,
                SCENE_COMING_SOON,
                SCENE_LIVE,
                SCENE_WINDOW,
                SCENE_OUTRO
            ]
        );
        let ev_text = fs::read_to_string(logger.dir().join("events.jsonl")).unwrap();
        assert!(ev_text.contains("\"type\":\"stream_start\""));
        assert!(ev_text.contains("\"label\":\"coming_soon\""));
        assert!(ev_text.contains("\"type\":\"mark\""));
        assert!(ev_text.contains("\"type\":\"stream_stop\""));
        let _ = fs::remove_dir_all(&sess_td);
    }

    #[test]
    fn pinned_mobile_ignores_terminal_and_switches_via_terminal_keys() {
        let ctrl = MockCtrl::new(false);
        let insp = MockInspector {
            mode: Mutex::new(0),
        };
        let (tx, rx) = mpsc::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let quit = Arc::new(AtomicBool::new(false));
        let skip = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        let cam_lost = Arc::new(AtomicBool::new(false));
        let errs = Mutex::new(VecDeque::new());

        let opts = test_opts("pipe", false, 0.1, 0.1);

        thread::scope(|s| {
            let q_c = Arc::clone(&quit);
            let m_insp = &insp;
            let opts_r = &opts;
            let ctrl_r = &ctrl;
            let st_r = &stopping;
            let sk_r = &skip;
            let err_r = &errs;
            s.spawn(move || {
                run_privacy_guard_loop(GuardLoopContext {
                    opts: opts_r,
                    scrcpy_pid: Some(500),
                    scrcpy_exited: &exited,
                    ctrl: ctrl_r,
                    inspector: m_insp,
                    feeder: None,
                    cam_feeder: None,
                    cam_lost: &cam_lost,
                    cam_available: false,
                    mic_available: false,
                    auto_clip_mgr: None,
                    initial_auto_clip: false,
                    key_rx: &rx,
                    stopping: st_r,
                    quit_requested: &q_c,
                    skip_outro: sk_r,
                    status_errors: err_r,
                    session_logger: None,
                    on_outro_done: &|| {},
                });
            });
            ctrl.wait_calls(2); // Intro -> * [2] Mobile LIVE
            *insp.mode.lock().unwrap() = 1; // Open Terminal above scrcpy -> Mobile stays LIVE!
            thread::sleep(Duration::from_millis(75));
            *insp.mode.lock().unwrap() = 0;
            let _ = tx.send('3'); // Select Web Browser [3]
            ctrl.wait_calls(3);
            *insp.mode.lock().unwrap() = 1; // Terminal covers [3] -> Coming Soon guards desktop window
            ctrl.wait_calls(4);
            *insp.mode.lock().unwrap() = 0; // Terminal moves away -> [3] resumes
            ctrl.wait_calls(5);
            let _ = tx.send('1'); // Explicit Coming Soon via terminal
            ctrl.wait_calls(6);
            let _ = tx.send('2'); // Back to Mobile Screen via terminal
            ctrl.wait_calls(7);
            quit.store(true, Ordering::Release);
            ctrl.wait_calls(8);
        });

        let seq: Vec<u8> = ctrl.calls.lock().unwrap().iter().map(|c| c.0).collect();
        assert_eq!(
            seq,
            vec![
                SCENE_INTRO,
                SCENE_LIVE,
                SCENE_WINDOW,
                SCENE_COMING_SOON,
                SCENE_WINDOW,
                SCENE_COMING_SOON,
                SCENE_LIVE,
                SCENE_OUTRO
            ]
        );
    }

    struct EmptyWindowInspector;
    impl WindowInspector for EmptyWindowInspector {
        fn list_selectable_windows(&self, _excl: &str) -> Vec<SelectableWindow> {
            Vec::new()
        }
        fn snapshot(&self, _sel: Option<u32>) -> X11WindowSnapshot {
            X11WindowSnapshot {
                active_is_terminal: true,
                terminal_windows: vec![99],
                ..Default::default()
            }
        }
    }

    #[test]
    fn guard_loop_handles_scrcpy_exit_invalid_slot_and_session_permissions() {
        let ctrl = MockCtrl::new(false);
        let insp = EmptyWindowInspector;
        let (tx, rx) = mpsc::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let quit = Arc::new(AtomicBool::new(false));
        let skip = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        let cam_lost = Arc::new(AtomicBool::new(false));
        let errs = Mutex::new(VecDeque::new());

        let sess_td = std::env::temp_dir().join(format!(
            "tuckfeed_perm_sess_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut opts = test_opts("pipe", false, 0.0, 1.0);
        opts.record_session = true;
        opts.clip_dir = Some(sess_td.clone());
        let target = StreamTarget {
            name: "Kick".into(),
            scheme: "rtmps".into(),
            host: "live.kick.com".into(),
            port: 443,
            app_path: "/app".into(),
            stream_key: "sk_secret_should_never_leak".into(),
        };
        let logger = SessionLogger::create(&sess_td, &opts, &[target]).unwrap();

        thread::scope(|s| {
            let q_c = Arc::clone(&quit);
            let m_insp = &insp;
            let opts_r = &opts;
            let ctrl_r = &ctrl;
            let st_r = &stopping;
            let sk_r = &skip;
            let err_r = &errs;
            let ex_r = &exited;
            let lg_r = &logger;
            s.spawn(move || {
                run_privacy_guard_loop(GuardLoopContext {
                    opts: opts_r,
                    scrcpy_pid: Some(500),
                    scrcpy_exited: ex_r,
                    ctrl: ctrl_r,
                    inspector: m_insp,
                    feeder: None,
                    cam_feeder: None,
                    cam_lost: &cam_lost,
                    cam_available: false,
                    mic_available: false,
                    auto_clip_mgr: None,
                    initial_auto_clip: false,
                    key_rx: &rx,
                    stopping: st_r,
                    quit_requested: &q_c,
                    skip_outro: sk_r,
                    status_errors: err_r,
                    session_logger: Some(lg_r),
                    on_outro_done: &|| {},
                });
            });
            ctrl.wait_calls(1);
            let _ = tx.send('3'); // No windows available -> stays LIVE
            let _ = tx.send('r'); // Force window refresh tick before mobile exit
            thread::sleep(Duration::from_millis(75));
            exited.store(true, Ordering::Release); // Mobile disconnects -> Coming Soon
            ctrl.wait_calls(2);
            skip.store(true, Ordering::Release); // Skip 1.0s outro deterministically
            quit.store(true, Ordering::Release);
        });
        logger.log_stop();

        let seq: Vec<u8> = ctrl.calls.lock().unwrap().iter().map(|c| c.0).collect();
        assert_eq!(seq, vec![SCENE_LIVE, SCENE_COMING_SOON]);

        let meta_txt = fs::read_to_string(logger.dir().join("session.json")).unwrap();
        assert!(!meta_txt.contains("sk_secret_should_never_leak"));
        assert!(meta_txt.contains("\"Kick\""));
        assert_eq!(
            fs::metadata(logger.dir()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(logger.dir().join("session.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(logger.dir().join("events.jsonl"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let _ = fs::remove_dir_all(&sess_td);
    }

    #[test]
    fn guard_loop_toggles_cam_audio_and_mic_live() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_toggles_{nanos}"));
        fs::create_dir_all(&td).unwrap();
        let cam_fifo = td.join("cam.yuv");
        let cfifo = CString::new(cam_fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);

        let feeder_stop = Arc::new(AtomicBool::new(false));
        let mut cam_feeder = CamPipeFeeder::start(CamFeedConfig {
            pipe_path: cam_fifo.clone(),
            cam_device: "/dev/video0".into(),
            cap_size: "640x480".into(),
            out_w: 64,
            out_h: 36,
            fps: 60,
            ff_env: vec![],
            stopping: Arc::clone(&feeder_stop),
            on_cam_lost: None,
        });
        let _cam_reader = fs::OpenOptions::new().read(true).open(&cam_fifo).unwrap();

        let ctrl = MockCtrl::new(false);
        let insp = MockInspector {
            mode: Mutex::new(0),
        };
        let (tx, rx) = mpsc::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let quit = Arc::new(AtomicBool::new(false));
        let skip = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        let cam_lost = Arc::new(AtomicBool::new(false));
        let errs = Mutex::new(VecDeque::new());

        let mut opts = test_opts("pipe", false, 0.0, 0.0);
        opts.cam_pos = "bar".into();

        thread::scope(|s| {
            let q_c = Arc::clone(&quit);
            let m_insp = &insp;
            let opts_r = &opts;
            let ctrl_r = &ctrl;
            let st_r = &stopping;
            let sk_r = &skip;
            let err_r = &errs;
            let cf_r = &cam_feeder;
            s.spawn(move || {
                run_privacy_guard_loop(GuardLoopContext {
                    opts: opts_r,
                    scrcpy_pid: Some(500),
                    scrcpy_exited: &exited,
                    ctrl: ctrl_r,
                    inspector: m_insp,
                    feeder: None,
                    cam_feeder: Some(cf_r),
                    cam_lost: &cam_lost,
                    cam_available: true,
                    mic_available: true,
                    auto_clip_mgr: None,
                    initial_auto_clip: false,
                    key_rx: &rx,
                    stopping: st_r,
                    quit_requested: &q_c,
                    skip_outro: sk_r,
                    status_errors: err_r,
                    session_logger: None,
                    on_outro_done: &|| {},
                });
            });
            ctrl.wait_calls(1);
            let _ = tx.send('c'); // Toggle Cam ON -> SCENE_LIVE_CAM
            ctrl.wait_calls(2);
            let _ = tx.send('a'); // Mute stream audio -> false
            ctrl.wait_game_audio(1);
            let _ = tx.send('v'); // Unmute mic -> true
            ctrl.wait_mic_audio(1);
            let _ = tx.send('c'); // Toggle Cam OFF -> SCENE_LIVE
            ctrl.wait_calls(3);
            quit.store(true, Ordering::Release);
        });

        let seq: Vec<u8> = ctrl.calls.lock().unwrap().iter().map(|c| c.0).collect();
        assert_eq!(seq, vec![SCENE_LIVE, SCENE_LIVE_CAM, SCENE_LIVE]);
        assert_eq!(*ctrl.game_audio.lock().unwrap(), vec![false]);
        assert_eq!(*ctrl.mic_audio.lock().unwrap(), vec![true]);

        cam_feeder.stop();
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn auto_clip_manager_preserves_marked_segments_and_wizard_validates_inputs() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_mgr_{nanos}"));
        fs::create_dir_all(&td).unwrap();
        for i in 0..4 {
            fs::write(td.join(format!("seg_{i:05}.ts")), b"ts").unwrap();
        }
        let mgr = AutoClipManager::new(td.clone());
        assert!(!mgr.is_used());
        mgr.prune_idle_segments(2);
        assert!(td.join("seg_00003.ts").exists());
        assert!(!td.join("seg_00000.ts").exists());

        mgr.mark_used();
        assert!(mgr.is_used());
        mgr.finish_and_cleanup(false);
        assert!(td.exists(), "used session dir must be preserved");
        let _ = fs::remove_dir_all(&td);

        assert!(validate_wizard_target("http://bad.com/app", "sk_valid_123456", "Kick").is_err());
        assert!(
            validate_wizard_target("rtmps://live.kick.com/app", "bad key spaces", "Kick").is_err()
        );
        assert!(
            validate_wizard_target("rtmps://live.kick.com/app", "sk_valid_123456", "Kick").is_ok()
        );
    }
}
