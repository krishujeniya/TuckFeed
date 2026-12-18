use crate::config::{
    ALLOWED_ENCODERS, ALLOWED_FIT_MODES, ALLOWED_FPS, ALLOWED_RESOLUTIONS, MAX_BITRATE_KBPS,
    MIN_BITRATE_KBPS, Result, SNAP_FFMPEG_LIB_DIRS, SNAP_LIBVA_DRIVERS_DIR, StreamOptions,
    StreamTarget, TuckError, WINDOW_FEED_SIZE, adb_serial_regex, create_private_dir,
    default_scrcpy_bin, dev_dri_regex, dev_video_regex, display_regex, home_dir,
    pulse_source_regex, resolve_adb_bin, resolve_ffmpeg_bin, resolve_libzmq_path,
    validate_tee_safe_path,
};
use crate::slates::{
    CamBarSlot, SlateKind, banner_bar_height, ensure_banner_image, ensure_banner_with_cam,
    ensure_slate_image, load_brand_config, parse_resolution,
};
use regex::Regex;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::ffi::CString;
use std::fs::File;
use std::io::BufReader;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::Duration;

fn validate_char_device(path: &Path, pat: &Regex, label: &str) -> Result<()> {
    let raw = path.to_string_lossy();
    if !pat.is_match(&raw) {
        return Err(TuckError::Validation(format!(
            "Invalid {label} path: {raw}"
        )));
    }
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| TuckError::Validation(format!("Missing {label} {raw}: {e}")))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_char_device() {
        return Err(TuckError::Validation(format!(
            "{raw} is not a character device"
        )));
    }
    Ok(())
}

fn validate_pulse_name(name: &str, label: &str) -> Result<()> {
    if !pulse_source_regex().is_match(name) {
        return Err(TuckError::Validation(format!(
            "Invalid {label} name: {name}"
        )));
    }
    Ok(())
}

pub fn build_ffmpeg_env_for(ffmpeg_bin: &Path) -> Vec<(String, String)> {
    if ffmpeg_bin.to_string_lossy().starts_with("/snap/") {
        let existing_ld = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
        let ld_val = if existing_ld.is_empty() {
            SNAP_FFMPEG_LIB_DIRS.to_string()
        } else {
            format!("{SNAP_FFMPEG_LIB_DIRS}:{existing_ld}")
        };
        vec![
            ("LD_LIBRARY_PATH".to_string(), ld_val),
            (
                "LIBVA_DRIVERS_PATH".to_string(),
                SNAP_LIBVA_DRIVERS_DIR.to_string(),
            ),
        ]
    } else {
        Vec::new()
    }
}

pub fn build_ffmpeg_env() -> Vec<(String, String)> {
    build_ffmpeg_env_for(&resolve_ffmpeg_bin())
}

