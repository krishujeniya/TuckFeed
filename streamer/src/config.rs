use regex::Regex;
use serde_json::Value;
use std::fmt;
use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use url::Url;

pub const ALLOWED_INGEST_SUFFIXES: &[&str] = &["live-video.net", "kick.com", "youtube.com"];
pub const ALLOWED_ENCODERS: &[&str] = &["auto", "vaapi", "nvenc", "qsv", "x264"];
pub const ALLOWED_RESOLUTIONS: &[&str] = &["1280x720", "1920x1080"];
pub const ALLOWED_FPS: &[u32] = &[30, 60];
pub const ALLOWED_FIT_MODES: &[&str] = &["contain", "blur", "stretch", "zoom"];
pub const MIN_BITRATE_KBPS: u32 = 1000;
pub const MAX_BITRATE_KBPS: u32 = 8000;

pub const SCENE_LIVE: u8 = 0;
pub const SCENE_COMING_SOON: u8 = 1;
pub const SCENE_INTRO: u8 = 2;
pub const SCENE_OUTRO: u8 = 3;
pub const SCENE_WINDOW: u8 = 4;
pub const SCENE_LIVE_CAM: u8 = 5;

pub const WINDOW_FEED_WIDTH: u32 = 1280;
pub const WINDOW_FEED_HEIGHT: u32 = 720;
pub const WINDOW_FEED_SIZE: &str = "1280x720";
pub const WINDOW_FEED_FPS: u32 = 24;

pub const SNAP_FFMPEG_BIN: &str = "/snap/ffmpeg-2404/current/usr/bin/ffmpeg";
pub const SNAP_FFMPEG_LIB_DIRS: &str =
    "/snap/ffmpeg-2404/current/usr/lib/x86_64-linux-gnu:/snap/mesa-2404/current/usr/lib/x86_64-linux-gnu";
pub const SNAP_LIBVA_DRIVERS_DIR: &str = "/snap/mesa-2404/current/usr/lib/x86_64-linux-gnu/dri";
pub const SNAP_LIBZMQ_PATH: &str = "/snap/ffmpeg-2404/current/usr/lib/x86_64-linux-gnu/libzmq.so.5";
pub const DEFAULT_CA_FILE: &str = "/etc/ssl/certs/ca-certificates.crt";
pub const DEFAULT_ADB_BIN: &str = "/usr/bin/adb";
pub const DEFAULT_VAAPI_DEVICE: &str = "/dev/dri/renderD128";
pub const DEFAULT_CAM_DEVICE: &str = "/dev/video0";
pub const DEFAULT_SEGMENT_SEC: u32 = 20;

pub const IGNORED_STACK_TYPES: &[&str] = &["_NET_WM_WINDOW_TYPE_DESKTOP", "_NET_WM_WINDOW_TYPE_DOCK"];
pub const ISOLATED_IGNORED_TYPES: &[&str] = &[
    "_NET_WM_WINDOW_TYPE_DESKTOP",
    "_NET_WM_WINDOW_TYPE_DOCK",
    "_NET_WM_WINDOW_TYPE_NOTIFICATION",
    "_NET_WM_WINDOW_TYPE_TOOLTIP",
];

#[derive(Debug, Clone)]
pub enum TuckError {
    Validation(String),
    Runtime(String),
}

