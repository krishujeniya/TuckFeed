use crate::config::{TuckError, Result, resolve_libzmq_path};
use libc::{RTLD_LAZY, c_char, c_int, c_void, size_t};
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

type ZmqCtxNewFn = unsafe extern "C" fn() -> *mut c_void;
type ZmqSocketFn = unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void;
type ZmqSetsockoptFn = unsafe extern "C" fn(*mut c_void, c_int, *const c_void, size_t) -> c_int;
type ZmqConnectFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int;
type ZmqSendFn = unsafe extern "C" fn(*mut c_void, *const c_void, size_t, c_int) -> c_int;
type ZmqRecvFn = unsafe extern "C" fn(*mut c_void, *mut c_void, size_t, c_int) -> c_int;
type ZmqCloseFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type ZmqCtxTermFn = unsafe extern "C" fn(*mut c_void) -> c_int;

pub trait SceneController: Send + Sync {
    fn set_scene(&self, scene_idx: u8, audio_on: bool) -> bool;
    fn set_game_audio(&self, on: bool) -> bool;
    fn set_mic_audio(&self, on: bool) -> bool;
}

struct ZmqApi {
    handle: *mut c_void,
    ctx_new: ZmqCtxNewFn,
    socket: ZmqSocketFn,
    setsockopt: ZmqSetsockoptFn,
    connect: ZmqConnectFn,
    send: ZmqSendFn,
    recv: ZmqRecvFn,
    close: ZmqCloseFn,
    ctx_term: ZmqCtxTermFn,
}

unsafe impl Send for ZmqApi {}

unsafe fn load_sym<T: Copy>(handle: *mut c_void, name: &CStr) -> Result<T> {
    let ptr = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if ptr.is_null() {
        return Err(TuckError::Validation(format!(
            "Missing libzmq symbol {:?}",
            name
        )));
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

impl ZmqApi {
    fn load(lib_path: &str) -> Result<Self> {
        let cpath = CString::new(lib_path)
            .map_err(|_| TuckError::Validation("Invalid libzmq path".into()))?;
        let handle = unsafe { libc::dlopen(cpath.as_ptr(), RTLD_LAZY) };
        if handle.is_null() {
            return Err(TuckError::Validation(format!("Unable to load libzmq ({lib_path})")));
        }
        unsafe {
            Ok(Self {
                handle,
                ctx_new: load_sym(handle, c"zmq_ctx_new")?,
                socket: load_sym(handle, c"zmq_socket")?,
                setsockopt: load_sym(handle, c"zmq_setsockopt")?,
                connect: load_sym(handle, c"zmq_connect")?,
                send: load_sym(handle, c"zmq_send")?,
                recv: load_sym(handle, c"zmq_recv")?,
                close: load_sym(handle, c"zmq_close")?,
                ctx_term: load_sym(handle, c"zmq_ctx_term")?,
            })
        }
    }
}

impl Drop for ZmqApi {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                libc::dlclose(self.handle);
            }
        }
    }
}

struct ZmqState {
    api: ZmqApi,
    ctx: *mut c_void,
    sv: *mut c_void,
    sa: *mut c_void,
    vpath: PathBuf,
    apath: PathBuf,
}

unsafe impl Send for ZmqState {}

fn parse_zmq_reply(n: libc::c_int, buf: &[u8]) -> bool {
    if n <= 0 {
        return false;
    }
    let used = (n as usize).min(buf.len());
    buf[..used].starts_with(b"0")
}

impl ZmqState {
    fn connect_sock(api: &ZmqApi, ctx: *mut c_void, path: &Path) -> Result<*mut c_void> {
        let sock = unsafe { (api.socket)(ctx, 3) }; // ZMQ_REQ
        if sock.is_null() {
            return Err(TuckError::Runtime("zmq_socket failed".into()));
        }
        let rcvto: c_int = 1500;
        let sndto: c_int = 1500;
        let linger: c_int = 0;
        let relaxed: c_int = 1;
        unsafe {
            (api.setsockopt)(sock, 27, (&rcvto as *const c_int).cast(), std::mem::size_of::<c_int>());
            (api.setsockopt)(sock, 28, (&sndto as *const c_int).cast(), std::mem::size_of::<c_int>());
            (api.setsockopt)(sock, 17, (&linger as *const c_int).cast(), std::mem::size_of::<c_int>());
            (api.setsockopt)(sock, 52, (&relaxed as *const c_int).cast(), std::mem::size_of::<c_int>());
            (api.setsockopt)(sock, 53, (&relaxed as *const c_int).cast(), std::mem::size_of::<c_int>());
        }
        let url = CString::new(format!("ipc://{}", path.display()))
            .map_err(|_| TuckError::Validation("Invalid ZMQ IPC path".into()))?;
        if unsafe { (api.connect)(sock, url.as_ptr()) } != 0 {
            unsafe {
                (api.close)(sock);
            }
            return Err(TuckError::Runtime(format!("zmq_connect failed for {}", path.display())));
        }
        Ok(sock)
    }