pub fn resolve_encoder(ffmpeg_bin: &Path, requested: &str, vaapi_device: &Path) -> Result<String> {
    if !ALLOWED_ENCODERS.contains(&requested) {
        return Err(TuckError::Validation(format!(
            "Unsupported --encoder: {requested}"
        )));
    }
    match requested {
        "vaapi" => return Ok("h264_vaapi".into()),
        "nvenc" => return Ok("h264_nvenc".into()),
        "qsv" => return Ok("h264_qsv".into()),
        "x264" => return Ok("libx264".into()),
        _ => {}
    }

    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(["-hide_banner", "-encoders"]);
    for (k, v) in build_ffmpeg_env_for(ffmpeg_bin) {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .map_err(|e| TuckError::Validation(format!("Failed to probe FFmpeg encoders: {e}")))?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if text.contains("h264_vaapi") && vaapi_device.exists() {
        return Ok("h264_vaapi".into());
    }
    if text.contains("h264_nvenc") {
        return Ok("h264_nvenc".into());
    }
    if text.contains("h264_qsv") && vaapi_device.exists() {
        return Ok("h264_qsv".into());
    }
    if text.contains("libx264") {
        return Ok("libx264".into());
    }
    Err(TuckError::Validation(
        "No supported H.264 encoder found in FFmpeg (h264_vaapi, h264_nvenc, h264_qsv, libx264)"
            .into(),
    ))
}

pub fn list_pulse_sources(ffmpeg_bin: &Path) -> Result<Vec<String>> {
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(["-hide_banner", "-sources", "pulse"]);
    for (k, v) in build_ffmpeg_env_for(ffmpeg_bin) {
        cmd.env(k, v);
    }
    let out = cmd.output().map_err(|e| {
        TuckError::Validation(format!("Failed to query Pulse sources via FFmpeg: {e}"))
    })?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut sources = Vec::new();
    for line in combined.lines() {
        let trimmed = line.trim().trim_start_matches('*').trim();
        if trimmed.is_empty() || trimmed.starts_with("Auto-detected") {
            continue;
        }
        if let Some(tok) = trimmed.split_whitespace().next()
            && pulse_source_regex().is_match(tok)
            && (tok.contains('.') || tok == "default")
        {
            sources.push(tok.to_string());
        }
    }
    Ok(sources)
}

pub fn detect_default_sink_monitor(sources: &[String]) -> Result<String> {
    if let Ok(out) = Command::new("wpctl")
        .args(["inspect", "@DEFAULT_AUDIO_SINK@"])
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if line.contains("node.name")
                && line.contains('=')
                && let Some((_, rhs)) = line.split_once('=')
            {
                let node = rhs.trim().trim_matches('"');
                let candidate = format!("{node}.monitor");
                if sources.contains(&candidate) && pulse_source_regex().is_match(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }
    sources
        .iter()
        .find(|s| s.ends_with(".monitor"))
        .cloned()
        .ok_or_else(|| TuckError::Validation("No PipeWire/Pulse monitor source found".into()))
}

pub fn detect_non_bt_mic(sources: &[String]) -> Result<String> {
    if let Some(alsa) = sources
        .iter()
        .find(|s| s.starts_with("alsa_input.") && !s.ends_with(".monitor"))
    {
        return Ok(alsa.clone());
    }
    sources
        .iter()
        .find(|s| !s.starts_with("bluez_input.") && !s.ends_with(".monitor"))
        .cloned()
        .ok_or_else(|| {
            TuckError::Validation(
                "No non-Bluetooth microphone found (pass --mic-source explicitly)".into(),
            )
        })
}

pub fn resolve_stream_resolution(
    requested: &str,
    mode: &str,
    screen_w: u32,
    screen_h: u32,
) -> Result<String> {
    if requested != "auto" {
        if !ALLOWED_RESOLUTIONS.contains(&requested) {
            return Err(TuckError::Validation(format!(
                "Unsupported resolution: {requested}"
            )));
        }
        if mode == "screen" {
            let (rw, rh) = parse_resolution(requested)?;
            if rw > screen_w || rh > screen_h {
                return Err(TuckError::Validation(format!(
                    "Requested {requested} exceeds current X11 screen {screen_w}x{screen_h}; use --resolution auto or --mode pipe"
                )));
            }
        }
        return Ok(requested.to_string());
    }
    if mode == "screen" {
        let w = screen_w.min(1920);
        let h = screen_h.min(1080);
        return Ok(format!("{}x{}", w - (w % 2), h - (h % 2)));
    }
    if screen_w >= 1920 && screen_h >= 1080 {
        Ok("1920x1080".into())
    } else {
        Ok("1280x720".into())
    }
}

pub fn default_bitrate_kbps(resolution: &str, fps: u32) -> u32 {
    let w = resolution
        .split_once('x')
        .and_then(|(w, _)| w.parse::<u32>().ok())
        .unwrap_or(1280);
    if w >= 1920 {
        if fps >= 60 { 5000 } else { 4500 }
    } else if fps >= 60 {
        4000
    } else {
        3500
    }
}

pub fn banner_bar_cam_active(opts: &StreamOptions) -> bool {
    (opts.mode == "pipe" || opts.mode == "v4l2")
        && opts.fit_mode == "contain"
        && opts.use_banners
        && opts.enable_cam
        && opts.cam_pos == "bar"
}

pub fn banner_bar_cam_layout_enabled(opts: &StreamOptions) -> bool {
    (opts.mode == "pipe" || opts.mode == "v4l2")
        && opts.fit_mode == "contain"
        && opts.use_banners
        && opts.cam_pos == "bar"
}

pub fn cam_overlay_expr(opts: &StreamOptions, height: u32) -> String {
    let margin_x = 16;
    let bar_offset = if (opts.mode == "pipe" || opts.mode == "v4l2")
        && opts.fit_mode == "contain"
        && opts.use_banners
    {
        banner_bar_height(height)
    } else {
        0
    };
    let top_margin = 16;
    let bot_margin = bar_offset + 16;
    match opts.cam_pos.as_str() {
        "bl" => format!("{margin_x}:H-h-{bot_margin}"),
        "tr" => format!("W-w-{margin_x}:{top_margin}"),
        "tl" => format!("{margin_x}:{top_margin}"),
        _ => format!("W-w-{margin_x}:H-h-{bot_margin}"),
    }
}

pub fn build_scrcpy_command(opts: &StreamOptions, pipe_path: Option<&Path>) -> Result<Vec<String>> {
    let (width, _) = parse_resolution(&opts.resolution)?;
    let frame_interval_us = (1_000_000 / opts.fps).max(16_666);
    let mut cmd = vec![
        default_scrcpy_bin().to_string_lossy().into_owned(),
        "--video-codec=h264".into(),
        format!("--max-fps={}", opts.fps),
        "--video-bit-rate=8M".into(),
        format!(
            "--video-codec-options=i-frame-interval=2,repeat-previous-frame-after={frame_interval_us}"
        ),
        "--audio-source=playback".into(),
        "--audio-dup".into(),
        "--audio-codec=aac".into(),
        "--stay-awake".into(),
        "--no-mipmaps".into(),
        format!("--window-title={}", opts.window_title),
    ];
    let cap = if opts.mode == "pipe" && !opts.no_preview {
        width.min(1600)
    } else {
        width
    };
    cmd.push(format!("--max-size={cap}"));

    if let Some(serial) = &opts.adb_serial {
        if !adb_serial_regex().is_match(serial) {
            return Err(TuckError::Validation(format!(
                "Invalid ADB serial: {serial}"
            )));
        }
        cmd.push(format!("--serial={serial}"));
    }

    match opts.mode.as_str() {
        "pipe" => {
            let p = pipe_path.ok_or_else(|| {
                TuckError::Validation("pipe_path required when --mode=pipe".into())
            })?;
            cmd.push("--record-format=mkv".into());
            cmd.push(format!("--record={}", p.display()));
            if opts.no_preview {
                cmd.push("--no-playback".into());
            } else if opts.fullscreen {
                cmd.push("--fullscreen".into());
            }
        }
        "v4l2" => {
            let dev = opts.v4l2_device.as_ref().ok_or_else(|| {
                TuckError::Validation("--v4l2-device required with --mode=v4l2".into())
            })?;
            cmd.push(format!("--v4l2-sink={}", dev.display()));
            if opts.no_preview {
                cmd.push("--no-video-playback".into());
            } else if opts.fullscreen {
                cmd.push("--fullscreen".into());
            }
        }
        _ => {
            if opts.fullscreen || opts.privacy_shield {
                cmd.push("--fullscreen".into());
            }
        }
    }
    Ok(cmd)
}

pub struct FfmpegBuildInput<'a> {
    pub monitor_source: Option<&'a str>,
    pub mic_source: Option<&'a str>,
    pub pipe_path: Option<&'a Path>,
    pub mobile_v_pipe: Option<&'a Path>,
    pub mobile_a_pipe: Option<&'a Path>,
    pub mobile_v_size: Option<&'a str>,
    pub video_sock: Option<&'a Path>,
    pub audio_sock: Option<&'a Path>,
    pub win_pipe: Option<&'a Path>,
    pub cam_pipe: Option<&'a Path>,
    pub session_dir: Option<&'a Path>,
    pub banner_bot_cam_path: Option<&'a Path>,
    pub cam_slot: Option<CamBarSlot>,
    pub cam_frame_path: Option<&'a Path>,
    pub cam_capture_size: Option<&'a str>,
    pub ffmpeg_bin: &'a Path,
    pub encoder: &'a str,
    pub loglevel: &'a str,
}

pub fn mobile_feed_dimensions(opts: &StreamOptions) -> Result<(u32, u32)> {
    let (rw, rh) = parse_resolution(&opts.resolution)?;
    if opts.fit_mode == "contain" && opts.use_banners {
        Ok((rw, rh - banner_bar_height(rh)))
    } else {
        Ok((rw, rh))
    }
}

fn build_fit_chain(
    src_pad: &str,
    tag: &str,
    opts: &StreamOptions,
    size: (u32, u32),
    banner_idx: Option<usize>,
    fg_fmt: &str,
    pre_fitted_raw: bool,
) -> String {
    let (rw, rh) = size;
    let fps = opts.fps;
    if pre_fitted_raw {
        if opts.fit_mode == "contain"
            && let Some(bi) = banner_idx
        {
            return format!(
                "[{src_pad}]fps={fps},format={fg_fmt}[_fg_{tag}];\
                 [{bi}:v]format={fg_fmt},loop=loop=-1:size=1:start=0,fps={fps}[_bot_{tag}];\
                 [_fg_{tag}][_bot_{tag}]vstack=inputs=2:shortest=1"
            );
        }
        return format!("[{src_pad}]fps={fps},setsar=1");
    }
    match opts.fit_mode.as_str() {
        "zoom" => format!(
            "[{src_pad}]fps={fps},scale={rw}:{rh}:force_original_aspect_ratio=increase,crop={rw}:{rh},setsar=1"
        ),
        "stretch" => format!("[{src_pad}]fps={fps},scale={rw}:{rh},setsar=1"),
        "contain" => {
            if let Some(bi) = banner_idx {
                let bar_h = banner_bar_height(rh);
                let game_h = rh - bar_h;
                format!(
                    "[{src_pad}]fps={fps},scale={rw}:{game_h}:force_original_aspect_ratio=decrease,\
                     pad={rw}:{game_h}:(ow-iw)/2:0:color=#000000,setsar=1,format={fg_fmt}[_fg_{tag}];\
                     [{bi}:v]format={fg_fmt},loop=loop=-1:size=1:start=0,fps={fps}[_bot_{tag}];\
                     [_fg_{tag}][_bot_{tag}]vstack=inputs=2:shortest=1"
                )
            } else {
                format!(
                    "[{src_pad}]fps={fps},scale={rw}:{rh}:force_original_aspect_ratio=decrease,\
                     pad={rw}:{rh}:(ow-iw)/2:(oh-ih)/2,setsar=1"
                )
            }
        }
        _ => {
            let bw = (rw / 4).saturating_sub((rw / 4) % 2).max(320);
            let bh = (rh / 4).saturating_sub((rh / 4) % 2).max(180);
            format!(
                "[{src_pad}]fps={fps},split[_bg0_{tag}][_fg0_{tag}];\
                 [_bg0_{tag}]scale={bw}:{bh}:force_original_aspect_ratio=increase,crop={bw}:{bh},\
                 boxblur=10:2,scale={rw}:{rh},setsar=1[_bg_{tag}];\
                 [_fg0_{tag}]scale={rw}:{rh}:force_original_aspect_ratio=decrease,setsar=1[_fg_{tag}];\
                 [_bg_{tag}][_fg_{tag}]overlay=(W-w)/2:(H-h)/2"
            )
        }
    }
}

pub fn build_ffmpeg_command(
    opts: &StreamOptions,
    targets: &[StreamTarget],
    inp: &FfmpegBuildInput<'_>,
) -> Result<Vec<String>> {
    if targets.is_empty() {
        return Err(TuckError::Validation(
            "At least one stream target is required".into(),
        ));
    }
    let monitor_source = inp.monitor_source;
    let mic_source = inp.mic_source;
    let pipe_path = inp.pipe_path;
    let video_sock = inp.video_sock;
    let audio_sock = inp.audio_sock;
    let win_pipe = inp.win_pipe;
    let ffmpeg_bin = inp.ffmpeg_bin;
    let loglevel = inp.loglevel;
    let (rw, rh) = parse_resolution(&opts.resolution)?;
    if !(640..=1920).contains(&rw) || !(360..=1080).contains(&rh) {
        return Err(TuckError::Validation(format!(
            "Resolution out of Kick bounds (640x360..1920x1080): {}",
            opts.resolution
        )));
    }
    if !ALLOWED_FPS.contains(&opts.fps) {
        return Err(TuckError::Validation(format!(
            "Unsupported FPS: {}",
            opts.fps
        )));
    }
    if !(MIN_BITRATE_KBPS..=MAX_BITRATE_KBPS).contains(&opts.bitrate_kbps) {
        return Err(TuckError::Validation(format!(
            "Bitrate must be between {MIN_BITRATE_KBPS} and {MAX_BITRATE_KBPS} kbps"
        )));
    }
    if !matches!(opts.cam_pos.as_str(), "bar" | "br" | "bl" | "tr" | "tl") {
        return Err(TuckError::Validation(format!(
            "Invalid cam position: {}",
            opts.cam_pos
        )));
    }
    if !display_regex().is_match(&opts.display) {
        return Err(TuckError::Validation(format!(
            "Invalid X11 display string: {}",
            opts.display
        )));
    }
    if !ALLOWED_FIT_MODES.contains(&opts.fit_mode.as_str()) {
        return Err(TuckError::Validation(format!(
            "Unsupported --fit mode: {}",
            opts.fit_mode
        )));
    }

    if let Some(m) = monitor_source {
        validate_pulse_name(m, "audio-monitor")?;
    }
    if let Some(m) = mic_source {
        validate_pulse_name(m, "audio-mic")?;
    }

    let encoder = if inp.encoder.is_empty() || inp.encoder == "auto" {
        "h264_vaapi"
    } else {
        inp.encoder
    };
    let use_vaapi_hw = encoder == "h264_vaapi";
    let use_qsv_hw = encoder == "h264_qsv";

    let mut cmd = vec![
        ffmpeg_bin.to_string_lossy().into_owned(),
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        loglevel.into(),
    ];
    if use_vaapi_hw {
        cmd.extend([
            "-init_hw_device".into(),
            format!("vaapi=va:{}", opts.vaapi_device.display()),
        ]);
    } else if use_qsv_hw {
        cmd.extend([
            "-init_hw_device".into(),
            format!("qsv=qsv:{}", opts.vaapi_device.display()),
        ]);
    }

    let mut next_idx = 1usize;
    let mut pre_fitted_raw = false;
    let mut raw_mobile_audio_ref: Option<String> = None;
    let mobile_raw_nv12 = use_vaapi_hw || use_qsv_hw;
    let mobile_raw_pix_fmt = if mobile_raw_nv12 { "nv12" } else { "yuv420p" };

    match opts.mode.as_str() {
        "pipe" => {
            if let (Some(mv), Some(ma)) = (inp.mobile_v_pipe, inp.mobile_a_pipe) {
                let (mw, mh) = mobile_feed_dimensions(opts)?;
                let m_size = inp
                    .mobile_v_size
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{mw}x{mh}"));
                cmd.extend([
                    "-use_wallclock_as_timestamps".into(),
                    "1".into(),
                    "-f".into(),
                    "rawvideo".into(),
                    "-pixel_format".into(),
                    mobile_raw_pix_fmt.into(),
                    "-video_size".into(),
                    m_size,
                    "-i".into(),
                    mv.to_string_lossy().into_owned(),
                    "-use_wallclock_as_timestamps".into(),
                    "1".into(),
                    "-f".into(),
                    "s16le".into(),
                    "-ar".into(),
                    "48000".into(),
                    "-ac".into(),
                    "2".into(),
                    "-i".into(),
                    ma.to_string_lossy().into_owned(),
                ]);
                pre_fitted_raw = true;
                raw_mobile_audio_ref = Some("1:a".to_string());
                next_idx = 2;
            } else {
                let p = pipe_path.ok_or_else(|| {
                    TuckError::Validation("pipe_path required when --mode=pipe".into())
                })?;
                if use_vaapi_hw {
                    cmd.extend([
                        "-hwaccel".into(),
                        "vaapi".into(),
                        "-hwaccel_device".into(),
                        "va".into(),
                    ]);
                }
                cmd.extend([
                    "-probesize".into(),
                    "524288".into(),
                    "-analyzeduration".into(),
                    "800000".into(),
                    "-f".into(),
                    "matroska".into(),
                    "-i".into(),
                    p.to_string_lossy().into_owned(),
                ]);
            }
        }
        "v4l2" => {
            let d = opts.v4l2_device.as_ref().ok_or_else(|| {
                TuckError::Validation("--v4l2-device required when --mode=v4l2".into())
            })?;
            cmd.extend([
                "-f".into(),
                "v4l2".into(),
                "-framerate".into(),
                opts.fps.to_string(),
                "-i".into(),
                d.to_string_lossy().into_owned(),
            ]);
        }
        "screen" => {
            cmd.extend([
                "-f".into(),
                "x11grab".into(),
                "-framerate".into(),
                opts.fps.to_string(),
                "-video_size".into(),
                opts.resolution.clone(),
                "-i".into(),
                opts.display.clone(),
            ]);
        }
        other => return Err(TuckError::Validation(format!("Unsupported mode: {other}"))),
    }

    let mut slate_idx = None;
    let mut intro_idx = None;
    let mut outro_idx = None;
    let mut win_idx = None;

    if opts.privacy_shield {
        let (Some(vs), Some(asock)) = (video_sock, audio_sock) else {
            return Err(TuckError::Validation(
                "Privacy shield requires video_sock and audio_sock IPC paths".into(),
            ));
        };
        validate_tee_safe_path(vs)?;
        validate_tee_safe_path(asock)?;
        cmd.extend([
            "-i".into(),
            opts.coming_soon_path.to_string_lossy().into_owned(),
            "-i".into(),
            opts.intro_path.to_string_lossy().into_owned(),
            "-i".into(),
            opts.outro_path.to_string_lossy().into_owned(),
        ]);
        slate_idx = Some(next_idx);
        intro_idx = Some(next_idx + 1);
        outro_idx = Some(next_idx + 2);
        next_idx += 3;

        if let Some(wp) = win_pipe {
            cmd.extend([
                "-use_wallclock_as_timestamps".into(),
                "1".into(),
                "-f".into(),
                "rawvideo".into(),
                "-pixel_format".into(),
                "yuv420p".into(),
                "-video_size".into(),
                WINDOW_FEED_SIZE.into(),
                "-i".into(),
                wp.to_string_lossy().into_owned(),
            ]);
            win_idx = Some(next_idx);
            next_idx += 1;
        }
    }

    let mut banner_bot_idx = None;
    let mut banner_bot_cam_idx = None;
    if (opts.mode == "pipe" || opts.mode == "v4l2")
        && opts.fit_mode == "contain"
        && opts.use_banners
    {
        cmd.extend([
            "-i".into(),
            opts.banner_bot_path.to_string_lossy().into_owned(),
        ]);
        banner_bot_idx = Some(next_idx);
        next_idx += 1;
        if opts.privacy_shield
            && inp.cam_pipe.is_some()
            && banner_bar_cam_layout_enabled(opts)
            && inp.cam_slot.is_some()
            && let Some(bcam_path) = inp.banner_bot_cam_path
        {
            cmd.extend(["-i".into(), bcam_path.to_string_lossy().into_owned()]);
            banner_bot_cam_idx = Some(next_idx);
            next_idx += 1;
        }
    }

    let mut cam_idx = None;
    let mut cam_frame_idx = None;
    let dynamic_cam = opts.privacy_shield && inp.cam_pipe.is_some();
    let bar_cam_slot = if dynamic_cam {
        if banner_bar_cam_layout_enabled(opts) && banner_bot_cam_idx.is_some() {
            inp.cam_slot.clone()
        } else {
            None
        }
    } else if banner_bar_cam_active(opts) {
        inp.cam_slot.clone()
    } else {
        None
    };

    if let Some(cp) = inp.cam_pipe.filter(|_| opts.privacy_shield) {
        let cam_size = if let Some(slot) = &bar_cam_slot {
            format!("{}x{}", slot.w, slot.h)
        } else {
            "320x240".into()
        };
        cmd.extend([
            "-use_wallclock_as_timestamps".into(),
            "1".into(),
            "-f".into(),
            "rawvideo".into(),
            "-pixel_format".into(),
            "yuv420p".into(),
            "-video_size".into(),
            cam_size,
            "-i".into(),
            cp.to_string_lossy().into_owned(),
        ]);
        cam_idx = Some(next_idx);
        next_idx += 1;
        if bar_cam_slot.is_some()
            && let Some(fp) = inp.cam_frame_path
        {
            cmd.extend(["-i".into(), fp.to_string_lossy().into_owned()]);
            cam_frame_idx = Some(next_idx);
            next_idx += 1;
        }
    } else if opts.enable_cam {
        let cap_size = inp.cam_capture_size.unwrap_or(if bar_cam_slot.is_some() {
            "640x480"
        } else {
            "320x240"
        });
        cmd.extend([
            "-f".into(),
            "v4l2".into(),
            "-input_format".into(),
            "yuyv422".into(),
            "-video_size".into(),
            cap_size.into(),
            "-framerate".into(),
            "30".into(),
            "-i".into(),
            opts.cam_device.to_string_lossy().into_owned(),
        ]);
        cam_idx = Some(next_idx);
        next_idx += 1;
        if bar_cam_slot.is_some()
            && let Some(fp) = inp.cam_frame_path
        {
            cmd.extend(["-i".into(), fp.to_string_lossy().into_owned()]);
            cam_frame_idx = Some(next_idx);
            next_idx += 1;
        }
    }

    let game_audio_ref = if let Some(ma_ref) = raw_mobile_audio_ref {
        ma_ref
    } else if opts.mode == "pipe" {
        "0:a".to_string()
    } else {
        let mon = monitor_source.ok_or_else(|| {
            TuckError::Validation("monitor_source required for v4l2/screen modes".into())
        })?;
        cmd.extend(["-f".into(), "pulse".into(), "-i".into(), mon.to_string()]);
        let r = format!("{next_idx}:a");
        next_idx += 1;
        r
    };

    let mut mic_idx = None;
    if opts.privacy_shield || opts.enable_mic {
        if let Some(mic) = mic_source {
            mic_idx = Some(next_idx);
            cmd.extend(["-f".into(), "pulse".into(), "-i".into(), mic.to_string()]);
        } else if opts.enable_mic {
            return Err(TuckError::Validation(
                "Mic enabled but no mic source provided".into(),
            ));
        }
    }

    let mut has_live_cam = false;
    let live_chain = if dynamic_cam {
        has_live_cam = true;
        let ci = cam_idx.unwrap();
        if (opts.mode == "pipe" || opts.mode == "v4l2")
            && opts.fit_mode == "contain"
            && opts.use_banners
            && let (Some(slot), Some(bi), Some(bi_cam)) =
                (bar_cam_slot.as_ref(), banner_bot_idx, banner_bot_cam_idx)
        {
            let fps = opts.fps;
            let bar_fps = fps.min(30);
            let fg_prep = if pre_fitted_raw {
                if mobile_raw_nv12 {
                    format!("[0:v]fps={fps},split[_fg_0][_fg_1]")
                } else {
                    format!("[0:v]fps={fps},format=nv12,split[_fg_0][_fg_1]")
                }
            } else {
                let game_h = rh - banner_bar_height(rh);
                format!(
                    "[0:v]fps={fps},scale={rw}:{game_h}:flags=fast_bilinear:force_original_aspect_ratio=decrease,\
                     pad={rw}:{game_h}:(ow-iw)/2:0:color=#000000,setsar=1,format=nv12,split[_fg_0][_fg_1]"
                )
            };
            let cam_bar = if let Some(fi) = cam_frame_idx {
                format!(
                    "[{bi_cam}:v]format=yuv420p,loop=loop=-1:size=1:start=0,fps={bar_fps}[_bot_1_bg];\
                     [{ci}:v]format=yuv420p[cam];\
                     [_bot_1_bg][cam]overlay={}:{}:shortest=1[bar_cam0];\
                     [{fi}:v]format=rgba[cam_frm];\
                     [bar_cam0][cam_frm]overlay={}:{},format=nv12,fps={fps}[_bot_1]",
                    slot.x, slot.y, slot.x, slot.y
                )
            } else {
                format!(
                    "[{bi_cam}:v]format=yuv420p,loop=loop=-1:size=1:start=0,fps={bar_fps}[_bot_1_bg];\
                     [{ci}:v]format=yuv420p[cam];\
                     [_bot_1_bg][cam]overlay={}:{}:shortest=1,format=nv12,fps={fps}[_bot_1]",
                    slot.x, slot.y
                )
            };
            format!(
                "{fg_prep};\
                 [{bi}:v]format=nv12,loop=loop=-1:size=1:start=0,fps={fps}[_bot_0];\
                 [_fg_0][_bot_0]vstack=inputs=2:shortest=1,format=nv12[live];\
                 {cam_bar};\
                 [_fg_1][_bot_1]vstack=inputs=2:shortest=1,format=nv12[live_cam]"
            )
        } else {
            let (nocam_chain, cam_base_chain) = if opts.mode == "pipe" || opts.mode == "v4l2" {
                let nocam_fit = build_fit_chain(
                    "_v0",
                    "0",
                    opts,
                    (rw, rh),
                    banner_bot_idx,
                    "nv12",
                    pre_fitted_raw,
                );
                let cam_banner = if bar_cam_slot.is_some() {
                    banner_bot_cam_idx
                } else {
                    banner_bot_idx
                };
                let cam_fit = build_fit_chain(
                    "_v1",
                    "1",
                    opts,
                    (rw, rh),
                    cam_banner,
                    "yuv420p",
                    pre_fitted_raw,
                );
                (
                    format!("{nocam_fit},format=nv12[live]"),
                    format!("{cam_fit}[base_cam_src]"),
                )
            } else {
                (
                    "[_v0]format=nv12[live]".to_string(),
                    "[_v1]format=yuv420p[base_cam_src]".to_string(),
                )
            };
            let cam_overlay = if let Some(slot) = bar_cam_slot {
                let bar_y = rh - banner_bar_height(rh) + slot.y;
                let cam_x = slot.x;
                if let Some(fi) = cam_frame_idx {
                    format!(
                        "[{ci}:v]fps={},format=yuv420p[cam];\
                         [base_cam_src][cam]overlay={cam_x}:{bar_y}:shortest=1[base_cam];\
                         [{fi}:v]format=rgba[cam_frm];\
                         [base_cam][cam_frm]overlay={cam_x}:{bar_y},format=nv12[live_cam]",
                        opts.fps
                    )
                } else {
                    format!(
                        "[{ci}:v]fps={},format=yuv420p[cam];\
                         [base_cam_src][cam]overlay={cam_x}:{bar_y}:shortest=1,format=nv12[live_cam]",
                        opts.fps
                    )
                }
            } else {
                let pos = cam_overlay_expr(opts, rh);
                format!(
                    "[{ci}:v]fps={},format=yuv420p[cam];\
                     [base_cam_src][cam]overlay={pos}:shortest=1,format=nv12[live_cam]",
                    opts.fps
                )
            };
            format!("[0:v]split[_v0][_v1];{nocam_chain};{cam_base_chain};{cam_overlay}")
        }
    } else if opts.mode == "pipe" || opts.mode == "v4l2" {
        let fg_fmt = if cam_idx.is_some() { "yuv420p" } else { "nv12" };
        let fit_chain = build_fit_chain(
            "0:v",
            "0",
            opts,
            (rw, rh),
            banner_bot_idx,
            fg_fmt,
            pre_fitted_raw,
        );
        if let Some(ci) = cam_idx {
            if let Some(slot) = bar_cam_slot {
                let bar_y = rh - banner_bar_height(rh) + slot.y;
                let cam_x = slot.x;
                let cw = slot.w;
                let ch = slot.h;
                if let Some(fi) = cam_frame_idx {
                    format!(
                        "{fit_chain}[base];\
                         [{ci}:v]scale={cw}:{ch}:force_original_aspect_ratio=increase,crop={cw}:{ch},setsar=1,format=yuv420p[cam];\
                         [base][cam]overlay={cam_x}:{bar_y}:shortest=1[base_cam];\
                         [{fi}:v]format=rgba[cam_frm];\
                         [base_cam][cam_frm]overlay={cam_x}:{bar_y},format=nv12[live]"
                    )
                } else {
                    format!(
                        "{fit_chain}[base];\
                         [{ci}:v]scale={cw}:{ch}:force_original_aspect_ratio=increase,crop={cw}:{ch},setsar=1,format=yuv420p[cam];\
                         [base][cam]overlay={cam_x}:{bar_y}:shortest=1,format=nv12[live]"
                    )
                }
            } else {
                let pos = cam_overlay_expr(opts, rh);
                format!(
                    "{fit_chain}[base];[{ci}:v]format=yuv420p[cam];[base][cam]overlay={pos}:shortest=1,format=nv12[live]"
                )
            }
        } else {
            format!("{fit_chain},format=nv12[live]")
        }
    } else if let Some(ci) = cam_idx {
        let pos = cam_overlay_expr(opts, rh);
        format!(
            "[0:v]format=yuv420p[base];[{ci}:v]format=yuv420p[cam];[base][cam]overlay={pos}:shortest=1,format=nv12[live]"
        )
    } else {
        "[0:v]format=nv12[live]".to_string()
    };

    let start_live =
        (opts.mode == "pipe" || opts.mode == "v4l2") && (!opts.hide_on_switch || opts.no_preview);
    let v_out_op = if use_vaapi_hw || use_qsv_hw {
        "hwupload"
    } else {
        "format=yuv420p"
    };
    let (video_filter, init_vol) = if opts.privacy_shield {
        let si = slate_idx.unwrap();
        let ii = intro_idx.unwrap();
        let oi = outro_idx.unwrap();
        let vs = video_sock.unwrap();
        let slate_node = |idx: usize, lbl: &str| {
            format!(
                "[{idx}:v]scale={rw}:{rh}:force_original_aspect_ratio=decrease,\
                 pad={rw}:{rh}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1,format=nv12,\
                 loop=loop=-1:size=1:start=0,fps={}[{lbl}]",
                opts.fps
            )
        };
        let slates = format!(
            "{};{};{}",
            slate_node(si, "slate"),
            slate_node(ii, "intro"),
            slate_node(oi, "outro")
        );
        let win_chain = if let Some(wi) = win_idx {
            format!(
                ";[{wi}:v]scale={rw}:{rh}:flags=fast_bilinear:force_original_aspect_ratio=decrease,\
                 pad={rw}:{rh}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1,format=nv12,fps={}[win]",
                opts.fps
            )
        } else {
            String::new()
        };
        let mut select_inputs = String::from("[live][slate][intro][outro]");
        let mut n_inputs = 4usize;
        if win_idx.is_some() {
            select_inputs.push_str("[win]");
            n_inputs += 1;
        }
        let live_cam_slot_idx = if has_live_cam {
            let idx = n_inputs;
            select_inputs.push_str("[live_cam]");
            n_inputs += 1;
            Some(idx)
        } else {
            None
        };
        let (init_map, init_vol) = if opts.intro_sec > 0.0 {
            (
                "2".to_string(),
                if opts.keep_audio_on_brb { "1" } else { "0" },
            )
        } else {
            (
                if start_live
                    && opts.enable_cam
                    && let Some(lc_idx) = live_cam_slot_idx
                {
                    lc_idx.to_string()
                } else if start_live {
                    "0".to_string()
                } else {
                    "1".to_string()
                },
                if start_live || opts.keep_audio_on_brb {
                    "1"
                } else {
                    "0"
                },
            )
        };
        let vflt = format!(
            "{live_chain};{slates}{win_chain};{select_inputs}streamselect@privacy=inputs={n_inputs}:map={init_map},\
             zmq=b='ipc\\://{}',{v_out_op}[v]",
            vs.display()
        );
        (vflt, init_vol)
    } else {
        (format!("{live_chain};[live]{v_out_op}[v]"), "1")
    };

    let init_mic_vol = if opts.enable_mic { "1" } else { "0" };
    let raw_audio = if opts.privacy_shield {
        if let Some(mi) = mic_idx {
            format!(
                "[{game_audio_ref}]volume@agame=volume=1[ag];\
                 [{mi}:a]volume@amic=volume={init_mic_vol}[am];\
                 [ag][am]amix=inputs=2:duration=longest:normalize=0[amixout]"
            )
        } else {
            format!("[{game_audio_ref}]volume@agame=volume=1[amixout]")
        }
    } else if let Some(mi) = mic_idx {
        format!("[{game_audio_ref}][{mi}:a]amix=inputs=2:duration=longest:normalize=0[amixout]")
    } else {
        format!("[{game_audio_ref}]acopy[amixout]")
    };
    let audio_filter = if opts.privacy_shield {
        let asock = audio_sock.unwrap();
        format!(
            "{raw_audio};[amixout]volume@amute=volume={init_vol},azmq=b='ipc\\://{}'[a]",
            asock.display()
        )
    } else {
        format!("{raw_audio};[amixout]acopy[a]")
    };

    let gop = opts.fps * 2;
    let bufsize = opts.bitrate_kbps * 2;
    cmd.extend([
        "-filter_complex".into(),
        format!("{video_filter};{audio_filter}"),
        "-map".into(),
        "[v]".into(),
        "-map".into(),
        "[a]".into(),
        "-c:v".into(),
        encoder.into(),
    ]);
    match encoder {
        "h264_vaapi" => {
            cmd.extend([
                "-vaapi_device".into(),
                opts.vaapi_device.to_string_lossy().into_owned(),
                "-rc_mode".into(),
                "CBR".into(),
            ]);
        }
        "h264_nvenc" => {
            cmd.extend(["-preset".into(), "p4".into(), "-rc".into(), "cbr".into()]);
        }
        "h264_qsv" => {
            cmd.extend([
                "-qsv_device".into(),
                opts.vaapi_device.to_string_lossy().into_owned(),
            ]);
        }
        _ => {
            cmd.extend([
                "-preset".into(),
                "veryfast".into(),
                "-tune".into(),
                "zerolatency".into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
            ]);
        }
    }
    cmd.extend([
        "-b:v".into(),
        format!("{}k", opts.bitrate_kbps),
        "-maxrate".into(),
        format!("{}k", opts.bitrate_kbps),
        "-bufsize".into(),
        format!("{bufsize}k"),
        "-g".into(),
        gop.to_string(),
        "-bf".into(),
        "0".into(),
        "-profile:v".into(),
        "main".into(),
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        "160k".into(),
        "-ar".into(),
        "48000".into(),
        "-ac".into(),
        "2".into(),
        "-tcp_nodelay".into(),
        "1".into(),
        "-flush_packets".into(),
        "1".into(),
    ]);
    if targets.iter().any(|t| t.scheme == "rtmps") {
        cmd.extend([
            "-tls_verify".into(),
            "1".into(),
            "-ca_file".into(),
            opts.ca_file.to_string_lossy().into_owned(),
        ]);
    }
    if targets.len() == 1 && inp.session_dir.is_none() {
        cmd.extend(["-f".into(), "flv".into(), targets[0].full_url()]);
    } else {
        let mut tee_branches: Vec<String> = targets
            .iter()
            .enumerate()
            .map(|(idx, t)| {
                if idx == 0 {
                    format!("[f=flv]{}", t.full_url())
                } else {
                    format!("[f=flv:onfail=ignore]{}", t.full_url())
                }
            })
            .collect();
        if let Some(sdir) = inp.session_dir {
            validate_tee_safe_path(sdir)?;
            let seg_sec = opts.segment_sec.clamp(5, 120);
            let csv_path = sdir.join("segments.csv");
            let seg_pat = sdir.join("seg_%05d.ts");
            tee_branches.push(format!(
                "[f=segment:segment_time={seg_sec}:segment_format=mpegts:reset_timestamps=1:segment_list={}:segment_list_type=csv:segment_list_flags=+live:onfail=ignore]{}",
                csv_path.display(),
                seg_pat.display(),
            ));
        }
        let tee_spec = tee_branches.join("|");
        cmd.extend([
            "-flags".into(),
            "+global_header".into(),
            "-f".into(),
            "tee".into(),
            tee_spec,
        ]);
    }
    Ok(cmd)
}

pub fn verify_tls_endpoint(host: &str, port: u16, ca_file: &Path) -> Result<()> {
    let ca_fd = File::open(ca_file).map_err(|e| {
        TuckError::Validation(format!("Cannot open CA file {}: {e}", ca_file.display()))
    })?;
    let mut reader = BufReader::new(ca_fd);
    let mut roots = RootCertStore::empty();
    for cert_res in CertificateDer::pem_reader_iter(&mut reader) {
        let cert =
            cert_res.map_err(|e| TuckError::Validation(format!("Invalid CA PEM cert: {e}")))?;
        let _ = roots.add(cert);
    }
    // ring avoids cmake/aws-lc-rs build dependencies on dual-core hosts without system dev headers.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| TuckError::Validation(format!("TLS config error: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();

    let server_name = ServerName::try_from(host.to_string())
        .map_err(|e| TuckError::Validation(format!("Invalid TLS hostname '{host}': {e}")))?;

    let addrs = format!("{host}:{port}")
        .to_socket_addrs()
        .map_err(|e| TuckError::Validation(format!("DNS resolve failed for {host}:{port}: {e}")))?;
    let mut last_err = String::from("no address resolved");
    let mut connected = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(s) => {
                connected = Some(s);
                break;
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    let tcp = connected.ok_or_else(|| {
        TuckError::Validation(format!(
            "Ingest TLS connect failed for {host}:{port}: {last_err}"
        ))
    })?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));

    let conn = ClientConnection::new(Arc::new(config), server_name)
        .map_err(|e| TuckError::Validation(format!("TLS handshake setup failed: {e}")))?;
    let mut tls = StreamOwned::new(conn, tcp);
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock).map_err(|e| {
            TuckError::Validation(format!(
                "Ingest TLS verification failed for {host}:{port}: {e}"
            ))
        })?;
    }
    Ok(())
}

