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

const FRAME_BYTES: usize = (WINDOW_FEED_WIDTH as usize * WINDOW_FEED_HEIGHT as usize * 3) / 2;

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

fn spawn_window_capture(display: &str, wid: u32, ff_env: &[(String, String)]) -> Option<Child> {
    let vf = format!(
        "scale={WINDOW_FEED_WIDTH}:{WINDOW_FEED_HEIGHT}:force_original_aspect_ratio=decrease,\
         pad={WINDOW_FEED_WIDTH}:{WINDOW_FEED_HEIGHT}:(ow-iw)/2:(oh-ih)/2:color=black,format=yuv420p"
    );
    let mut cmd = Command::new(resolve_ffmpeg_bin());
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "x11grab",
        "-window_id",
        &wid.to_string(),
        "-framerate",
        &WINDOW_FEED_FPS.to_string(),
        "-i",
        display,
        "-vf",
        &vf,
        "-f",
        "rawvideo",
        "pipe:1",
    ])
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

struct SharedState {
    target_wid: Option<u32>,
    child: Option<Child>,
}

pub struct WindowPipeFeeder {
    shared: Arc<Mutex<SharedState>>,
    generation: Arc<AtomicU64>,
    stopping: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WindowPipeFeeder {
    pub fn start(
        pipe_path: PathBuf,
        display: String,
        ff_env: Vec<(String, String)>,
        stopping: Arc<AtomicBool>,
        on_window_lost: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let shared = Arc::new(Mutex::new(SharedState {
            target_wid: None,
            child: None,
        }));
        let generation = Arc::new(AtomicU64::new(0));

        let sh_clone = Arc::clone(&shared);
        let gen_clone = Arc::clone(&generation);
        let stop_clone = Arc::clone(&stopping);

        let handle = thread::spawn(move || {
            let Ok(cpath) = CString::new(pipe_path.to_string_lossy().as_bytes()) else {
                return;
            };
            let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
            if fd < 0 {
                return;
            }
            let black = make_black_yuv420p(WINDOW_FEED_WIDTH, WINDOW_FEED_HEIGHT);
            let mut frame_buf = vec![0u8; FRAME_BYTES];

            while !stop_clone.load(Ordering::Relaxed) {
                let (wid, gen_id) = {
                    let st = sh_clone.lock().unwrap();
                    (st.target_wid, gen_clone.load(Ordering::Acquire))
                };

                let Some(active_wid) = wid else {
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
                        terminate_child(&mut old_c, "window-feeder");
                    }
                    let spawned = spawn_window_capture(&display, active_wid, &ff_env);
                    if spawned.is_none() {
                        let mut st = sh_clone.lock().unwrap();
                        if st.target_wid == Some(active_wid) {
                            st.target_wid = None;
                            gen_clone.fetch_add(1, Ordering::Release);
                        }
                        if let Some(cb) = &on_window_lost {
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
                    terminate_child(&mut child, "window-feeder");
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
                        terminate_child(&mut child, "window-feeder");
                        continue;
                    }
                }

                if !write_frame_interruptible(fd, &frame_buf, &stop_clone) {
                    break;
                }
            }

            let old_child = {
                let mut st = sh_clone.lock().unwrap();
                st.target_wid = None;
                st.child.take()
            };
            if let Some(mut c) = old_child {
                let _ = c.stdout.take();
                terminate_child(&mut c, "window-feeder");
            }
            unsafe {
                libc::close(fd);
            }
        });

        Self {
            shared,
            generation,
            stopping,
            handle: Some(handle),
        }
    }

    pub fn set_target(&self, wid: Option<u32>) {
        let old = {
            let mut st = self.shared.lock().unwrap();
            if st.target_wid == wid {
                return;
            }
            st.target_wid = wid;
            self.generation.fetch_add(1, Ordering::Release);
            st.child.take()
        };
        if let Some(mut c) = old {
            let _ = c.stdout.take();
            terminate_child(&mut c, "window-feeder");
        }
    }

    pub fn stop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        self.set_target(None);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WindowPipeFeeder {
    fn drop(&mut self) {
        self.stop();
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
}