    fn reconnect_slot(&mut self, is_video: bool) -> bool {
        let (slot, path) = if is_video {
            (&mut self.sv, &self.vpath)
        } else {
            (&mut self.sa, &self.apath)
        };
        if !slot.is_null() {
            unsafe {
                (self.api.close)(*slot);
            }
            *slot = std::ptr::null_mut();
        }
        match Self::connect_sock(&self.api, self.ctx, path) {
            Ok(new_sock) => {
                *slot = new_sock;
                true
            }
            Err(_) => false,
        }
    }

    fn send_slot(&mut self, is_video: bool, command: &str) -> bool {
        let data = command.as_bytes();
        for attempt in 0..2 {
            let sock = if is_video { self.sv } else { self.sa };
            let active_sock = if sock.is_null() {
                if !self.reconnect_slot(is_video) {
                    return false;
                }
                if is_video { self.sv } else { self.sa }
            } else {
                sock
            };
            let sent = unsafe { (self.api.send)(active_sock, data.as_ptr().cast(), data.len(), 0) };
            if sent >= 0 {
                let mut buf = [0u8; 128];
                let n = unsafe { (self.api.recv)(active_sock, buf.as_mut_ptr().cast(), buf.len(), 0) };
                if parse_zmq_reply(n, &buf) {
                    return true;
                }
            }
            if attempt == 0 {
                self.reconnect_slot(is_video);
            }
        }
        false
    }
}

impl Drop for ZmqState {
    fn drop(&mut self) {
        if !self.sv.is_null() {
            unsafe {
                (self.api.close)(self.sv);
            }
        }
        if !self.sa.is_null() {
            unsafe {
                (self.api.close)(self.sa);
            }
        }
        if !self.ctx.is_null() {
            unsafe {
                (self.api.ctx_term)(self.ctx);
            }
        }
    }
}

pub struct ZmqFilterController {
    inner: Mutex<ZmqState>,
}

impl ZmqFilterController {
    pub fn connect(video_sock: &Path, audio_sock: &Path) -> Result<Self> {
        let lib = resolve_libzmq_path();
        Self::connect_with_lib(video_sock, audio_sock, &lib)
    }

    pub fn connect_with_lib(video_sock: &Path, audio_sock: &Path, lib_path: &str) -> Result<Self> {
        let api = ZmqApi::load(lib_path)?;
        let ctx = unsafe { (api.ctx_new)() };
        if ctx.is_null() {
            return Err(TuckError::Runtime("zmq_ctx_new failed".into()));
        }
        let sv = match ZmqState::connect_sock(&api, ctx, video_sock) {
            Ok(s) => s,
            Err(e) => {
                unsafe {
                    (api.ctx_term)(ctx);
                }
                return Err(e);
            }
        };
        let sa = match ZmqState::connect_sock(&api, ctx, audio_sock) {
            Ok(s) => s,
            Err(e) => {
                unsafe {
                    (api.close)(sv);
                    (api.ctx_term)(ctx);
                }
                return Err(e);
            }
        };
        Ok(Self {
            inner: Mutex::new(ZmqState {
                api,
                ctx,
                sv,
                sa,
                vpath: video_sock.to_path_buf(),
                apath: audio_sock.to_path_buf(),
            }),
        })
    }
}

impl SceneController for ZmqFilterController {
    fn set_scene(&self, scene_idx: u8, audio_on: bool) -> bool {
        let Ok(mut st) = self.inner.lock() else {
            return false;
        };
        let v_ok = st.send_slot(true, &format!("streamselect@privacy map {scene_idx}"));
        let a_ok = st.send_slot(false, &format!("volume@amute volume {}", if audio_on { "1" } else { "0" }));
        v_ok && a_ok
    }

    fn set_game_audio(&self, on: bool) -> bool {
        let Ok(mut st) = self.inner.lock() else {
            return false;
        };
        st.send_slot(false, &format!("volume@agame volume {}", if on { "1" } else { "0" }))
    }

    fn set_mic_audio(&self, on: bool) -> bool {
        let Ok(mut st) = self.inner.lock() else {
            return false;
        };
        st.send_slot(false, &format!("volume@amic volume {}", if on { "1" } else { "0" }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_libzmq_returns_validation_error() {
        let res = ZmqFilterController::connect_with_lib(
            Path::new("/tmp/v.sock"),
            Path::new("/tmp/a.sock"),
            "/nonexistent/libzmq.so.5",
        );
        assert!(res.is_err());
    }

    #[test]
    fn parses_truncated_and_error_zmq_replies_safely() {
        assert!(!parse_zmq_reply(-1, &[0; 4]));
        assert!(!parse_zmq_reply(0, &[0; 4]));
        assert!(parse_zmq_reply(512, b"0 Success")); // > buf.len() clamped safely
        assert!(!parse_zmq_reply(8, b"22 EINVAL"));
    }
}