pub fn verify_tcp_endpoint(host: &str, port: u16) -> Result<()> {
    let addrs = format!("{host}:{port}")
        .to_socket_addrs()
        .map_err(|e| TuckError::Validation(format!("DNS resolve failed for {host}:{port}: {e}")))?;
    let mut last_err = String::from("no address resolved");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(_) => return Ok(()),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(TuckError::Validation(format!(
        "Ingest TCP connect failed for {host}:{port}: {last_err}"
    )))
}

pub fn check_adb_device(expected_serial: Option<&str>) -> Result<String> {
    let adb_bin = resolve_adb_bin();
    let out = Command::new(&adb_bin)
        .args(["devices", "-l"])
        .output()
        .map_err(|e| TuckError::Validation(format!("Unable to run adb devices: {e}")))?;
    if !out.status.success() {
        return Err(TuckError::Validation(format!(
            "adb devices failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let devices: Vec<&str> = stdout
        .lines()
        .skip(1)
        .filter(|line| {
            let mut parts = line.split_whitespace();
            matches!((parts.next(), parts.next()), (Some(_), Some("device")))
        })
        .map(str::trim)
        .collect();
    if devices.is_empty() {
        return Err(TuckError::Validation(
            "No authorized ADB Android device connected (check USB debugging prompt)".into(),
        ));
    }
    if let Some(exp) = expected_serial
        && !devices
            .iter()
            .any(|d| d.split_whitespace().next() == Some(exp))
    {
        return Err(TuckError::Validation(format!(
            "ADB device '{exp}' not found"
        )));
    }
    Ok(devices[0].to_string())
}

#[derive(Debug, Clone)]
pub struct PreflightResult {
    pub monitor: Option<String>,
    pub mic: Option<String>,
    pub encoder: String,
    pub ffmpeg_bin: PathBuf,
    pub cam_available: bool,
    pub banner_bot_cam_path: Option<PathBuf>,
    pub cam_slot: Option<CamBarSlot>,
    pub cam_frame_path: Option<PathBuf>,
    pub cam_capture_size: String,
}

fn detect_cam_capture_size(ffmpeg_bin: &Path, cam_device: &Path, prefer_hd: bool) -> String {
    if !prefer_hd {
        return "320x240".into();
    }
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(["-hide_banner", "-f", "v4l2", "-list_formats", "all", "-i"])
        .arg(cam_device);
    for (k, v) in build_ffmpeg_env_for(ffmpeg_bin) {
        cmd.env(k, v);
    }
    if let Ok(out) = cmd.output() {
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if combined
            .lines()
            .any(|line| line.contains("yuyv422") && line.contains("640x480"))
        {
            return "640x480".into();
        }
    }
    "320x240".into()
}

pub fn run_preflight(opts: &StreamOptions, targets: &[StreamTarget]) -> Result<PreflightResult> {
    if targets.is_empty() {
        return Err(TuckError::Validation(
            "At least one stream target is required".into(),
        ));
    }
    let ffmpeg_bin = resolve_ffmpeg_bin();
    if !ffmpeg_bin.exists() {
        return Err(TuckError::Validation(format!(
            "FFmpeg binary not found: {} (install ffmpeg or set TUCKFEED_FFMPEG)",
            ffmpeg_bin.display()
        )));
    }
    if targets.iter().any(|t| t.scheme == "rtmps") && !opts.ca_file.exists() {
        return Err(TuckError::Validation(format!(
            "Missing CA bundle: {}",
            opts.ca_file.display()
        )));
    }

    let encoder = resolve_encoder(&ffmpeg_bin, &opts.encoder, &opts.vaapi_device)?;
    if encoder == "h264_vaapi" || encoder == "h264_qsv" {
        validate_char_device(&opts.vaapi_device, dev_dri_regex(), "vaapi-device")?;
    }

    if opts.privacy_shield {
        let libzmq = resolve_libzmq_path();
        if libzmq.contains('/') && !Path::new(&libzmq).exists() {
            return Err(TuckError::Validation(format!(
                "Missing libzmq for privacy shield: {libzmq}"
            )));
        }
        let gen_dir = crate::config::generated_assets_dir();
        ensure_slate_image(
            SlateKind::ComingSoon,
            &opts.coming_soon_path,
            &gen_dir.join("coming_soon.png"),
            &opts.resolution,
            &opts.ad_dir,
        )?;
        ensure_slate_image(
            SlateKind::Intro,
            &opts.intro_path,
            &gen_dir.join("intro.png"),
            &opts.resolution,
            &opts.ad_dir,
        )?;
        ensure_slate_image(
            SlateKind::Outro,
            &opts.outro_path,
            &gen_dir.join("outro.png"),
            &opts.resolution,
            &opts.ad_dir,
        )?;
        println!(
            "[ok] Scenes: Intro={}s -> Interactive Switcher -> Outro={}s",
            opts.intro_sec, opts.outro_sec
        );
    }

    let mut banner_bot_cam_path = None;
    let mut cam_slot = None;
    let mut cam_frame_path = None;
    if (opts.mode == "pipe" || opts.mode == "v4l2")
        && opts.fit_mode == "contain"
        && opts.use_banners
    {
        let brand = load_brand_config(
            &opts.ad_dir,
            opts.brand_title.as_deref(),
            &opts.brand_socials,
        );
        ensure_banner_image(
            &opts.banner_bot_path,
            &opts.resolution,
            &opts.ad_dir,
            &brand,
        )?;
        if banner_bar_cam_layout_enabled(opts) {
            let gen_dir = crate::config::generated_assets_dir();
            let bcam_path = gen_dir.join("banner_bot_cam.png");
            let frame_path = gen_dir.join("cam_frame.png");
            let (_, slot) = ensure_banner_with_cam(
                &bcam_path,
                &frame_path,
                &opts.resolution,
                &opts.ad_dir,
                &brand,
            )?;
            println!(
                "[ok] Bottom bar: borderless brand strip + face cam ({}x{} @ {},{}) ready",
                slot.w, slot.h, slot.x, slot.y
            );
            banner_bot_cam_path = Some(bcam_path);
            cam_slot = Some(slot);
            cam_frame_path = Some(frame_path);
        } else {
            println!("[ok] Bottom bar: borderless brand strip ready (0px top space)");
        }
    }

    let cam_available = if opts.enable_cam {
        validate_char_device(&opts.cam_device, dev_video_regex(), "cam-device")?;
        true
    } else {
        validate_char_device(&opts.cam_device, dev_video_regex(), "cam-device").is_ok()
    };
    let cam_capture_size = if cam_available {
        detect_cam_capture_size(&ffmpeg_bin, &opts.cam_device, cam_slot.is_some())
    } else {
        "320x240".into()
    };
    if opts.mode == "v4l2" {
        let dev = opts.v4l2_device.as_ref().ok_or_else(|| {
            TuckError::Validation("--v4l2-device required with --mode=v4l2".into())
        })?;
        validate_char_device(dev, dev_video_regex(), "v4l2-device")?;
    }

    if !opts.no_scrcpy {
        let scrcpy = default_scrcpy_bin();
        let sc_out = Command::new(&scrcpy)
            .arg("--version")
            .output()
            .map_err(|e| {
                TuckError::Validation(format!(
                    "Failed to run scrcpy ({}): {e} (install scrcpy or set TUCKFEED_SCRCPY)",
                    scrcpy.display()
                ))
            })?;
        if !sc_out.status.success() {
            let err_detail = String::from_utf8_lossy(&sc_out.stderr).trim().to_string();
            return Err(TuckError::Validation(format!(
                "scrcpy at {} failed to execute: {}",
                scrcpy.display(),
                if err_detail.is_empty() {
                    sc_out.status.to_string()
                } else {
                    err_detail
                }
            )));
        }
        check_adb_device(opts.adb_serial.as_deref())?;
        println!("[ok] Mobile device: connected via USB debugging");
    }

    for target in targets {
        if target.scheme == "rtmps" {
            verify_tls_endpoint(&target.host, target.port, &opts.ca_file)?;
            println!("[ok] Broadcast target [{}]: TLS verified", target.name);
        } else {
            verify_tcp_endpoint(&target.host, target.port)?;
            println!(
                "[ok] Broadcast target [{}]: RTMP reachable (unencrypted)",
                target.name
            );
        }
    }

    let sources = if opts.mode != "pipe" || opts.enable_mic {
        list_pulse_sources(&ffmpeg_bin)?
    } else {
        list_pulse_sources(&ffmpeg_bin).unwrap_or_default()
    };

    let monitor = if opts.mode == "pipe" {
        println!("[ok] Audio: Mobile playback direct");
        None
    } else {
        let mon = match &opts.audio_monitor {
            Some(m) => m.clone(),
            None => detect_default_sink_monitor(&sources)?,
        };
        if !sources.contains(&mon) {
            return Err(TuckError::Validation(format!(
                "Audio monitor '{mon}' not found"
            )));
        }
        println!("[ok] Audio: System output monitor ready");
        Some(mon)
    };

    let mic = if opts.enable_mic {
        let m = match &opts.audio_mic {
            Some(explicit) => explicit.clone(),
            None => detect_non_bt_mic(&sources)?,
        };
        if !sources.contains(&m) {
            return Err(TuckError::Validation(
                "Requested microphone source not found".into(),
            ));
        }
        println!("[ok] Mic: Enabled");
        Some(m)
    } else {
        let detected = match &opts.audio_mic {
            Some(explicit) if sources.contains(explicit) => Some(explicit.clone()),
            _ => detect_non_bt_mic(&sources).ok(),
        };
        println!(
            "[ok] Mic: {}",
            if detected.is_some() {
                "OFF (press [v] in terminal to toggle)"
            } else {
                "Unavailable (no mic detected)"
            }
        );
        detected
    };

    println!("[ok] Encoder: {encoder}");
    println!(
        "[ok] Camera: {}",
        if opts.enable_cam {
            if let Some(slot) = &cam_slot {
                format!(
                    "ON (bottom bar {}x{} @ {},{}, capture {cam_capture_size})",
                    slot.w, slot.h, slot.x, slot.y
                )
            } else {
                format!("ON (pos={}, capture {cam_capture_size})", opts.cam_pos)
            }
        } else if cam_available {
            format!(
                "OFF (ready on {}, press [c] in terminal to toggle)",
                opts.cam_device.display()
            )
        } else {
            "Unavailable (no camera device)".into()
        }
    );
    if opts.hide_on_switch {
        println!("[ok] Privacy guard: STRICT (auto Coming Soon on window/terminal switch)");
    } else {
        println!(
            "[ok] Scene control: * pinned (Mobile pipe stays live; windows [3-9] hide if covered by terminal)"
        );
    }
    Ok(PreflightResult {
        monitor,
        mic,
        encoder,
        ffmpeg_bin,
        cam_available,
        banner_bot_cam_path,
        cam_slot,
        cam_frame_path,
        cam_capture_size,
    })
}

/// # Safety
/// Must only be used on `Command` prior to `spawn()` so `pre_exec` runs async-signal-safe `prctl` before `exec`.
pub unsafe fn apply_pdeathsig_pre_exec(cmd: &mut Command) {
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
            Ok(())
        });
    }
}

pub fn default_lock_dir() -> PathBuf {
    if let Some(runtime) = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|v| !v.is_empty())
    {
        PathBuf::from(runtime).join("tuckfeed-lock")
    } else {
        home_dir()
            .join(".local")
            .join("share")
            .join("tuckfeed-lock")
    }
}

