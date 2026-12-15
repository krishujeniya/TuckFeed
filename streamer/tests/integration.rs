use clap::CommandFactory;
use tuckfeed::config::{
    DEFAULT_CA_FILE, SCENE_COMING_SOON, SCENE_LIVE, StreamOptions, StreamTarget, load_stream_target,
    load_stream_targets, redact_secrets,
};
use tuckfeed::pipeline::{FfmpegBuildInput, build_ffmpeg_command, build_scrcpy_command};
use tuckfeed::ui::{CliArgs, run_cli_with};
use tuckfeed::x11::{ScenePolicyInput, classify_wm_class, evaluate_scene_policy};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn cli_validation_rejects_bad_flags_and_bounds() {
    assert_eq!(run_cli_with(["tuckfeed", "--intro-sec", "99"]), 2);
    assert_eq!(run_cli_with(["tuckfeed", "--outro-sec", "-1"]), 2);
    assert_eq!(run_cli_with(["tuckfeed", "--no-scrcpy", "--mode", "pipe"]), 2);
    assert_eq!(run_cli_with(["tuckfeed", "--display", ":0.0;rm"]), 2);
    assert_eq!(run_cli_with(["tuckfeed", "--segment-sec", "2"]), 2);
    assert_eq!(run_cli_with(["tuckfeed", "-h"]), 0);

    let help = CliArgs::command().render_help().to_string();
    assert!(help.contains("-c, --check"));
    assert!(help.contains("-i, --init"));
    assert!(help.contains("-h, --help"));
    assert!(!help.contains("--cam"));
    assert!(!help.contains("--auto-clip"));
    assert!(!help.contains("--record-session"));
}

