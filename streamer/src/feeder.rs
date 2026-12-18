use crate::config::{WINDOW_FEED_FPS, WINDOW_FEED_HEIGHT, WINDOW_FEED_WIDTH, resolve_ffmpeg_bin};
use crate::pipeline::{apply_pdeathsig_pre_exec, terminate_child};
use std::ffi::CString;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

type SpawnChildFn<T> = Arc<dyn Fn(&T) -> Option<Child> + Send + Sync>;
const FAST_FAIL_THRESHOLD: Duration = Duration::from_millis(1500);
const MAX_CONSECUTIVE_FAST_FAILS: u32 = 3;

pub fn make_black_yuv420p(w: u32, h: u32) -> Vec<u8> {
    let y_len = w as usize * h as usize;
    let uv_len = y_len / 2;
    let mut buf = Vec::with_capacity(y_len + uv_len);
    buf.resize(y_len, 0x10);
    buf.resize(y_len + uv_len, 0x80);
    buf
}

fn read_exact_interruptible(
    stdout: &mut std::process::ChildStdout,
    buf: &mut [u8],
    stopping: &AtomicBool,
    generation: u64,
    gen_counter: &AtomicU64,
) -> bool {
    let fd = stdout.as_raw_fd();
    let mut filled = 0usize;
    while filled < buf.len() {
        if stopping.load(Ordering::Relaxed) || gen_counter.load(Ordering::Acquire) != generation {
            return false;
        }
        let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
        unsafe {
            libc::FD_ZERO(&mut rfds);
            libc::FD_SET(fd, &mut rfds);
        }
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 100_000,
        };
        let ready = unsafe {
            libc::select(
                fd + 1,
                &mut rfds,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut tv,
            )
        };
        if ready <= 0 {
            continue;
        }
        match stdout.read(&mut buf[filled..]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => filled += n,
        }
    }
    true
}

fn write_frame_interruptible(
    fd: i32,
    frame: &[u8],
    stopping: &AtomicBool,
    extra_stop: Option<&AtomicBool>,
) -> bool {
    let mut sent = 0usize;
    while sent < frame.len() {
        if stopping.load(Ordering::Relaxed) || extra_stop.is_some_and(|s| s.load(Ordering::Relaxed))
        {
            return false;
        }
        let mut wfds: libc::fd_set = unsafe { std::mem::zeroed() };
        unsafe {
            libc::FD_ZERO(&mut wfds);
            libc::FD_SET(fd, &mut wfds);
        }
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 200_000,
        };
        let ready = unsafe {
            libc::select(
                fd + 1,
                std::ptr::null_mut(),
                &mut wfds,
                std::ptr::null_mut(),
                &mut tv,
            )
        };
        if ready <= 0 {
            continue;
        }
        let rc = unsafe { libc::write(fd, frame[sent..].as_ptr().cast(), frame.len() - sent) };
        if rc > 0 {
            sent += rc as usize;
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock
                || err.kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            return false;
        }
    }
    true
}

fn spawn_ffmpeg_raw_pipe(args: &[String], ff_env: &[(String, String)]) -> Option<Child> {
    let mut cmd = Command::new(resolve_ffmpeg_bin());
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::null());
    for (k, v) in ff_env {
        cmd.env(k, v);
    }
    unsafe {
        apply_pdeathsig_pre_exec(&mut cmd);
    }
    cmd.spawn().ok()
}

fn spawn_window_capture(display: &str, wid: u32, ff_env: &[(String, String)]) -> Option<Child> {
    let vf = format!(
        "scale={WINDOW_FEED_WIDTH}:{WINDOW_FEED_HEIGHT}:force_original_aspect_ratio=decrease,\
         pad={WINDOW_FEED_WIDTH}:{WINDOW_FEED_HEIGHT}:(ow-iw)/2:(oh-ih)/2:color=black,format=yuv420p"
    );
    let args = [
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "x11grab".into(),
        "-window_id".into(),
        wid.to_string(),
        "-framerate".into(),
        WINDOW_FEED_FPS.to_string(),
        "-i".into(),
        display.to_string(),
        "-vf".into(),
        vf,
        "-f".into(),
        "rawvideo".into(),
        "pipe:1".into(),
    ];
    spawn_ffmpeg_raw_pipe(&args, ff_env)
}