pub struct InstanceLock {
    fd: i32,
}

impl InstanceLock {
    pub fn acquire(lock_dir: Option<&Path>) -> Result<Self> {
        let target_dir = lock_dir.map(PathBuf::from).unwrap_or_else(default_lock_dir);
        create_private_dir(&target_dir)?;

        let lock_path = target_dir.join("tuckfeed.lock");
        let cpath = CString::new(lock_path.to_string_lossy().as_bytes())
            .map_err(|_| TuckError::Validation("Invalid lock path".into()))?;
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW,
                0o600,
            )
        };
        if fd < 0 {
            return Err(TuckError::Runtime(format!(
                "Unable to open lock file {}",
                lock_path.display()
            )));
        }
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            unsafe {
                libc::close(fd);
            }
            return Err(TuckError::Validation(
                "Another TuckFeed session is already running".into(),
            ));
        }
        let pid_str = format!("{}\n", std::process::id());
        unsafe {
            libc::ftruncate(fd, 0);
            libc::write(fd, pid_str.as_ptr().cast(), pid_str.len());
        }
        Ok(Self { fd })
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::flock(self.fd, libc::LOCK_UN);
                libc::close(self.fd);
            }
        }
    }
}

pub fn terminate_child(child: &mut Child, name: &str) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    for _ in 0..30 {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("[warn] Force-stopping {name}");
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_CA_FILE;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn dummy_opts() -> StreamOptions {
        StreamOptions {
            config_path: PathBuf::from("/tmp/service.json"),
            mode: "pipe".into(),
            resolution: "1920x1080".into(),
            fps: 60,
            bitrate_kbps: 6000,
            enable_mic: true,
            enable_cam: true,
            cam_device: PathBuf::from("/dev/video0"),
            cam_pos: "tr".into(),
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
            hide_on_switch: true,
            coming_soon_path: PathBuf::from("/tmp/coming_soon.png"),
            keep_audio_on_brb: false,
            window_title: "tuckfeed-scrcpy-1".into(),
            fit_mode: "contain".into(),
            use_banners: true,
            ad_dir: PathBuf::from("/tmp"),
            banner_bot_path: PathBuf::from("/tmp/bot.png"),
            intro_path: PathBuf::from("/tmp/intro.png"),
            outro_path: PathBuf::from("/tmp/outro.png"),
            intro_sec: 4.0,
            outro_sec: 5.0,
            record_session: false,
            auto_clip: false,
            clip_dir: None,
            segment_sec: 20,
        }
    }

    #[test]
    fn builds_5_input_ffmpeg_command_and_checks_bounds() {
        let opts = dummy_opts();
        let target = StreamTarget {
            name: "Kick".into(),
            scheme: "rtmps".into(),
            host: "fa723fc1b171.global-contribute.live-video.net".into(),
            port: 443,
            app_path: "/app".into(),
            stream_key: "sk_test_12345678".into(),
        };
        let cmd = build_ffmpeg_command(
            &opts,
            std::slice::from_ref(&target),
            &FfmpegBuildInput {
                monitor_source: None,
                mic_source: Some("alsa_input.pci-0000_02_00.6.pro-input-0"),
                pipe_path: Some(Path::new("/run/user/1000/mobile.mkv")),
                mobile_v_pipe: None,
                mobile_a_pipe: None,
                mobile_v_size: None,
                video_sock: Some(Path::new("/run/user/1000/v.sock")),
                audio_sock: Some(Path::new("/run/user/1000/a.sock")),
                win_pipe: Some(Path::new("/run/user/1000/win.yuv")),
                cam_pipe: None,
                session_dir: None,
                banner_bot_cam_path: None,
                cam_slot: None,
                cam_frame_path: None,
                cam_capture_size: None,
                ffmpeg_bin: Path::new("/usr/bin/ffmpeg"),
                encoder: "h264_vaapi",
                loglevel: "error",
            },
        )
        .unwrap();
        let joined = cmd.join(" ");
        assert!(!joined.contains("x11grab"));
        assert!(joined.contains("streamselect@privacy=inputs=5:map=2"));
        assert!(joined.contains("flags=fast_bilinear:force_original_aspect_ratio=decrease"));
        assert!(joined.contains("[0:a]volume@agame=volume=1[ag];[7:a]volume@amic=volume=1[am];[ag][am]amix=inputs=2:duration=longest:normalize=0[amixout]"));
        assert!(joined.contains(
            "[6:v]format=yuv420p[cam];[base][cam]overlay=W-w-16:16:shortest=1,format=nv12[live]"
        ));

        // Local session recording adds crash-safe MPEG-TS segment tee branch alongside Kick RTMPS
        let rec_cmd = build_ffmpeg_command(
            &opts,
            std::slice::from_ref(&target),
            &FfmpegBuildInput {
                monitor_source: None,
                mic_source: Some("alsa_input.pci-0000_02_00.6.pro-input-0"),
                pipe_path: Some(Path::new("/run/user/1000/mobile.mkv")),
                mobile_v_pipe: None,
                mobile_a_pipe: None,
                mobile_v_size: None,
                video_sock: Some(Path::new("/run/user/1000/v.sock")),
                audio_sock: Some(Path::new("/run/user/1000/a.sock")),
                win_pipe: Some(Path::new("/run/user/1000/win.yuv")),
                cam_pipe: None,
                session_dir: Some(Path::new("/tmp/tuckfeed_sess_1")),
                banner_bot_cam_path: None,
                cam_slot: None,
                cam_frame_path: None,
                cam_capture_size: None,
                ffmpeg_bin: Path::new("/usr/bin/ffmpeg"),
                encoder: "h264_vaapi",
                loglevel: "error",
            },
        )
        .unwrap();
        let rec_joined = rec_cmd.join(" ");
        assert!(rec_joined.contains("-f tee"));
        assert!(rec_joined.contains("[f=segment:segment_time=20:segment_format=mpegts:reset_timestamps=1:segment_list=/tmp/tuckfeed_sess_1/segments.csv:segment_list_type=csv:segment_list_flags=+live:onfail=ignore]/tmp/tuckfeed_sess_1/seg_%05d.ts"));
        assert!(rec_joined.contains(
            "[f=flv]rtmps://fa723fc1b171.global-contribute.live-video.net:443/app/sk_test_12345678|"
        ));

        // Multi-target Kick + YouTube uses FFmpeg tee muxer + libx264 fallback
        let yt_target = StreamTarget {
            name: "YouTube".into(),
            scheme: "rtmps".into(),
            host: "a.rtmps.youtube.com".into(),
            port: 443,
            app_path: "/live2".into(),
            stream_key: "yt_test_12345678".into(),
        };
        let multi_cmd = build_ffmpeg_command(
            &opts,
            &[target.clone(), yt_target],
            &FfmpegBuildInput {
                monitor_source: None,
                mic_source: Some("alsa_input.pci-0000_02_00.6.pro-input-0"),
                pipe_path: Some(Path::new("/run/user/1000/mobile.mkv")),
                mobile_v_pipe: None,
                mobile_a_pipe: None,
                mobile_v_size: None,
                video_sock: Some(Path::new("/run/user/1000/v.sock")),
                audio_sock: Some(Path::new("/run/user/1000/a.sock")),
                win_pipe: Some(Path::new("/run/user/1000/win.yuv")),
                cam_pipe: None,
                session_dir: None,
                banner_bot_cam_path: None,
                cam_slot: None,
                cam_frame_path: None,
                cam_capture_size: None,
                ffmpeg_bin: Path::new("/usr/bin/ffmpeg"),
                encoder: "libx264",
                loglevel: "error",
            },
        )
        .unwrap();
        let multi_joined = multi_cmd.join(" ");
        assert!(multi_joined.contains("-c:v libx264"));
        assert!(multi_joined.contains("-f tee"));
        assert!(multi_joined.contains("[f=flv]rtmps://fa723fc1b171.global-contribute.live-video.net:443/app/sk_test_12345678|[f=flv:onfail=ignore]rtmps://a.rtmps.youtube.com:443/live2/yt_test_12345678"));

        let mut bad = opts;
        bad.bitrate_kbps = 9500;
        assert!(
            build_ffmpeg_command(
                &bad,
                &[target],
                &FfmpegBuildInput {
                    monitor_source: None,
                    mic_source: Some("alsa_input.x"),
                    pipe_path: Some(Path::new("/tmp/m.mkv")),
                    mobile_v_pipe: None,
                    mobile_a_pipe: None,
                    mobile_v_size: None,
                    video_sock: Some(Path::new("/tmp/v")),
                    audio_sock: Some(Path::new("/tmp/a")),
                    win_pipe: None,
                    cam_pipe: None,
                    session_dir: None,
                    banner_bot_cam_path: None,
                    cam_slot: None,
                    cam_frame_path: None,
                    cam_capture_size: None,
                    ffmpeg_bin: Path::new("/usr/bin/ffmpeg"),
                    encoder: "h264_vaapi",
                    loglevel: "error",
                },
            )
            .is_err()
        );
    }

    #[test]
    fn instance_lock_prevents_concurrent_runs() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_lock_{nanos}"));
        let l1 = InstanceLock::acquire(Some(&td)).unwrap();
        assert!(InstanceLock::acquire(Some(&td)).is_err());
        drop(l1);
        assert!(InstanceLock::acquire(Some(&td)).is_ok());
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn builds_bottom_bar_cam_overlay_and_falls_back_when_no_banner() {
        let mut opts = dummy_opts();
        opts.enable_mic = false;
        opts.cam_pos = "bar".into();
        let target = StreamTarget {
            name: "Kick".into(),
            scheme: "rtmps".into(),
            host: "fa723fc1b171.global-contribute.live-video.net".into(),
            port: 443,
            app_path: "/app".into(),
            stream_key: "sk_test_12345678".into(),
        };
        let slot = CamBarSlot {
            x: 1130,
            y: 16,
            w: 288,
            h: 162,
        };
        let cmd = build_ffmpeg_command(
            &opts,
            std::slice::from_ref(&target),
            &FfmpegBuildInput {
                monitor_source: None,
                mic_source: None,
                pipe_path: Some(Path::new("/run/user/1000/mobile.mkv")),
                mobile_v_pipe: None,
                mobile_a_pipe: None,
                mobile_v_size: None,
                video_sock: Some(Path::new("/run/user/1000/v.sock")),
                audio_sock: Some(Path::new("/run/user/1000/a.sock")),
                win_pipe: Some(Path::new("/run/user/1000/win.yuv")),
                cam_pipe: Some(Path::new("/run/user/1000/cam.yuv")),
                session_dir: None,
                banner_bot_cam_path: Some(Path::new("/tmp/banner_bot_cam.png")),
                cam_slot: Some(slot),
                cam_frame_path: Some(Path::new("/tmp/cam_frame.png")),
                cam_capture_size: Some("640x480"),
                ffmpeg_bin: Path::new("/usr/bin/ffmpeg"),
                encoder: "h264_vaapi",
                loglevel: "error",
            },
        )
        .unwrap();
        let joined = cmd.join(" ");
        assert!(joined.contains("streamselect@privacy=inputs=6:map=2"));
        assert!(joined.contains("-video_size 288x162 -i /run/user/1000/cam.yuv"));
        assert!(joined.contains("overlay=1130:16:shortest=1[bar_cam0]"));
        assert!(joined.contains("[bar_cam0][cam_frm]overlay=1130:16,format=nv12,fps=60[_bot_1]"));

        // Non-contain fit mode falls back cleanly to corner overlay instead of bar slot.
        opts.fit_mode = "blur".into();
        let blur_cmd = build_ffmpeg_command(
            &opts,
            std::slice::from_ref(&target),
            &FfmpegBuildInput {
                monitor_source: None,
                mic_source: None,
                pipe_path: Some(Path::new("/run/user/1000/mobile.mkv")),
                mobile_v_pipe: None,
                mobile_a_pipe: None,
                mobile_v_size: None,
                video_sock: Some(Path::new("/run/user/1000/v.sock")),
                audio_sock: Some(Path::new("/run/user/1000/a.sock")),
                win_pipe: Some(Path::new("/run/user/1000/win.yuv")),
                cam_pipe: None,
                session_dir: None,
                banner_bot_cam_path: None,
                cam_slot: None,
                cam_frame_path: None,
                cam_capture_size: Some("320x240"),
                ffmpeg_bin: Path::new("/usr/bin/ffmpeg"),
                encoder: "h264_vaapi",
                loglevel: "error",
            },
        )
        .unwrap();
        assert!(
            blur_cmd
                .join(" ")
                .contains("overlay=W-w-16:H-h-16:shortest=1,format=nv12[live]")
        );
    }

    #[test]
    fn no_privacy_shield_without_mic_never_mixes_detected_mic() {
        let mut opts = dummy_opts();
        opts.privacy_shield = false;
        opts.enable_mic = false;
        opts.enable_cam = false;
        let target = StreamTarget {
            name: "Kick".into(),
            scheme: "rtmps".into(),
            host: "fa723fc1b171.global-contribute.live-video.net".into(),
            port: 443,
            app_path: "/app".into(),
            stream_key: "sk_test_12345678".into(),
        };
        let cmd = build_ffmpeg_command(
            &opts,
            std::slice::from_ref(&target),
            &FfmpegBuildInput {
                monitor_source: None,
                mic_source: Some("alsa_input.pci-0000_02_00.6.pro-input-0"),
                pipe_path: Some(Path::new("/tmp/m.mkv")),
                mobile_v_pipe: None,
                mobile_a_pipe: None,
                mobile_v_size: None,
                video_sock: None,
                audio_sock: None,
                win_pipe: None,
                cam_pipe: None,
                session_dir: None,
                banner_bot_cam_path: None,
                cam_slot: None,
                cam_frame_path: None,
                cam_capture_size: None,
                ffmpeg_bin: Path::new("/usr/bin/ffmpeg"),
                encoder: "libx264",
                loglevel: "error",
            },
        )
        .unwrap();
        let joined = cmd.join(" ");
        assert!(!joined.contains("alsa_input"));
        assert!(!joined.contains("amix="));
    }

    #[test]
    fn win_pipe_none_maps_live_cam_to_index_4_and_supports_mobile_raw_pipes() {
        let mut opts = dummy_opts();
        opts.enable_cam = true;
        opts.enable_mic = false;
        opts.hide_on_switch = false;
        opts.intro_sec = 0.0;
        opts.cam_pos = "bar".into();
        let target = StreamTarget {
            name: "Kick".into(),
            scheme: "rtmps".into(),
            host: "fa723fc1b171.global-contribute.live-video.net".into(),
            port: 443,
            app_path: "/app".into(),
            stream_key: "sk_test_12345678".into(),
        };
        let slot = CamBarSlot {
            x: 1130,
            y: 16,
            w: 288,
            h: 162,
        };
        let cmd = build_ffmpeg_command(
            &opts,
            std::slice::from_ref(&target),
            &FfmpegBuildInput {
                monitor_source: None,
                mic_source: None,
                pipe_path: None,
                mobile_v_pipe: Some(Path::new("/tmp/mobile_v.yuv")),
                mobile_a_pipe: Some(Path::new("/tmp/mobile_a.pcm")),
                mobile_v_size: Some("1920x886"),
                video_sock: Some(Path::new("/tmp/v.sock")),
                audio_sock: Some(Path::new("/tmp/a.sock")),
                win_pipe: None,
                cam_pipe: Some(Path::new("/tmp/cam.yuv")),
                session_dir: None,
                banner_bot_cam_path: Some(Path::new("/tmp/bcam.png")),
                cam_slot: Some(slot),
                cam_frame_path: Some(Path::new("/tmp/cfrm.png")),
                cam_capture_size: None,
                ffmpeg_bin: Path::new("/usr/bin/ffmpeg"),
                encoder: "libx264",
                loglevel: "error",
            },
        )
        .unwrap();
        let joined = cmd.join(" ");
        assert!(joined.contains("streamselect@privacy=inputs=5:map=4"));
        assert!(joined.contains("-video_size 1920x886 -i /tmp/mobile_v.yuv"));
        assert!(joined.contains("-f s16le -ar 48000 -ac 2 -i /tmp/mobile_a.pcm"));
    }
}