impl fmt::Display for TuckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation(msg) | Self::Runtime(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for TuckError {}

pub type Result<T> = std::result::Result<T, TuckError>;

#[derive(Debug, Clone)]
pub struct StreamTarget {
    pub name: String,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub app_path: String,
    pub stream_key: String,
}

impl StreamTarget {
    pub fn full_url(&self) -> String {
        format!("{}://{}:{}{}/{}", self.scheme, self.host, self.port, self.app_path, self.stream_key)
    }

    pub fn redacted_url(&self) -> String {
        format!("{}://{}:{}{}/[REDACTED]", self.scheme, self.host, self.port, self.app_path)
    }
}

#[derive(Debug, Clone)]
pub struct StreamOptions {
    pub config_path: PathBuf,
    pub mode: String,
    pub resolution: String,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub enable_mic: bool,
    pub enable_cam: bool,
    pub cam_device: PathBuf,
    pub cam_pos: String,
    pub v4l2_device: Option<PathBuf>,
    pub vaapi_device: PathBuf,
    pub ca_file: PathBuf,
    pub display: String,
    pub fullscreen: bool,
    pub no_scrcpy: bool,
    pub no_preview: bool,
    pub adb_serial: Option<String>,
    pub audio_monitor: Option<String>,
    pub audio_mic: Option<String>,
    pub allow_hosts: Vec<String>,
    pub allow_insecure_rtmp: bool,
    pub encoder: String,
    pub brand_title: Option<String>,
    pub brand_socials: Vec<String>,
    pub skip_countdown: bool,
    pub privacy_shield: bool,
    pub hide_on_switch: bool,
    pub coming_soon_path: PathBuf,
    pub keep_audio_on_brb: bool,
    pub window_title: String,
    pub fit_mode: String,
    pub use_banners: bool,
    pub ad_dir: PathBuf,
    pub banner_bot_path: PathBuf,
    pub intro_path: PathBuf,
    pub outro_path: PathBuf,
    pub intro_sec: f64,
    pub outro_sec: f64,
    pub record_session: bool,
    pub auto_clip: bool,
    pub clip_dir: Option<PathBuf>,
    pub segment_sec: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectableWindow {
    pub window_id: u32,
    pub label: String,
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone, Default)]
pub struct X11WindowSnapshot {
    pub active_window: u32,
    pub active_title: String,
    pub active_pid: Option<u32>,
    pub active_viewable: bool,
    pub active_width: u16,
    pub active_height: u16,
    pub screen_width: u16,
    pub screen_height: u16,
    pub windows_above_active: Vec<Vec<String>>,
    pub override_popups_above_frame: usize,
    pub active_is_terminal: bool,
    pub terminal_windows: Vec<u32>,
    pub selected_viewable: bool,
    pub selected_covered_by_terminal: bool,
    pub terminal_above_active: bool,
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

pub fn runtime_temp_base() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

pub fn config_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("tuckfeed");
    }
    home_dir().join(".config").join("tuckfeed")
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn resolve_ffmpeg_bin() -> PathBuf {
    if let Some(env_bin) = std::env::var_os("TUCKFEED_FFMPEG")
        && !env_bin.is_empty()
    {
        return PathBuf::from(env_bin);
    }
    if let Some(p) = find_in_path("ffmpeg") {
        return p;
    }
    for cand in ["/usr/bin/ffmpeg", "/usr/local/bin/ffmpeg", SNAP_FFMPEG_BIN] {
        let p = PathBuf::from(cand);
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("ffmpeg")
}

pub fn resolve_libzmq_path() -> String {
    if let Ok(env_lib) = std::env::var("TUCKFEED_LIBZMQ")
        && !env_lib.trim().is_empty()
    {
        return env_lib;
    }
    for cand in [
        "/usr/lib/x86_64-linux-gnu/libzmq.so.5",
        "/usr/lib/aarch64-linux-gnu/libzmq.so.5",
        "/usr/lib64/libzmq.so.5",
        "/usr/lib/libzmq.so.5",
        SNAP_LIBZMQ_PATH,
    ] {
        if Path::new(cand).exists() {
            return cand.to_string();
        }
    }
    "libzmq.so.5".to_string()
}

pub fn resolve_adb_bin() -> PathBuf {
    if let Some(env_bin) = std::env::var_os("TUCKFEED_ADB")
        && !env_bin.is_empty()
    {
        return PathBuf::from(env_bin);
    }
    find_in_path("adb").unwrap_or_else(|| PathBuf::from(DEFAULT_ADB_BIN))
}

pub fn resolve_kick_clipper_from_candidates(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| p.is_file()).cloned()
}

pub fn resolve_kick_clipper_bin() -> Option<PathBuf> {
    if let Some(env_bin) = std::env::var_os("TUCKFEED_CLIPPER")
        && !env_bin.is_empty()
    {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(p) = find_in_path("kick-clipper") {
        return Some(p);
    }
    resolve_kick_clipper_from_candidates(&[
        home_dir().join(".local").join("bin").join("kick-clipper"),
        project_root().join("..").join("clipper").join(".venv").join("bin").join("kick-clipper"),
    ])
}

pub fn project_root() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1) {
            if ancestor.join("assets").join("brand").exists() || ancestor.join("Cargo.toml").exists() {
                return ancestor.to_path_buf();
            }
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub fn generated_assets_dir() -> PathBuf {
    project_root().join("assets").join("generated")
}

pub fn default_ad_dir() -> PathBuf {
    let user_brand = config_dir().join("brand");
    if user_brand.is_dir() {
        return user_brand;
    }
    project_root().join("assets").join("brand")
}

pub fn default_clip_sessions_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("tuckfeed").join("sessions");
    }
    home_dir().join(".local").join("share").join("tuckfeed").join("sessions")
}