fn spawn_cam_capture(
    cam_device: &str,
    cap_size: &str,
    out_w: u32,
    out_h: u32,
    ff_env: &[(String, String)],
) -> Option<Child> {
    let vf = format!(
        "scale={out_w}:{out_h}:force_original_aspect_ratio=increase,crop={out_w}:{out_h},setsar=1,format=yuv420p"
    );
    let args = [
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "v4l2".into(),
        "-input_format".into(),
        "yuyv422".into(),
        "-video_size".into(),
        cap_size.to_string(),
        "-framerate".into(),
        "30".into(),
        "-i".into(),
        cam_device.to_string(),
        "-vf".into(),
        vf,
        "-f".into(),
        "rawvideo".into(),
        "pipe:1".into(),
    ];
    spawn_ffmpeg_raw_pipe(&args, ff_env)
}

struct SharedState<T> {
    target: Option<T>,
    child: Option<Child>,
}

struct RawVideoPipeFeeder<T: PartialEq + Clone + Send + 'static> {
    shared: Arc<Mutex<SharedState<T>>>,
    generation: Arc<AtomicU64>,
    stopping: Arc<AtomicBool>,
    label: &'static str,
    handle: Option<JoinHandle<()>>,
}

impl<T: PartialEq + Clone + Send + 'static> RawVideoPipeFeeder<T> {
    fn start(
        pipe_path: PathBuf,
        width: u32,
        height: u32,
        label: &'static str,
        stopping: Arc<AtomicBool>,
        spawn_fn: SpawnChildFn<T>,
        on_lost: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let shared = Arc::new(Mutex::new(SharedState {
            target: None,
            child: None,
        }));
        let generation = Arc::new(AtomicU64::new(0));
        let sh_clone = Arc::clone(&shared);
        let gen_clone = Arc::clone(&generation);
        let stop_clone = Arc::clone(&stopping);
        let frame_bytes = (width as usize * height as usize * 3) / 2;

        let handle = thread::spawn(move || {
            let Ok(cpath) = CString::new(pipe_path.to_string_lossy().as_bytes()) else {
                return;
            };
            let fd = unsafe {
                libc::open(
                    cpath.as_ptr(),
                    libc::O_RDWR | libc::O_NONBLOCK | libc::O_NOFOLLOW,
                )
            };
            if fd < 0 {
                return;
            }
            let black = make_black_yuv420p(width, height);
            let mut frame_buf = vec![0u8; frame_bytes];
            let mut fast_fails: u32 = 0;
            let mut last_target: Option<T> = None;

            while !stop_clone.load(Ordering::Relaxed) {
                let (target, gen_id) = {
                    let st = sh_clone.lock().unwrap();
                    (st.target.clone(), gen_clone.load(Ordering::Acquire))
                };

                if target != last_target {
                    fast_fails = 0;
                    last_target = target.clone();
                }

                let Some(active_target) = target else {
                    if !write_frame_interruptible(fd, &black, &stop_clone, None) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(75));
                    continue;
                };

                let mut active_child = {
                    let mut st = sh_clone.lock().unwrap();
                    st.child.take()
                };
                let mut child_started_at = Instant::now();
                if active_child
                    .as_mut()
                    .map(|c| c.try_wait().ok().flatten().is_some())
                    .unwrap_or(true)
                {
                    if let Some(mut old_c) = active_child.take() {
                        terminate_child(&mut old_c, label);
                    }
                    if gen_clone.load(Ordering::Acquire) != gen_id {
                        continue;
                    }
                    let spawned = spawn_fn(&active_target);
                    if spawned.is_none() {
                        let lost_active = {
                            let mut st = sh_clone.lock().unwrap();
                            if st.target.as_ref() == Some(&active_target) {
                                st.target = None;
                                gen_clone.fetch_add(1, Ordering::Release);
                                true
                            } else {
                                false
                            }
                        };
                        if lost_active && let Some(cb) = &on_lost {
                            cb();
                        }
                        continue;
                    }
                    child_started_at = Instant::now();
                    active_child = spawned;
                }

                let Some(mut child) = active_child else {
                    continue;
                };
                let ok_read = if let Some(mut stdout) = child.stdout.take() {
                    let got = read_exact_interruptible(
                        &mut stdout,
                        &mut frame_buf,
                        &stop_clone,
                        gen_id,
                        &gen_clone,
                    );
                    if got && gen_clone.load(Ordering::Acquire) == gen_id {
                        child.stdout = Some(stdout);
                    }
                    got
                } else {
                    false
                };

                if !ok_read {
                    terminate_child(&mut child, label);
                    if !stop_clone.load(Ordering::Relaxed)
                        && gen_clone.load(Ordering::Acquire) == gen_id
                    {
                        let _ = write_frame_interruptible(fd, &black, &stop_clone, None);
                        if child_started_at.elapsed() < FAST_FAIL_THRESHOLD {
                            fast_fails = fast_fails.saturating_add(1);
                        } else {
                            fast_fails = 1;
                        }
                        if fast_fails >= MAX_CONSECUTIVE_FAST_FAILS {
                            let lost_active = {
                                let mut st = sh_clone.lock().unwrap();
                                if st.target.as_ref() == Some(&active_target) {
                                    st.target = None;
                                    gen_clone.fetch_add(1, Ordering::Release);
                                    true
                                } else {
                                    false
                                }
                            };
                            if lost_active && let Some(cb) = &on_lost {
                                cb();
                            }
                            fast_fails = 0;
                            continue;
                        }
                        let backoff_ms = 150u64 << (fast_fails.saturating_sub(1).min(3));
                        thread::sleep(Duration::from_millis(backoff_ms));
                    }
                    continue;
                }

                fast_fails = 0;

                {
                    let mut st = sh_clone.lock().unwrap();
                    if gen_clone.load(Ordering::Acquire) == gen_id && st.child.is_none() {
                        st.child = Some(child);
                    } else {
                        terminate_child(&mut child, label);
                        continue;
                    }
                }

                if !write_frame_interruptible(fd, &frame_buf, &stop_clone, None) {
                    break;
                }
            }

            let old_child = {
                let mut st = sh_clone.lock().unwrap();
                st.target = None;
                st.child.take()
            };
            if let Some(mut c) = old_child {
                let _ = c.stdout.take();
                terminate_child(&mut c, label);
            }
            unsafe {
                libc::close(fd);
            }
        });

        Self {
            shared,
            generation,
            stopping,
            label,
            handle: Some(handle),
        }
    }

    fn set_target(&self, target: Option<T>) {
        let old = {
            let mut st = self.shared.lock().unwrap();
            if st.target == target {
                return;
            }
            st.target = target;
            self.generation.fetch_add(1, Ordering::Release);
            st.child.take()
        };
        if let Some(mut c) = old {
            let _ = c.stdout.take();
            terminate_child(&mut c, self.label);
        }
    }

    fn stop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        self.set_target(None);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl<T: PartialEq + Clone + Send + 'static> Drop for RawVideoPipeFeeder<T> {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct WindowPipeFeeder {
    inner: RawVideoPipeFeeder<u32>,
}

