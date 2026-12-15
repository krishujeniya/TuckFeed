use crate::config::{WINDOW_FEED_FPS, WINDOW_FEED_HEIGHT, WINDOW_FEED_WIDTH, resolve_ffmpeg_bin};
use crate::pipeline::{apply_pdeathsig_pre_exec, terminate_child};
use std::ffi::CString;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

type SpawnChildFn<T> = Arc<dyn Fn(&T) -> Option<Child> + Send + Sync>;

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
        let ready = unsafe { libc::select(fd + 1, &mut rfds, std::ptr::null_mut(), std::ptr::null_mut(), &mut tv) };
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

fn write_frame_interruptible(fd: i32, frame: &[u8], stopping: &AtomicBool) -> bool {
    let mut sent = 0usize;
    while sent < frame.len() {
        if stopping.load(Ordering::Relaxed) {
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
        let ready = unsafe { libc::select(fd + 1, std::ptr::null_mut(), &mut wfds, std::ptr::null_mut(), &mut tv) };
        if ready <= 0 {
            continue;
        }
        let rc = unsafe { libc::write(fd, frame[sent..].as_ptr().cast(), frame.len() - sent) };
        if rc > 0 {
            sent += rc as usize;
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock || err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
    }
    true
}

fn spawn_ffmpeg_raw_pipe(args: &[String], ff_env: &[(String, String)]) -> Option<Child> {
    let mut cmd = Command::new(resolve_ffmpeg_bin());
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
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
            let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
            if fd < 0 {
                return;
            }
            let black = make_black_yuv420p(width, height);
            let mut frame_buf = vec![0u8; frame_bytes];

            while !stop_clone.load(Ordering::Relaxed) {
                let (target, gen_id) = {
                    let st = sh_clone.lock().unwrap();
                    (st.target.clone(), gen_clone.load(Ordering::Acquire))
                };

                let Some(active_target) = target else {
                    if !write_frame_interruptible(fd, &black, &stop_clone) {
                        break;
                    }
                    for _ in 0..10 {
                        if stop_clone.load(Ordering::Relaxed) || gen_clone.load(Ordering::Acquire) != gen_id {
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                    continue;
                };

                let mut active_child = {
                    let mut st = sh_clone.lock().unwrap();
                    st.child.take()
                };
                if active_child.as_mut().map(|c| c.try_wait().ok().flatten().is_some()).unwrap_or(true) {
                    if let Some(mut old_c) = active_child.take() {
                        terminate_child(&mut old_c, label);
                    }
                    let spawned = spawn_fn(&active_target);
                    if spawned.is_none() {
                        let mut st = sh_clone.lock().unwrap();
                        if st.target.as_ref() == Some(&active_target) {
                            st.target = None;
                            gen_clone.fetch_add(1, Ordering::Release);
                        }
                        if let Some(cb) = &on_lost {
                            cb();
                        }
                        continue;
                    }
                    active_child = spawned;
                }

                let Some(mut child) = active_child else {
                    continue;
                };
                let ok_read = if let Some(mut stdout) = child.stdout.take() {
                    let got = read_exact_interruptible(&mut stdout, &mut frame_buf, &stop_clone, gen_id, &gen_clone);
                    if got && gen_clone.load(Ordering::Acquire) == gen_id {
                        child.stdout = Some(stdout);
                    }
                    got
                } else {
                    false
                };

                if !ok_read {
                    terminate_child(&mut child, label);
                    if !stop_clone.load(Ordering::Relaxed) && gen_clone.load(Ordering::Acquire) == gen_id {
                        let _ = write_frame_interruptible(fd, &black, &stop_clone);
                        thread::sleep(Duration::from_millis(120));
                    }
                    continue;
                }

                {
                    let mut st = sh_clone.lock().unwrap();
                    if gen_clone.load(Ordering::Acquire) == gen_id && st.child.is_none() {
                        st.child = Some(child);
                    } else {
                        terminate_child(&mut child, label);
                        continue;
                    }
                }

                if !write_frame_interruptible(fd, &frame_buf, &stop_clone) {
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
        let spawn_fn: SpawnChildFn<u32> = Arc::new(move |&wid| spawn_window_capture(&display, wid, &ff_env));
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
        self.inner.set_target(if enabled { Some(true) } else { None });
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
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_feed_{nanos}"));
        fs::create_dir_all(&td).unwrap();
        let fifo = td.join("win.yuv");
        let cfifo = CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);

        let stopping = Arc::new(AtomicBool::new(false));
        let mut feeder = WindowPipeFeeder::start(fifo.clone(), ":0.0".into(), vec![], Arc::clone(&stopping), None);

        let mut f = fs::OpenOptions::new().read(true).custom_flags(0).open(&fifo).unwrap();
        let mut buf = [0u8; 4096];
        assert_eq!(f.read(&mut buf).unwrap(), 4096);
        assert!(buf.iter().all(|b| *b == 0x10));

        drop(f);
        feeder.stop();
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn cam_feeder_pumps_idle_black_frame_and_stops_cleanly() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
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

        let mut f = fs::OpenOptions::new().read(true).custom_flags(0).open(&fifo).unwrap();
        let mut buf = [0u8; 1024];
        assert_eq!(f.read(&mut buf).unwrap(), 1024);
        assert!(buf.iter().all(|b| *b == 0x10));

        drop(f);
        cam.stop();
        let _ = fs::remove_dir_all(&td);
    }
}