pub fn scene_label(scene: u8) -> &'static str {
    match scene {
        SCENE_LIVE => "live",
        SCENE_COMING_SOON => "coming_soon",
        SCENE_INTRO => "intro",
        SCENE_OUTRO => "outro",
        SCENE_WINDOW => "window",
        SCENE_LIVE_CAM => "live_cam",
        _ => "unknown",
    }
}

pub fn format_utc_iso_and_stamp(now: std::time::SystemTime) -> (String, String, u128) {
    let dur = now.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Civil-from-days algorithm (UTC Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if month <= 2 { 1 } else { 0 };

    let iso = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z");
    let stamp = format!("{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}");
    (iso, stamp, dur.as_millis())
}

pub fn validate_tee_safe_path(path: &Path) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.contains([':', '|', '[', ']', '\'', '"', '\\', '\n', '\r']) {
        return Err(TuckError::Validation(format!(
            "Unsafe characters in session path for FFmpeg tee: {raw}"
        )));
    }
    Ok(())
}

pub fn create_private_dir(dir: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir)
        && meta.file_type().is_symlink()
    {
        return Err(TuckError::Validation(format!(
            "Refusing symlink directory: {}",
            dir.display()
        )));
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| TuckError::Runtime(format!("Failed creating dir {}: {e}", dir.display())))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| TuckError::Runtime(format!("Failed chmod 700 on {}: {e}", dir.display())))?;
    verify_private_path(dir, true)?;
    Ok(())
}

pub fn prepare_session_dir(base: &Path, now: std::time::SystemTime, pid: u32) -> Result<PathBuf> {
    validate_tee_safe_path(base)?;
    create_private_dir(base)?;
    let (_, stamp, _) = format_utc_iso_and_stamp(now);
    let sess = base.join(format!("session_{stamp}_{pid}"));
    validate_tee_safe_path(&sess)?;
    create_private_dir(&sess)?;
    Ok(sess)
}

pub fn default_scrcpy_bin() -> PathBuf {
    if let Some(env_bin) = std::env::var_os("TUCKFEED_SCRCPY")
        && !env_bin.is_empty()
    {
        return PathBuf::from(env_bin);
    }
    if let Some(p) = find_in_path("scrcpy") {
        return p;
    }
    home_dir().join(".local").join("bin").join("scrcpy")
}

pub fn resolve_default_config_path() -> PathBuf {
    let local = project_root().join("config").join("local").join("service.json");
    if local.exists() {
        return local;
    }
    config_dir().join("service.json")
}

pub fn stream_key_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9._-]{8,256}$").expect("valid stream key regex"))
}

pub fn pulse_source_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_.:-]{1,128}$").expect("valid pulse regex"))
}

pub fn adb_serial_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9._:-]{1,64}$").expect("valid adb regex"))
}

pub fn dev_video_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/dev/video[0-9]{1,3}$").expect("valid video dev regex"))
}