impl WindowPipeFeeder {
    pub fn start(
        pipe_path: PathBuf,
        display: String,
        ff_env: Vec<(String, String)>,
        stopping: Arc<AtomicBool>,
        on_window_lost: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let spawn_fn: SpawnChildFn<u32> =
            Arc::new(move |&wid| spawn_window_capture(&display, wid, &ff_env));
        Self {
            inner: RawVideoPipeFeeder::start(
                pipe_path,
                WINDOW_FEED_WIDTH,
                WINDOW_FEED_HEIGHT,
                "window-feeder",
                stopping,
                spawn_fn,
                on_window_lost,
            ),
        }
    }

    pub fn set_target(&self, wid: Option<u32>) {
        self.inner.set_target(wid);
    }

    pub fn stop(&mut self) {
        self.inner.stop();
    }
}

pub struct MobileFeedConfig {
    pub scrcpy_mkv_pipe: PathBuf,
    pub video_pipe: PathBuf,
    pub audio_pipe: PathBuf,
    pub bridge_audio_pipe: PathBuf,
    pub vaapi_device: Option<PathBuf>,
    pub out_w: u32,
    pub out_h: u32,
    pub fit_mode: String,
    pub pad_top: bool,
    pub ff_env: Vec<(String, String)>,
    pub stopping: Arc<AtomicBool>,
    pub on_mobile_lost: Option<Arc<dyn Fn() + Send + Sync>>,
}