#[test]
fn integration_full_command_generation_and_privacy_isolation() {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let td = std::env::temp_dir().join(format!("tuckfeed_int_{nanos}"));
    fs::create_dir_all(&td).unwrap();
    fs::set_permissions(&td, fs::Permissions::from_mode(0o700)).unwrap();

    let cfg = td.join("service.json");
    fs::write(
        &cfg,
        r#"{"settings":{"server":"rtmps://fa723fc1b171.global-contribute.live-video.net/","key":"sk_int_secret_123456"}}"#,
    )
    .unwrap();
    fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();

    let target: StreamTarget = load_stream_target(&cfg, &[]).unwrap();
    assert_eq!(
        target.redacted_url(),
        "rtmps://fa723fc1b171.global-contribute.live-video.net:443/app/[REDACTED]"
    );
    assert!(!redact_secrets(&target.full_url(), &[]).contains("sk_int_secret_123456"));

    let opts = StreamOptions {
        config_path: cfg.clone(),
        mode: "pipe".into(),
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
        no_preview: true,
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
        coming_soon_path: PathBuf::from("/tmp/cs.png"),
        keep_audio_on_brb: false,
        window_title: "tuckfeed-int-1".into(),
        fit_mode: "contain".into(),
        use_banners: true,
        ad_dir: PathBuf::from("/tmp"),
        banner_bot_path: PathBuf::from("/tmp/bb.png"),
        intro_path: PathBuf::from("/tmp/in.png"),
        outro_path: PathBuf::from("/tmp/out.png"),
        intro_sec: 4.0,
        outro_sec: 5.0,
        record_session: true,
        auto_clip: false,
        clip_dir: None,
        segment_sec: 20,
    };

    let sc = build_scrcpy_command(&opts, Some(Path::new("/tmp/m.mkv"))).unwrap();
    assert!(sc.iter().any(|s| s == "--record-format=mkv"));

    let ff = build_ffmpeg_command(
        &opts,
        std::slice::from_ref(&target),
        &FfmpegBuildInput {
            monitor_source: None,
            mic_source: None,
            pipe_path: Some(Path::new("/tmp/m.mkv")),
            mobile_v_pipe: None,
            mobile_a_pipe: None,
            mobile_v_size: None,
            video_sock: Some(Path::new("/tmp/v.sock")),
            audio_sock: Some(Path::new("/tmp/a.sock")),
            win_pipe: Some(Path::new("/tmp/win.yuv")),
            cam_pipe: None,
            session_dir: Some(Path::new("/tmp/tuck_sess")),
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
    let ff_joined = ff.join(" ");
    assert!(ff_joined.contains("streamselect@privacy=inputs=5:map=2"));
    assert!(ff_joined.contains("segment_time=20:segment_format=mpegts"));

    // Multi-target Kick + YouTube config with --allow-insecure-rtmp
    let multi_cfg = td.join("multi.json");
    fs::write(
        &multi_cfg,
        r#"{"targets":[{"name":"Kick","server":"rtmps://live.kick.com/app","key":"sk_kick_123456"},{"name":"YouTube","server":"rtmp://a.rtmp.youtube.com/live2","key":"yt_key_123456"}]}"#,
    )
    .unwrap();
    fs::set_permissions(&multi_cfg, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(load_stream_targets(&multi_cfg, &[], false).is_err());
    let targets = load_stream_targets(&multi_cfg, &[], true).unwrap();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].name, "Kick");
    assert_eq!(targets[1].name, "YouTube");

    assert_eq!(classify_wm_class("gnome-terminal|Gnome-terminal"), (true, "Terminal"));
    let pol = evaluate_scene_policy(&ScenePolicyInput {
        wanted_slot: 2,
        selected_window_id: None,
        snapshot: None,
        expected_scrcpy_title: "tuckfeed-int-1",
        scrcpy_pid: Some(1),
        mode: "pipe",
        hide_on_switch: false,
        no_preview: true,
        terminal_trigger_latched: false,
    });
    assert_eq!(pol.0, SCENE_LIVE);

    let pol_term = evaluate_scene_policy(&ScenePolicyInput {
        wanted_slot: 1,
        selected_window_id: None,
        snapshot: None,
        expected_scrcpy_title: "tuckfeed-int-1",
        scrcpy_pid: Some(1),
        mode: "pipe",
        hide_on_switch: true,
        no_preview: false,
        terminal_trigger_latched: false,
    });
    assert_eq!(pol_term.0, SCENE_COMING_SOON);

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn real_ffmpeg_tee_produces_live_segments_and_csv() {
    let ff = tuckfeed::config::resolve_ffmpeg_bin();
    assert!(
        ff.exists(),
        "ffmpeg binary not found at {}; install ffmpeg or set TUCKFEED_FFMPEG",
        ff.display()
    );
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let td = std::env::temp_dir().join(format!("tuckfeed_ff_tee_{nanos}"));
    let sess = tuckfeed::config::prepare_session_dir(&td, UNIX_EPOCH, 99).unwrap();
    let flv_out = td.join("kick_sim.flv");
    let csv_out = sess.join("segments.csv");
    let seg_pat = sess.join("seg_%05d.ts");

    let tee_spec = format!(
        "[f=flv:onfail=ignore]{}|[f=segment:segment_time=2:segment_format=mpegts:segment_list={}:segment_list_type=csv:segment_list_flags=+live:onfail=ignore]{}",
        flv_out.display(),
        csv_out.display(),
        seg_pat.display(),
    );

    let status = std::process::Command::new(&ff)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x180:rate=30:duration=4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=4",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "30",
            "-c:a",
            "aac",
            "-flags",
            "+global_header",
            "-f",
            "tee",
            &tee_spec,
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let csv = fs::read_to_string(&csv_out).unwrap();
    let rows: Vec<&str> = csv.lines().collect();
    assert!(rows.len() >= 2, "expected >=2 segments, got {csv}");
    assert!(sess.join("seg_00000.ts").is_file());
    assert!(sess.join("seg_00001.ts").is_file());
    let _ = fs::remove_dir_all(&td);
}