pub fn dev_dri_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/dev/dri/renderD[0-9]{1,4}$").expect("valid dri regex"))
}

pub fn display_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^:[0-9]{1,2}(\.[0-9]{1,2})?$").expect("valid display regex"))
}

pub fn redact_secrets(text: &str, extra_secrets: &[&str]) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#"(?i)(rtmps?://[^/\s]+/[^/\s]+/)([^\s'"]+)"#).expect("valid redact regex")
    });
    let mut cleaned = re.replace_all(text, "${1}[REDACTED]").into_owned();
    for secret in extra_secrets {
        if !secret.is_empty() {
            cleaned = cleaned.replace(secret, "[REDACTED]");
        }
    }
    cleaned
}

pub fn verify_private_path(path: &Path, is_dir: bool) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| TuckError::Validation(format!("Cannot stat {}: {e}", path.display())))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(TuckError::Validation(format!(
            "Refusing symlink path for security: {}",
            path.display()
        )));
    }
    if is_dir && !ft.is_dir() {
        return Err(TuckError::Validation(format!("Expected directory at {}", path.display())));
    }
    if !is_dir && !ft.is_file() {
        return Err(TuckError::Validation(format!("Expected regular file at {}", path.display())));
    }
    let uid = unsafe { libc::geteuid() };
    if meta.uid() != uid {
        return Err(TuckError::Validation(format!(
            "Unsafe owner on {} (expected uid {uid}, got {})",
            path.display(),
            meta.uid()
        )));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        let perm = if is_dir { "700" } else { "600" };
        return Err(TuckError::Validation(format!(
            "Insecure permissions {mode:#o} on {}; run: chmod {perm} '{}'",
            path.display(),
            path.display()
        )));
    }
    fs::canonicalize(path)
        .map_err(|e| TuckError::Validation(format!("Cannot resolve {}: {e}", path.display())))
}

pub fn verify_safe_regular_file(path: &Path, label: &str) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| TuckError::Validation(format!("Cannot stat {label} {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(TuckError::Validation(format!(
            "{label} must be a regular non-symlink file: {}",
            path.display()
        )));
    }
    fs::canonicalize(path)
        .map_err(|e| TuckError::Validation(format!("Cannot resolve {label} {}: {e}", path.display())))
}

pub fn host_allowed(host: &str, extra_hosts: &[String]) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    for suffix in ALLOWED_INGEST_SUFFIXES {
        if lower == *suffix || lower.ends_with(&format!(".{suffix}")) {
            return true;
        }
    }
    extra_hosts
        .iter()
        .any(|h| h.trim_end_matches('.').to_ascii_lowercase() == lower)
}