struct MobileBridgeArgs {
    scrcpy_mkv: PathBuf,
    bridge_audio: PathBuf,
    vaapi_device: Option<PathBuf>,
    out_w: u32,
    out_h: u32,
    fit_mode: String,
    pad_top: bool,
    ff_env: Vec<(String, String)>,
}

/// Build FFmpeg arguments for decoding scrcpy's MKV pipe into raw YUV420p video and PCM audio FIFOs.
fn build_mobile_bridge_args(cfg: &MobileBridgeArgs) -> Vec<String> {
    let scrcpy_mkv: &Path = &cfg.scrcpy_mkv;
    let bridge_audio: &Path = &cfg.bridge_audio;
    let vaapi_device = cfg.vaapi_device.as_deref();
    let out_w = cfg.out_w;
    let out_h = cfg.out_h;
    let fit_mode = cfg.fit_mode.as_str();
    let pad_top = cfg.pad_top;
    // -y is required so FFmpeg opens the pre-created bridge_audio FIFO instead of failing with "already exists".
    let mut args = vec![
        "-y".into(),
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if let Some(dev) = vaapi_device
        && dev.exists()
    {
        args.extend([
            "-hwaccel".into(),
            "vaapi".into(),
            "-hwaccel_device".into(),
            dev.to_string_lossy().into_owned(),
        ]);
    }
    let vf = match fit_mode {
        "zoom" => format!(
            "scale={out_w}:{out_h}:force_original_aspect_ratio=increase,crop={out_w}:{out_h},setsar=1,format=yuv420p"
        ),
        "stretch" => format!("scale={out_w}:{out_h},setsar=1,format=yuv420p"),
        "blur" => {
            let bw = (out_w / 4).saturating_sub((out_w / 4) % 2).max(320);
            let bh = (out_h / 4).saturating_sub((out_h / 4) % 2).max(180);
            format!(
                "split[_bg0][_fg0];\
                 [_bg0]scale={bw}:{bh}:force_original_aspect_ratio=increase,crop={bw}:{bh},\
                 boxblur=10:2,scale={out_w}:{out_h},setsar=1[_bg];\
                 [_fg0]scale={out_w}:{out_h}:force_original_aspect_ratio=decrease,setsar=1[_fg];\
                 [_bg][_fg]overlay=(W-w)/2:(H-h)/2,format=yuv420p"
            )
        }
        _ => {
            let py = if pad_top { "0" } else { "(oh-ih)/2" };
            format!(
                "scale={out_w}:{out_h}:force_original_aspect_ratio=decrease,\
                 pad={out_w}:{out_h}:(ow-iw)/2:{py}:color=#000000,setsar=1,format=yuv420p"
            )
        }
    };
    args.extend([
        "-probesize".into(),
        "524288".into(),
        "-analyzeduration".into(),
        "800000".into(),
        "-f".into(),
        "matroska".into(),
        "-i".into(),
        scrcpy_mkv.to_string_lossy().into_owned(),
        "-map".into(),
        "0:v".into(),
        "-vf".into(),
        vf,
        "-f".into(),
        "rawvideo".into(),
        "pipe:1".into(),
        "-map".into(),
        "0:a?".into(),
        "-ar".into(),
        "48000".into(),
        "-ac".into(),
        "2".into(),
        "-f".into(),
        "s16le".into(),
        bridge_audio.to_string_lossy().into_owned(),
    ]);
    args
}

fn spawn_mobile_bridge(cfg: &MobileBridgeArgs) -> Option<Child> {
    let args = build_mobile_bridge_args(cfg);
    spawn_ffmpeg_raw_pipe(&args, &cfg.ff_env)
}

pub struct MobilePipeFeeder {
    video_inner: RawVideoPipeFeeder<bool>,
    audio_stop: Arc<AtomicBool>,
    audio_handle: Option<JoinHandle<()>>,
}

impl MobilePipeFeeder {
    pub fn start(cfg: MobileFeedConfig) -> Self {
        let MobileFeedConfig {
            scrcpy_mkv_pipe,
            video_pipe,
            audio_pipe,
            bridge_audio_pipe,
            vaapi_device,
            out_w,
            out_h,
            fit_mode,
            pad_top,
            ff_env,
            stopping,
            on_mobile_lost,
        } = cfg;

        let audio_stop = Arc::new(AtomicBool::new(false));
        let a_stop_main = Arc::clone(&stopping);
        let a_stop_self = Arc::clone(&audio_stop);
        let br_a = bridge_audio_pipe.clone();
        let out_a = audio_pipe.clone();
        let audio_handle = thread::spawn(move || {
            let Ok(c_in) = CString::new(br_a.to_string_lossy().as_bytes()) else {
                return;
            };
            let Ok(c_out) = CString::new(out_a.to_string_lossy().as_bytes()) else {
                return;
            };
            let in_fd = unsafe {
                libc::open(
                    c_in.as_ptr(),
                    libc::O_RDWR | libc::O_NONBLOCK | libc::O_NOFOLLOW,
                )
            };
            let out_fd = unsafe {
                libc::open(
                    c_out.as_ptr(),
                    libc::O_RDWR | libc::O_NONBLOCK | libc::O_NOFOLLOW,
                )
            };
            if in_fd < 0 || out_fd < 0 {
                if in_fd >= 0 {
                    unsafe { libc::close(in_fd) };
                }
                if out_fd >= 0 {
                    unsafe { libc::close(out_fd) };
                }
                return;
            }
            const CHUNK: usize = 3840; // 20ms @ 48kHz stereo s16le (4 bytes/frame)
            let silence = vec![0u8; CHUNK];
            let mut buf = vec![0u8; CHUNK];
            let mut rem = [0u8; 4];
            let mut rem_len = 0usize;
            let mut aligned_buf = Vec::with_capacity(CHUNK + 4);
            while !a_stop_main.load(Ordering::Relaxed) && !a_stop_self.load(Ordering::Relaxed) {
                let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
                unsafe {
                    libc::FD_ZERO(&mut rfds);
                    libc::FD_SET(in_fd, &mut rfds);
                }
                let mut tv = libc::timeval {
                    tv_sec: 0,
                    tv_usec: 20_000,
                };
                let ready = unsafe {
                    libc::select(
                        in_fd + 1,
                        &mut rfds,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        &mut tv,
                    )
                };
                aligned_buf.clear();
                let mut read_ok = false;
                if ready > 0 {
                    let rc = unsafe { libc::read(in_fd, buf.as_mut_ptr().cast(), CHUNK) };
                    if rc > 0 {
                        read_ok = true;
                        aligned_buf.extend_from_slice(&rem[..rem_len]);
                        aligned_buf.extend_from_slice(&buf[..rc as usize]);
                        let keep = aligned_buf.len() & !3usize;
                        let tail = aligned_buf.len() - keep;
                        rem[..tail].copy_from_slice(&aligned_buf[keep..]);
                        rem_len = tail;
                        aligned_buf.truncate(keep);
                    }
                }
                if !read_ok {
                    if rem_len > 0 {
                        aligned_buf.extend_from_slice(&rem[..rem_len]);
                        aligned_buf.resize(4, 0);
                        rem_len = 0;
                    }
                    aligned_buf.extend_from_slice(&silence[aligned_buf.len()..]);
                }
                if !aligned_buf.is_empty()
                    && !write_frame_interruptible(
                        out_fd,
                        &aligned_buf,
                        &a_stop_main,
                        Some(&a_stop_self),
                    )
                {
                    break;
                }
            }
            unsafe {
                libc::close(in_fd);
                libc::close(out_fd);
            }
        });

        let bridge_cfg = MobileBridgeArgs {
            scrcpy_mkv: scrcpy_mkv_pipe,
            bridge_audio: bridge_audio_pipe,
            vaapi_device,
            out_w,
            out_h,
            fit_mode,
            pad_top,
            ff_env,
        };
        let spawn_fn: SpawnChildFn<bool> = Arc::new(move |_| spawn_mobile_bridge(&bridge_cfg));
        let video_inner = RawVideoPipeFeeder::start(
            video_pipe,
            out_w,
            out_h,
            "mobile-feeder",
            stopping,
            spawn_fn,
            on_mobile_lost,
        );
        Self {
            video_inner,
            audio_stop,
            audio_handle: Some(audio_handle),
        }
    }

    pub fn set_active(&self, active: bool) {
        self.video_inner
            .set_target(if active { Some(true) } else { None });
    }

    pub fn stop(&mut self) {
        self.audio_stop.store(true, Ordering::Release);
        self.video_inner.stop();
        if let Some(h) = self.audio_handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for MobilePipeFeeder {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct CamFeedConfig {
    pub pipe_path: PathBuf,
    pub cam_device: String,
    pub cap_size: String,
    pub out_w: u32,
    pub out_h: u32,
    pub ff_env: Vec<(String, String)>,
    pub stopping: Arc<AtomicBool>,
    pub on_cam_lost: Option<Arc<dyn Fn() + Send + Sync>>,
}

pub struct CamPipeFeeder {
    inner: RawVideoPipeFeeder<bool>,
}

impl CamPipeFeeder {
    pub fn start(cfg: CamFeedConfig) -> Self {
        let CamFeedConfig {
            pipe_path,
            cam_device,
            cap_size,
            out_w,
            out_h,
            ff_env,
            stopping,
            on_cam_lost,
        } = cfg;
        let spawn_fn: SpawnChildFn<bool> =
            Arc::new(move |_| spawn_cam_capture(&cam_device, &cap_size, out_w, out_h, &ff_env));
        Self {
            inner: RawVideoPipeFeeder::start(
                pipe_path,
                out_w,
                out_h,
                "cam-feeder",
                stopping,
                spawn_fn,
                on_cam_lost,
            ),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.inner
            .set_target(if enabled { Some(true) } else { None });
    }

    pub fn stop(&mut self) {
        self.inner.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn feeder_pumps_idle_black_frame_and_stops_cleanly() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_feed_{nanos}"));
        fs::create_dir_all(&td).unwrap();
        let fifo = td.join("win.yuv");
        let cfifo = CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);

        let stopping = Arc::new(AtomicBool::new(false));
        let mut feeder = WindowPipeFeeder::start(
            fifo.clone(),
            ":0.0".into(),
            vec![],
            Arc::clone(&stopping),
            None,
        );

        let mut f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0)
            .open(&fifo)
            .unwrap();
        let mut buf = [0u8; 4096];
        assert_eq!(f.read(&mut buf).unwrap(), 4096);
        assert!(buf.iter().all(|b| *b == 0x10));

        drop(f);
        feeder.stop();
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn cam_feeder_pumps_idle_black_frame_and_stops_cleanly() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_cam_feed_{nanos}"));
        fs::create_dir_all(&td).unwrap();
        let fifo = td.join("cam.yuv");
        let cfifo = CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);

        let stopping = Arc::new(AtomicBool::new(false));
        let mut cam = CamPipeFeeder::start(CamFeedConfig {
            pipe_path: fifo.clone(),
            cam_device: "/dev/video0".into(),
            cap_size: "640x480".into(),
            out_w: 64,
            out_h: 36,
            ff_env: vec![],
            stopping: Arc::clone(&stopping),
            on_cam_lost: None,
        });

        let mut f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0)
            .open(&fifo)
            .unwrap();
        let mut buf = [0u8; 1024];
        assert_eq!(f.read(&mut buf).unwrap(), 1024);
        assert!(buf.iter().all(|b| *b == 0x10));

        drop(f);
        cam.stop();
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn raw_feeder_fast_fail_backoff_clears_target_and_fires_on_lost() {
        use std::sync::atomic::AtomicUsize;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_ff_{nanos}"));
        fs::create_dir_all(&td).unwrap();
        let fifo = td.join("ff.yuv");
        let cfifo = CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);

        let stopping = Arc::new(AtomicBool::new(false));
        let spawns = Arc::new(AtomicUsize::new(0));
        let lost_hits = Arc::new(AtomicUsize::new(0));
        let spawns_c = Arc::clone(&spawns);
        let lost_c = Arc::clone(&lost_hits);

        let spawn_fn: SpawnChildFn<bool> = Arc::new(move |_| {
            spawns_c.fetch_add(1, Ordering::SeqCst);
            Command::new("true").stdout(Stdio::piped()).spawn().ok()
        });
        let on_lost: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            lost_c.fetch_add(1, Ordering::SeqCst);
        });

        let mut feeder = RawVideoPipeFeeder::start(
            fifo.clone(),
            64,
            36,
            "test-fastfail",
            Arc::clone(&stopping),
            spawn_fn,
            Some(on_lost),
        );
        let _reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0)
            .open(&fifo)
            .unwrap();
        feeder.set_target(Some(true));

        let deadline = Instant::now() + Duration::from_secs(5);
        while lost_hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(lost_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            MAX_CONSECUTIVE_FAST_FAILS as usize
        );
        assert_eq!(feeder.shared.lock().unwrap().target, None);

        feeder.stop();
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn on_lost_runs_unlocked_and_handles_spawn_none_without_deadlock() {
        use std::sync::atomic::AtomicUsize;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_nl_{nanos}"));
        fs::create_dir_all(&td).unwrap();
        let fifo = td.join("nl.yuv");
        let cfifo = CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);

        let stopping = Arc::new(AtomicBool::new(false));
        let slot_holder: Arc<Mutex<Option<Arc<RawVideoPipeFeeder<u32>>>>> =
            Arc::new(Mutex::new(None));
        let holder_cb = Arc::clone(&slot_holder);
        let lost_hits = Arc::new(AtomicUsize::new(0));
        let lost_cb = Arc::clone(&lost_hits);

        let spawn_fn: SpawnChildFn<u32> = Arc::new(|_| None);
        let on_lost: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            lost_cb.fetch_add(1, Ordering::SeqCst);
            if let Some(f) = holder_cb.lock().unwrap().as_ref() {
                f.set_target(None); // Would deadlock if on_lost still held Mutex!
            }
        });

        let feeder = Arc::new(RawVideoPipeFeeder::start(
            fifo.clone(),
            64,
            36,
            "test-unlocked",
            Arc::clone(&stopping),
            spawn_fn,
            Some(on_lost),
        ));
        *slot_holder.lock().unwrap() = Some(Arc::clone(&feeder));
        let _reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0)
            .open(&fifo)
            .unwrap();
        feeder.set_target(Some(7));

        let deadline = Instant::now() + Duration::from_secs(3);
        while lost_hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(lost_hits.load(Ordering::SeqCst), 1);
        *slot_holder.lock().unwrap() = None;
        let mut owned = Arc::try_unwrap(feeder).ok().expect("unique feeder");
        owned.stop();
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn mobile_feeder_aligns_partial_pcm_and_unblocks_stop_promptly() {
        use std::io::Write;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_mob_{nanos}"));
        fs::create_dir_all(&td).unwrap();
        let mk_fifo = |name: &str| {
            let p = td.join(name);
            let cp = CString::new(p.to_string_lossy().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(cp.as_ptr(), 0o600) }, 0);
            p
        };
        let sc_mkv = mk_fifo("m.mkv");
        let mv = mk_fifo("mv.yuv");
        let ma = mk_fifo("ma.pcm");
        let ba = mk_fifo("ba.pcm");

        let stopping = Arc::new(AtomicBool::new(false));
        let mut mf = MobilePipeFeeder::start(MobileFeedConfig {
            scrcpy_mkv_pipe: sc_mkv,
            video_pipe: mv.clone(),
            audio_pipe: ma.clone(),
            bridge_audio_pipe: ba.clone(),
            vaapi_device: None,
            out_w: 64,
            out_h: 36,
            fit_mode: "contain".into(),
            pad_top: false,
            ff_env: vec![],
            stopping: Arc::clone(&stopping),
            on_mobile_lost: None,
        });

        let _v_reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0)
            .open(&mv)
            .unwrap();
        let mut a_reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0)
            .open(&ma)
            .unwrap();
        let mut br_writer = fs::OpenOptions::new()
            .write(true)
            .custom_flags(0)
            .open(&ba)
            .unwrap();
        // Write 5 bytes (non-4-byte aligned): pump must emit 4-byte aligned frames first!
        br_writer.write_all(&[1, 2, 3, 4, 5]).unwrap();
        let mut out_pcm = [0u8; 4];
        a_reader.read_exact(&mut out_pcm).unwrap();
        assert_eq!(out_pcm, [1, 2, 3, 4]);

        // Unblock & verify stop completes even before stopping=true when reader exits
        drop(a_reader);
        mf.stop();
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn mobile_bridge_args_include_overwrite_flag_for_existing_audio_fifo() {
        let args = build_mobile_bridge_args(&MobileBridgeArgs {
            scrcpy_mkv: PathBuf::from("/tmp/scrcpy.mkv"),
            bridge_audio: PathBuf::from("/tmp/bridge_a.pcm"),
            vaapi_device: None,
            out_w: 1920,
            out_h: 972,
            fit_mode: "contain".into(),
            pad_top: true,
            ff_env: vec![],
        });
        assert!(args.iter().any(|a| a == "-y"));
        assert!(args.ends_with(&["-f".into(), "s16le".into(), "/tmp/bridge_a.pcm".into()]));
    }

    #[test]
    fn mobile_feeder_bridges_mkv_through_existing_audio_fifo() {
        use std::sync::atomic::AtomicUsize;
        let ff = resolve_ffmpeg_bin();
        assert!(ff.exists(), "ffmpeg required at {}", ff.display());

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_mob_bridge_{nanos}"));
        fs::create_dir_all(&td).unwrap();
        let mk_fifo = |name: &str| {
            let p = td.join(name);
            let cp = CString::new(p.to_string_lossy().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(cp.as_ptr(), 0o600) }, 0);
            p
        };
        let sc_mkv = mk_fifo("scrcpy.mkv");
        let mv = mk_fifo("mobile_v.yuv");
        let ma = mk_fifo("mobile_a.pcm");
        let ba = mk_fifo("bridge_a.pcm");

        let stopping = Arc::new(AtomicBool::new(false));
        let lost_hits = Arc::new(AtomicUsize::new(0));
        let lost_cb = Arc::clone(&lost_hits);
        let ff_env = crate::pipeline::build_ffmpeg_env();

        let mut producer = Command::new(&ff)
            .args([
                "-y",
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=30:duration=4",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-f",
                "matroska",
            ])
            .arg(&sc_mkv)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let mut mf = MobilePipeFeeder::start(MobileFeedConfig {
            scrcpy_mkv_pipe: sc_mkv,
            video_pipe: mv.clone(),
            audio_pipe: ma.clone(),
            bridge_audio_pipe: ba,
            vaapi_device: None,
            out_w: 64,
            out_h: 36,
            fit_mode: "contain".into(),
            pad_top: false,
            ff_env,
            stopping: Arc::clone(&stopping),
            on_mobile_lost: Some(Arc::new(move || {
                lost_cb.fetch_add(1, Ordering::SeqCst);
            })),
        });
        mf.set_active(true);

        let mut v_reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0)
            .open(&mv)
            .unwrap();
        let mut a_reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0)
            .open(&ma)
            .unwrap();

        let frame_len = (64 * 36 * 3) / 2;
        let mut v_buf = vec![0u8; frame_len];
        let mut saw_non_black = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            v_reader.read_exact(&mut v_buf).unwrap();
            if v_buf[..64 * 36].iter().any(|&y| y != 0x10) {
                saw_non_black = true;
                break;
            }
        }
        assert!(
            saw_non_black,
            "expected decoded mobile video frame, got only black frames"
        );

        let mut a_buf = [0u8; 3840];
        let mut saw_audio = false;
        while Instant::now() < deadline {
            a_reader.read_exact(&mut a_buf).unwrap();
            if a_buf.iter().any(|&b| b != 0) {
                saw_audio = true;
                break;
            }
        }
        assert!(
            saw_audio,
            "expected decoded mobile PCM audio, got only silence"
        );
        assert_eq!(lost_hits.load(Ordering::SeqCst), 0);

        drop(v_reader);
        drop(a_reader);
        mf.stop();
        terminate_child(&mut producer, "test-mkv-producer");
        let _ = fs::remove_dir_all(&td);
    }
}
