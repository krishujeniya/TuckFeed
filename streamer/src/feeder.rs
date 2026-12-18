use crate::config::{WINDOW_FEED_FPS, WINDOW_FEED_HEIGHT, WINDOW_FEED_WIDTH, resolve_ffmpeg_bin};
use crate::pipeline::{apply_pdeathsig_pre_exec, terminate_child};
use std::collections::VecDeque;
use std::ffi::CString;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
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

struct FrameSlot {
    buf: Vec<u8>,
    seq: u64,
}

/// Constant-FPS rawvideo pipe feeder decoupling child capture/decode from steady FIFO output.
struct RawVideoPipeFeeder<T: PartialEq + Clone + Send + 'static> {
    shared: Arc<Mutex<SharedState<T>>>,
    target_cv: Arc<Condvar>,
    generation: Arc<AtomicU64>,
    stopping: Arc<AtomicBool>,
    label: &'static str,
    reader_handle: Option<JoinHandle<()>>,
    writer_handle: Option<JoinHandle<()>>,
}

impl<T: PartialEq + Clone + Send + 'static> RawVideoPipeFeeder<T> {
    #[allow(clippy::too_many_arguments)]
    fn start(
        pipe_path: PathBuf,
        width: u32,
        height: u32,
        idle_fps: u32,
        active_fps: u32,
        label: &'static str,
        stopping: Arc<AtomicBool>,
        spawn_fn: SpawnChildFn<T>,
        on_lost: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let shared = Arc::new(Mutex::new(SharedState {
            target: None,
            child: None,
        }));
        let target_cv = Arc::new(Condvar::new());
        let generation = Arc::new(AtomicU64::new(0));
        let frame_bytes = (width as usize * height as usize * 3) / 2;
        let black = Arc::new(make_black_yuv420p(width, height));
        let frame_slot = Arc::new(Mutex::new(FrameSlot {
            buf: (*black).clone(),
            seq: 0,
        }));

        let sh_reader = Arc::clone(&shared);
        let cv_reader = Arc::clone(&target_cv);
        let gen_reader = Arc::clone(&generation);
        let stop_reader = Arc::clone(&stopping);
        let slot_reader = Arc::clone(&frame_slot);
        let black_reader = Arc::clone(&black);

        let reader_handle = thread::spawn(move || {
            let mut read_buf = vec![0u8; frame_bytes];
            let mut fast_fails: u32 = 0;
            let mut last_target: Option<T> = None;

            while !stop_reader.load(Ordering::Relaxed) {
                let (target, gen_id) = {
                    let mut st = sh_reader.lock().unwrap();
                    while st.target.is_none() && !stop_reader.load(Ordering::Relaxed) {
                        if last_target.is_some() {
                            last_target = None;
                            fast_fails = 0;
                            let mut slot = slot_reader.lock().unwrap();
                            slot.buf.copy_from_slice(&black_reader);
                            slot.seq = slot.seq.wrapping_add(1);
                        }
                        let (guard, _) = cv_reader
                            .wait_timeout(st, Duration::from_millis(50))
                            .unwrap();
                        st = guard;
                    }
                    (st.target.clone(), gen_reader.load(Ordering::Acquire))
                };

                if stop_reader.load(Ordering::Relaxed) {
                    break;
                }

                let Some(active_target) = target else {
                    continue;
                };

                if last_target.as_ref() != Some(&active_target) {
                    fast_fails = 0;
                    last_target = Some(active_target.clone());
                    let mut slot = slot_reader.lock().unwrap();
                    slot.buf.copy_from_slice(&black_reader);
                    slot.seq = slot.seq.wrapping_add(1);
                }

                let mut active_child = {
                    let mut st = sh_reader.lock().unwrap();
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
                    if gen_reader.load(Ordering::Acquire) != gen_id {
                        continue;
                    }
                    let spawned = spawn_fn(&active_target);
                    if spawned.is_none() {
                        let lost_active = {
                            let mut st = sh_reader.lock().unwrap();
                            if st.target.as_ref() == Some(&active_target) {
                                st.target = None;
                                gen_reader.fetch_add(1, Ordering::Release);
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
                        &mut read_buf,
                        &stop_reader,
                        gen_id,
                        &gen_reader,
                    );
                    if got && gen_reader.load(Ordering::Acquire) == gen_id {
                        child.stdout = Some(stdout);
                    }
                    got
                } else {
                    false
                };

                if !ok_read {
                    terminate_child(&mut child, label);
                    if !stop_reader.load(Ordering::Relaxed)
                        && gen_reader.load(Ordering::Acquire) == gen_id
                    {
                        if child_started_at.elapsed() < FAST_FAIL_THRESHOLD {
                            fast_fails = fast_fails.saturating_add(1);
                        } else {
                            fast_fails = 1;
                        }
                        if fast_fails >= MAX_CONSECUTIVE_FAST_FAILS {
                            let lost_active = {
                                let mut st = sh_reader.lock().unwrap();
                                if st.target.as_ref() == Some(&active_target) {
                                    st.target = None;
                                    gen_reader.fetch_add(1, Ordering::Release);
                                    true
                                } else {
                                    false
                                }
                            };
                            {
                                let mut slot = slot_reader.lock().unwrap();
                                slot.buf.copy_from_slice(&black_reader);
                                slot.seq = slot.seq.wrapping_add(1);
                            }
                            if lost_active && let Some(cb) = &on_lost {
                                cb();
                            }
                            fast_fails = 0;
                            continue;
                        }
                        let backoff_ms = 150u64 << (fast_fails.saturating_sub(1).min(3));
                        let deadline = Instant::now() + Duration::from_millis(backoff_ms);
                        while Instant::now() < deadline
                            && !stop_reader.load(Ordering::Relaxed)
                            && gen_reader.load(Ordering::Acquire) == gen_id
                        {
                            thread::sleep(Duration::from_millis(20));
                        }
                    }
                    continue;
                }

                fast_fails = 0;

                {
                    let mut st = sh_reader.lock().unwrap();
                    if gen_reader.load(Ordering::Acquire) == gen_id && st.child.is_none() {
                        st.child = Some(child);
                    } else {
                        terminate_child(&mut child, label);
                        continue;
                    }
                }

                let mut slot = slot_reader.lock().unwrap();
                if gen_reader.load(Ordering::Acquire) == gen_id {
                    std::mem::swap(&mut slot.buf, &mut read_buf);
                    slot.seq = slot.seq.wrapping_add(1);
                }
            }

            let old_child = {
                let mut st = sh_reader.lock().unwrap();
                st.target = None;
                st.child.take()
            };
            if let Some(mut c) = old_child {
                let _ = c.stdout.take();
                terminate_child(&mut c, label);
            }
        });

        let stop_writer = Arc::clone(&stopping);
        let slot_writer = Arc::clone(&frame_slot);
        let sh_writer = Arc::clone(&shared);
        let idle_interval = Duration::from_nanos(1_000_000_000 / u64::from(idle_fps.max(1)));
        let active_interval = Duration::from_nanos(1_000_000_000 / u64::from(active_fps.max(1)));
        let writer_handle = thread::spawn(move || {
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
            let mut write_buf = (*black).clone();
            let mut last_seq = 0u64;
            let mut next_tick = Instant::now();

            while !stop_writer.load(Ordering::Relaxed) {
                let is_active = sh_writer.lock().unwrap().target.is_some();
                let frame_interval = if is_active {
                    active_interval
                } else {
                    idle_interval
                };
                {
                    let slot = slot_writer.lock().unwrap();
                    if slot.seq != last_seq {
                        write_buf.copy_from_slice(&slot.buf);
                        last_seq = slot.seq;
                    }
                }

                if !write_frame_interruptible(fd, &write_buf, &stop_writer, None) {
                    break;
                }

                next_tick += frame_interval;
                let now = Instant::now();
                if now > next_tick {
                    // Reset pacing anchor after startup pipe backpressure to avoid burst catch-up.
                    if now.duration_since(next_tick) > frame_interval * 4 {
                        next_tick = now;
                    }
                    continue;
                }
                while !stop_writer.load(Ordering::Relaxed) {
                    let rem = next_tick.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    thread::sleep(rem.min(Duration::from_millis(10)));
                }
            }

            unsafe {
                libc::close(fd);
            }
        });

        Self {
            shared,
            target_cv,
            generation,
            stopping,
            label,
            reader_handle: Some(reader_handle),
            writer_handle: Some(writer_handle),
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
            let child = st.child.take();
            self.target_cv.notify_all();
            child
        };
        if let Some(mut c) = old {
            let _ = c.stdout.take();
            terminate_child(&mut c, self.label);
        }
    }

    fn stop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        self.set_target(None);
        self.target_cv.notify_all();
        if let Some(h) = self.reader_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.writer_handle.take() {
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
        Self::start_with_fps(
            pipe_path,
            display,
            WINDOW_FEED_FPS,
            ff_env,
            stopping,
            on_window_lost,
        )
    }

    pub fn start_with_fps(
        pipe_path: PathBuf,
        display: String,
        fps: u32,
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
                fps.min(15),
                fps,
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
    pub fps: u32,
    pub fit_mode: String,
    pub pad_top: bool,
    pub output_nv12: bool,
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
    output_nv12: bool,
    ff_env: Vec<(String, String)>,
}

/// Build FFmpeg arguments for decoding scrcpy's MKV pipe into raw NV12/YUV420p video and PCM audio FIFOs.
fn build_mobile_bridge_args(cfg: &MobileBridgeArgs) -> Vec<String> {
    let scrcpy_mkv: &Path = &cfg.scrcpy_mkv;
    let bridge_audio: &Path = &cfg.bridge_audio;
    let vaapi_device = cfg.vaapi_device.as_deref();
    let out_w = cfg.out_w;
    let out_h = cfg.out_h;
    let fit_mode = cfg.fit_mode.as_str();
    let pad_top = cfg.pad_top;
    let out_pix_fmt = if cfg.output_nv12 { "nv12" } else { "yuv420p" };
    let vaapi_active = vaapi_device.is_some_and(Path::exists);
    let use_scale_vaapi = vaapi_active && matches!(fit_mode, "contain" | "zoom" | "stretch");
    // -y is required so FFmpeg opens the pre-created bridge_audio FIFO instead of failing with "already exists".
    let mut args = vec![
        "-y".into(),
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if vaapi_active && let Some(dev) = vaapi_device {
        args.extend([
            "-hwaccel".into(),
            "vaapi".into(),
            "-hwaccel_device".into(),
            dev.to_string_lossy().into_owned(),
        ]);
        if use_scale_vaapi {
            args.extend(["-hwaccel_output_format".into(), "vaapi".into()]);
        }
    }
    args.extend([
        "-probesize".into(),
        "524288".into(),
        "-analyzeduration".into(),
        "800000".into(),
        "-f".into(),
        "matroska".into(),
        "-i".into(),
        scrcpy_mkv.to_string_lossy().into_owned(),
    ]);
    let fmt_tail = if cfg.output_nv12 {
        ""
    } else {
        ",format=yuv420p"
    };
    let vf = if use_scale_vaapi {
        match fit_mode {
            "zoom" => format!(
                "scale_vaapi=w={out_w}:h={out_h}:force_original_aspect_ratio=increase:extra_hw_frames=4,\
                 hwdownload,format=nv12,crop={out_w}:{out_h},setsar=1{fmt_tail}"
            ),
            "stretch" => format!(
                "scale_vaapi=w={out_w}:h={out_h}:extra_hw_frames=4,hwdownload,format=nv12,setsar=1{fmt_tail}"
            ),
            _ => {
                let py = if pad_top { "0" } else { "(oh-ih)/2" };
                format!(
                    "scale_vaapi=w={out_w}:h={out_h}:force_original_aspect_ratio=decrease:extra_hw_frames=4,\
                     hwdownload,format=nv12,pad={out_w}:{out_h}:(ow-iw)/2:{py}:color=#000000,setsar=1{fmt_tail}"
                )
            }
        }
    } else {
        match fit_mode {
            "zoom" => format!(
                "scale={out_w}:{out_h}:flags=fast_bilinear:force_original_aspect_ratio=increase,crop={out_w}:{out_h},setsar=1,format={out_pix_fmt}"
            ),
            "stretch" => {
                format!("scale={out_w}:{out_h}:flags=fast_bilinear,setsar=1,format={out_pix_fmt}")
            }
            "blur" => {
                let bw = (out_w / 4).saturating_sub((out_w / 4) % 2).max(320);
                let bh = (out_h / 4).saturating_sub((out_h / 4) % 2).max(180);
                format!(
                    "split[_bg0][_fg0];\
                     [_bg0]scale={bw}:{bh}:flags=fast_bilinear:force_original_aspect_ratio=increase,crop={bw}:{bh},\
                     boxblur=10:2,scale={out_w}:{out_h}:flags=fast_bilinear,setsar=1[_bg];\
                     [_fg0]scale={out_w}:{out_h}:flags=fast_bilinear:force_original_aspect_ratio=decrease,setsar=1[_fg];\
                     [_bg][_fg]overlay=(W-w)/2:(H-h)/2,format={out_pix_fmt}"
                )
            }
            _ => {
                let py = if pad_top { "0" } else { "(oh-ih)/2" };
                format!(
                    "scale={out_w}:{out_h}:flags=fast_bilinear:force_original_aspect_ratio=decrease,\
                     pad={out_w}:{out_h}:(ow-iw)/2:{py}:color=#000000,setsar=1,format={out_pix_fmt}"
                )
            }
        }
    };
    args.extend([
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

struct AudioRing {
    buf: VecDeque<u8>,
    buffering: bool,
    buffered_ticks: u8,
}

pub struct MobilePipeFeeder {
    video_inner: RawVideoPipeFeeder<bool>,
    audio_stop: Arc<AtomicBool>,
    audio_reader_handle: Option<JoinHandle<()>>,
    audio_writer_handle: Option<JoinHandle<()>>,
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
            fps,
            fit_mode,
            pad_top,
            output_nv12,
            ff_env,
            stopping,
            on_mobile_lost,
        } = cfg;

        const CHUNK: usize = 3840; // 20ms @ 48kHz stereo s16le (4 bytes/frame)
        const PREBUFFER_BYTES: usize = CHUNK * 2; // 40ms jitter buffer prevents 21.3ms AAC frame underruns
        const MAX_RING_BYTES: usize = CHUNK * 12; // cap buffered latency at 240ms

        let audio_stop = Arc::new(AtomicBool::new(false));
        let audio_ring = Arc::new(Mutex::new(AudioRing {
            buf: VecDeque::with_capacity(MAX_RING_BYTES),
            buffering: true,
            buffered_ticks: 0,
        }));

        let r_stop_main = Arc::clone(&stopping);
        let r_stop_self = Arc::clone(&audio_stop);
        let r_ring = Arc::clone(&audio_ring);
        let br_a = bridge_audio_pipe.clone();
        let audio_reader_handle = thread::spawn(move || {
            let Ok(c_in) = CString::new(br_a.to_string_lossy().as_bytes()) else {
                return;
            };
            let in_fd = unsafe {
                libc::open(
                    c_in.as_ptr(),
                    libc::O_RDWR | libc::O_NONBLOCK | libc::O_NOFOLLOW,
                )
            };
            if in_fd < 0 {
                return;
            }
            let mut buf = [0u8; CHUNK * 2];
            while !r_stop_main.load(Ordering::Relaxed) && !r_stop_self.load(Ordering::Relaxed) {
                let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
                unsafe {
                    libc::FD_ZERO(&mut rfds);
                    libc::FD_SET(in_fd, &mut rfds);
                }
                let mut tv = libc::timeval {
                    tv_sec: 0,
                    tv_usec: 40_000,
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
                if ready <= 0 {
                    continue;
                }
                loop {
                    let rc = unsafe { libc::read(in_fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if rc > 0 {
                        let mut ring = r_ring.lock().unwrap();
                        ring.buf.extend(&buf[..rc as usize]);
                        if ring.buf.len() > MAX_RING_BYTES {
                            let drop_n = ((ring.buf.len() - MAX_RING_BYTES + 3) & !3usize)
                                .min(ring.buf.len());
                            ring.buf.drain(..drop_n);
                        }
                    } else {
                        break;
                    }
                }
            }
            unsafe {
                libc::close(in_fd);
            }
        });

        let w_stop_main = Arc::clone(&stopping);
        let w_stop_self = Arc::clone(&audio_stop);
        let w_ring = Arc::clone(&audio_ring);
        let out_a = audio_pipe.clone();
        let audio_writer_handle = thread::spawn(move || {
            let Ok(c_out) = CString::new(out_a.to_string_lossy().as_bytes()) else {
                return;
            };
            let out_fd = unsafe {
                libc::open(
                    c_out.as_ptr(),
                    libc::O_RDWR | libc::O_NONBLOCK | libc::O_NOFOLLOW,
                )
            };
            if out_fd < 0 {
                return;
            }
            let tick = Duration::from_millis(20);
            let mut next_tick = Instant::now();
            let mut out_chunk = vec![0u8; CHUNK];

            while !w_stop_main.load(Ordering::Relaxed) && !w_stop_self.load(Ordering::Relaxed) {
                {
                    let mut ring = w_ring.lock().unwrap();
                    if ring.buffering {
                        if ring.buf.len() >= PREBUFFER_BYTES
                            || (!ring.buf.is_empty() && ring.buffered_ticks >= 2)
                        {
                            ring.buffering = false;
                            ring.buffered_ticks = 0;
                        } else if !ring.buf.is_empty() {
                            ring.buffered_ticks = ring.buffered_ticks.saturating_add(1);
                        }
                    }
                    if !ring.buffering {
                        let avail = (ring.buf.len() & !3usize).min(CHUNK);
                        if avail > 0 {
                            for b in out_chunk.iter_mut().take(avail) {
                                *b = ring.buf.pop_front().unwrap_or(0);
                            }
                            if avail < CHUNK {
                                out_chunk[avail..].fill(0);
                                ring.buffering = true;
                                ring.buffered_ticks = 0;
                            }
                        } else {
                            out_chunk.fill(0);
                            ring.buffering = true;
                            ring.buffered_ticks = 0;
                        }
                    } else {
                        out_chunk.fill(0);
                    }
                }

                if !write_frame_interruptible(out_fd, &out_chunk, &w_stop_main, Some(&w_stop_self))
                {
                    break;
                }

                next_tick += tick;
                let now = Instant::now();
                if now > next_tick {
                    if now.duration_since(next_tick) > tick * 4 {
                        next_tick = now;
                    }
                    continue;
                }
                while !w_stop_main.load(Ordering::Relaxed) && !w_stop_self.load(Ordering::Relaxed) {
                    let rem = next_tick.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    thread::sleep(rem.min(Duration::from_millis(10)));
                }
            }
            unsafe {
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
            output_nv12,
            ff_env,
        };
        let vaapi_first_try = Arc::new(AtomicBool::new(true));
        let spawn_fn: SpawnChildFn<bool> = Arc::new(move |_| {
            let use_vaapi = vaapi_first_try.swap(false, Ordering::AcqRel);
            if use_vaapi {
                spawn_mobile_bridge(&bridge_cfg)
            } else {
                let sw_cfg = MobileBridgeArgs {
                    scrcpy_mkv: bridge_cfg.scrcpy_mkv.clone(),
                    bridge_audio: bridge_cfg.bridge_audio.clone(),
                    vaapi_device: None,
                    out_w: bridge_cfg.out_w,
                    out_h: bridge_cfg.out_h,
                    fit_mode: bridge_cfg.fit_mode.clone(),
                    pad_top: bridge_cfg.pad_top,
                    output_nv12: bridge_cfg.output_nv12,
                    ff_env: bridge_cfg.ff_env.clone(),
                };
                spawn_mobile_bridge(&sw_cfg)
            }
        });
        let video_inner = RawVideoPipeFeeder::start(
            video_pipe,
            out_w,
            out_h,
            fps,
            fps,
            "mobile-feeder",
            stopping,
            spawn_fn,
            on_mobile_lost,
        );
        Self {
            video_inner,
            audio_stop,
            audio_reader_handle: Some(audio_reader_handle),
            audio_writer_handle: Some(audio_writer_handle),
        }
    }

    pub fn set_active(&self, active: bool) {
        self.video_inner
            .set_target(if active { Some(true) } else { None });
    }

    pub fn stop(&mut self) {
        // Stop video/bridge child first so it never blocks writing bridge_audio during teardown.
        self.video_inner.stop();
        self.audio_stop.store(true, Ordering::Release);
        if let Some(h) = self.audio_reader_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.audio_writer_handle.take() {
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
    pub fps: u32,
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
            fps,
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
                fps.min(15),
                fps,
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
            fps: 60,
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
            60,
            60,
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
            60,
            60,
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
            fps: 60,
            fit_mode: "contain".into(),
            pad_top: false,
            output_nv12: false,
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
        // Write 5 bytes (non-4-byte aligned): pump must emit 4-byte aligned frames without losing alignment.
        br_writer.write_all(&[1, 2, 3, 4, 5]).unwrap();
        let mut chunk = [0u8; 3840];
        let mut found_aligned = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            a_reader.read_exact(&mut chunk).unwrap();
            if chunk[..4] == [1, 2, 3, 4] {
                assert!(chunk[4..].iter().all(|&b| b == 0));
                found_aligned = true;
                break;
            }
            assert!(chunk.iter().all(|&b| b == 0));
        }
        assert!(found_aligned, "expected 4-byte aligned PCM chunk [1,2,3,4]");

        // Unblock & verify stop completes even before stopping=true when reader exits
        drop(a_reader);
        mf.stop();
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn mobile_feeder_paces_aac_cadence_audio_without_silence_gaps() {
        use std::io::Write;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_aac_{nanos}"));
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
            fps: 60,
            fit_mode: "contain".into(),
            pad_top: false,
            output_nv12: false,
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

        let writer_handle = thread::spawn(move || {
            let frame = vec![0x5au8; 4096]; // 1024 stereo samples @ 48kHz = 21.33ms
            for _ in 0..10 {
                if br_writer.write_all(&frame).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(21));
            }
        });

        let mut chunk = [0u8; 3840];
        let mut active_chunks = 0usize;
        let mut gap_after_active = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && active_chunks < 8 {
            a_reader.read_exact(&mut chunk).unwrap();
            let all_active = chunk.iter().all(|&b| b == 0x5a);
            if all_active {
                active_chunks += 1;
            } else if active_chunks > 0 {
                gap_after_active = true;
                break;
            }
        }
        assert!(
            !gap_after_active,
            "detected silence gap inside active AAC audio stream"
        );
        assert!(
            active_chunks >= 8,
            "expected continuous active PCM chunks, got {active_chunks}"
        );

        let _ = writer_handle.join();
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
            output_nv12: true,
            ff_env: vec![],
        });
        assert!(args.iter().any(|a| a == "-y"));
        assert!(!args.iter().any(|a| a == "vaapi"));
        assert!(args.iter().any(|a| a.contains("flags=fast_bilinear")));
        assert!(args.iter().any(|a| a.contains("format=nv12")));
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
            fps: 60,
            fit_mode: "contain".into(),
            pad_top: false,
            output_nv12: false,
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