fn parse_target_object(
    obj: &Value,
    default_name: &str,
    allow_hosts: &[String],
    allow_insecure_rtmp: bool,
) -> Result<StreamTarget> {
    let server = obj
        .get("server")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .ok_or_else(|| TuckError::Validation("Config target must contain string 'server' field".into()))?;
    let key = obj
        .get("key")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .ok_or_else(|| TuckError::Validation("Config target must contain string 'key' field".into()))?;

    if !stream_key_regex().is_match(key) {
        return Err(TuckError::Validation("Stream key failed format validation".into()));
    }

    let parsed = Url::parse(server)
        .map_err(|e| TuckError::Validation(format!("Malformed server URL: {e}")))?;
    let scheme_lower = parsed.scheme().to_ascii_lowercase();
    if scheme_lower == "rtmp" {
        if !allow_insecure_rtmp {
            return Err(TuckError::Validation(
                "Plain 'rtmp://' is disabled by default; use 'rtmps://' or pass --allow-insecure-rtmp".into(),
            ));
        }
    } else if scheme_lower != "rtmps" {
        return Err(TuckError::Validation(format!(
            "Unsupported scheme '{}'; only 'rtmps' (or 'rtmp' with --allow-insecure-rtmp) is allowed",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(TuckError::Validation(
            "Server URL must not contain credentials, query strings, or fragments".into(),
        ));
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| TuckError::Validation("Missing ingest hostname".into()))?;
    if !host_allowed(host, allow_hosts) {
        return Err(TuckError::Validation(format!(
            "Untrusted ingest host '{host}' (built-in: Kick & YouTube; pass --allow-host to override)"
        )));
    }

    let default_port = if scheme_lower == "rtmp" { 1935 } else { 443 };
    let port = parsed.port().unwrap_or(default_port);
    let trimmed_path = parsed.path().trim_end_matches('/');
    let app_path = if trimmed_path.is_empty() {
        "/app".to_string()
    } else if trimmed_path.starts_with('/') {
        trimmed_path.to_string()
    } else {
        format!("/{trimmed_path}")
    };
    if app_path.contains([':', '|', '[', ']', '\'', '"', '\\', '\n', '\r']) {
        return Err(TuckError::Validation(
            "Server URL path contains disallowed tee/filter characters".into(),
        ));
    }

    let name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let lower = host.to_ascii_lowercase();
            if lower.contains("youtube.com") {
                "YouTube".to_string()
            } else if lower.contains("kick.com") || lower.contains("live-video.net") {
                "Kick".to_string()
            } else {
                default_name.to_string()
            }
        });

    Ok(StreamTarget {
        name,
        scheme: scheme_lower,
        host: host.to_string(),
        port,
        app_path,
        stream_key: key.to_string(),
    })
}

pub fn load_stream_targets(
    config_path: &Path,
    allow_hosts: &[String],
    allow_insecure_rtmp: bool,
) -> Result<Vec<StreamTarget>> {
    let parent = match config_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    verify_private_path(parent, true)?;
    let safe_file = verify_private_path(config_path, false)?;

    let raw_text = fs::read_to_string(&safe_file)
        .map_err(|e| TuckError::Validation(format!("Failed to read config {}: {e}", safe_file.display())))?;
    let root: Value = serde_json::from_str(&raw_text)
        .map_err(|e| TuckError::Validation(format!("Failed to parse config JSON {}: {e}", safe_file.display())))?;

    if let Some(arr) = root.get("targets").and_then(|v| v.as_array()) {
        if arr.is_empty() {
            return Err(TuckError::Validation("Config 'targets' array must not be empty".into()));
        }
        let mut out = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let obj = item.get("settings").filter(|v| v.is_object()).unwrap_or(item);
            out.push(parse_target_object(
                obj,
                &format!("Target {}", idx + 1),
                allow_hosts,
                allow_insecure_rtmp,
            )?);
        }
        return Ok(out);
    }

    let settings = root.get("settings").filter(|v| v.is_object()).unwrap_or(&root);
    Ok(vec![parse_target_object(
        settings,
        "Primary",
        allow_hosts,
        allow_insecure_rtmp,
    )?])
}

pub fn load_stream_target(config_path: &Path, allow_hosts: &[String]) -> Result<StreamTarget> {
    let mut targets = load_stream_targets(config_path, allow_hosts, false)?;
    Ok(targets.remove(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("tuckfeed_cfg_{tag}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn write_cfg(dir: &Path, payload: &str) -> PathBuf {
        let cfg = dir.join("service.json");
        fs::write(&cfg, payload).unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
        cfg
    }

    #[test]
    fn loads_valid_stream_target_and_redacts() {
        let td = temp_dir("valid");
        let cfg = write_cfg(
            &td,
            r#"{"settings":{"server":"rtmps://fa723fc1b171.global-contribute.live-video.net/","key":"sk_us_test_12345678"}}"#,
        );
        let t = load_stream_target(&cfg, &[]).unwrap();
        assert_eq!(t.scheme, "rtmps");
        assert_eq!(t.app_path, "/app");
        assert_eq!(t.redacted_url(), "rtmps://fa723fc1b171.global-contribute.live-video.net:443/app/[REDACTED]");
        assert!(!t.redacted_url().contains("sk_us_test_12345678"));
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn rejects_insecure_perms_symlinks_and_bad_urls() {
        let td = temp_dir("sec");
        let cfg = write_cfg(&td, r#"{"settings":{"server":"rtmps://live.kick.com/app","key":"sk_1234567890"}}"#);
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_stream_target(&cfg, &[]).is_err());

        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
        let link = td.join("sym.json");
        std::os::unix::fs::symlink(&cfg, &link).unwrap();
        assert!(load_stream_target(&link, &[]).is_err());

        let bad_scheme = write_cfg(&td, r#"{"settings":{"server":"rtmp://live.kick.com/app","key":"sk_1234567890"}}"#);
        assert!(load_stream_target(&bad_scheme, &[]).is_err());

        let evil = write_cfg(&td, r#"{"settings":{"server":"rtmps://evil.example.com/app","key":"sk_1234567890"}}"#);
        assert!(load_stream_target(&evil, &[]).is_err());
        assert!(load_stream_target(&evil, &["evil.example.com".to_string()]).is_ok());

        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn redacts_stream_keys() {
        let msg = "Failed opening rtmps://ingest.live-video.net:443/app/sk_secret_999 and rtmp://a.rtmp.youtube.com/live2/yt_secret_888 key=sk_secret_999";
        let out = redact_secrets(msg, &["sk_secret_999", "yt_secret_888"]);
        assert!(!out.contains("sk_secret_999"));
        assert!(!out.contains("yt_secret_888"));
        assert!(out.contains("[REDACTED]"));
    }

    #[test]
    fn allows_kick_and_youtube_only_by_default() {
        assert!(host_allowed("live.kick.com", &[]));
        assert!(host_allowed("a.rtmps.youtube.com", &[]));
        assert!(!host_allowed("live.twitch.tv", &[]));
    }

    #[test]
    fn prepares_private_session_dir_and_rejects_unsafe_paths() {
        let td = temp_dir("sess");
        let sess = prepare_session_dir(&td, UNIX_EPOCH, 42).unwrap();
        assert!(sess.ends_with("session_19700101_000000_42"));
        assert_eq!(fs::metadata(&sess).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(prepare_session_dir(&td.join("bad:dir"), UNIX_EPOCH, 1).is_err());
        assert!(prepare_session_dir(&td.join("bad\\dir"), UNIX_EPOCH, 1).is_err());

        let sym = td.join("sym_clips");
        std::os::unix::fs::symlink(&td, &sym).unwrap();
        assert!(prepare_session_dir(&sym, UNIX_EPOCH, 1).is_err());
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn resolves_kick_clipper_binary_when_present() {
        let td = temp_dir("clipbin");
        let fake_bin = td.join("kick-clipper");
        fs::write(&fake_bin, "#!/bin/sh\nexit 0\n").unwrap();
        assert_eq!(
            resolve_kick_clipper_from_candidates(&[td.join("missing"), fake_bin.clone()]),
            Some(fake_bin)
        );
        assert_eq!(
            resolve_kick_clipper_from_candidates(&[td.join("missing")]),
            None
        );
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn rejects_disallowed_url_paths_userinfo_queries_and_empty_targets() {
        let td = temp_dir("cfg_edges");
        fs::create_dir_all(&td).unwrap();
        fs::set_permissions(&td, fs::Permissions::from_mode(0o700)).unwrap();

        let bad_cases = [
            serde_json::json!({"targets": []}),
            serde_json::json!({"settings": {"server": "rtmps://user:pw@live.kick.com/app", "key": "sk_valid_12345"}}),
            serde_json::json!({"settings": {"server": "rtmps://live.kick.com/app?x=1", "key": "sk_valid_12345"}}),
            serde_json::json!({"settings": {"server": "rtmps://live.kick.com/app|[f=flv]/tmp/p", "key": "sk_valid_12345"}}),
        ];
        for (i, payload) in bad_cases.iter().enumerate() {
            let p = td.join(format!("svc_{i}.json"));
            fs::write(&p, payload.to_string()).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(load_stream_targets(&p, &[], false).is_err(), "case {i} must fail");
        }
        let _ = fs::remove_dir_all(&td);
    }
}
