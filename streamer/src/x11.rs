use crate::config::{
    IGNORED_STACK_TYPES, ISOLATED_IGNORED_TYPES, TuckError, Result, SCENE_COMING_SOON, SCENE_LIVE,
    SCENE_WINDOW, SelectableWindow, X11WindowSnapshot,
};
use std::collections::HashMap;
use std::sync::Mutex;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, MapState, Window, WindowClass};
use x11rb::rust_connection::RustConnection;

pub const TERMINAL_WM_CLASSES: &[&str] = &[
    "xfce4-terminal",
    "gnome-terminal",
    "konsole",
    "alacritty",
    "kitty",
    "wezterm",
    "xterm",
    "uxterm",
    "lxterminal",
    "mate-terminal",
    "tilix",
    "terminator",
    "urxvt",
    "rxvt",
    "st-256color",
    "foot",
    "qterminal",
    "guake",
    "yakuake",
    "sakura",
    "terminology",
];

pub const APP_CATEGORY_MAP: &[(&str, &str)] = &[
    ("chrome", "Web Browser"),
    ("chromium", "Web Browser"),
    ("firefox", "Web Browser"),
    ("brave", "Web Browser"),
    ("edge", "Web Browser"),
    ("vivaldi", "Web Browser"),
    ("opera", "Web Browser"),
    ("epiphany", "Web Browser"),
    ("zen", "Web Browser"),
    ("codium", "Code Editor"),
    ("code", "Code Editor"),
    ("cursor", "Code Editor"),
    ("sublime", "Code Editor"),
    ("jetbrains", "Code Editor"),
    ("antigravity", "Code Editor"),
    ("zed", "Code Editor"),
    ("gedit", "Code Editor"),
    ("mousepad", "Code Editor"),
    ("kate", "Code Editor"),
    ("emacs", "Code Editor"),
    ("thunar", "File Manager"),
    ("nautilus", "File Manager"),
    ("dolphin", "File Manager"),
    ("nemo", "File Manager"),
    ("pcmanfm", "File Manager"),
    ("caja", "File Manager"),
    ("vlc", "Media App"),
    ("mpv", "Media App"),
    ("celluloid", "Media App"),
    ("totem", "Media App"),
    ("obs", "Media App"),
    ("kdenlive", "Media App"),
    ("gimp", "Graphics App"),
    ("inkscape", "Graphics App"),
    ("ristretto", "Graphics App"),
    ("krita", "Graphics App"),
    ("blender", "Graphics App"),
    ("libreoffice", "Document Viewer"),
    ("soffice", "Document Viewer"),
    ("evince", "Document Viewer"),
    ("okular", "Document Viewer"),
    ("xreader", "Document Viewer"),
    ("discord", "Chat App"),
    ("telegram", "Chat App"),
    ("slack", "Chat App"),
    ("teams", "Chat App"),
    ("signal", "Chat App"),
    ("spotify", "Music App"),
    ("rhythmbox", "Music App"),
    ("audacious", "Music App"),
    ("steam", "Game Window"),
    ("lutris", "Game Window"),
    ("heroic", "Game Window"),
    ("retroarch", "Game Window"),
];

fn matches_class_token(tok: &str, needle: &str) -> bool {
    if tok == needle {
        return true;
    }
    let bytes = tok.as_bytes();
    let nlen = needle.len();
    for (idx, _) in tok.match_indices(needle) {
        let left_ok = idx == 0 || matches!(bytes[idx - 1], b'-' | b'_' | b'.');
        let right = idx + nlen;
        let right_ok = right == bytes.len() || matches!(bytes[right], b'-' | b'_' | b'.');
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

pub fn classify_wm_class(wm_class: &str) -> (bool, &'static str) {
    let tokens: Vec<String> = wm_class
        .split('|')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if TERMINAL_WM_CLASSES
        .iter()
        .any(|t| tokens.iter().any(|tok| matches_class_token(tok, t)))
    {
        return (true, "Terminal");
    }
    for (needle, label) in APP_CATEGORY_MAP {
        if tokens.iter().any(|tok| matches_class_token(tok, needle)) {
            return (false, label);
        }
    }
    (false, "Desktop App")
}

pub fn evaluate_x11_visibility(
    snapshot: &X11WindowSnapshot,
    expected_title: &str,
    expected_pid: Option<u32>,
    require_fullscreen: bool,
    ignore_notifications: bool,
) -> (bool, &'static str) {
    if snapshot.active_is_terminal || snapshot.terminal_above_active {
        return (false, "Terminal open or active");
    }
    if snapshot.active_window == 0 {
        return (false, "No active window");
    }
    if snapshot.active_title != expected_title {
        return (false, "Another window active");
    }
    if let (Some(exp), Some(got)) = (expected_pid, snapshot.active_pid)
        && got != exp {
            return (false, "Other application active");
        }
    if !snapshot.active_viewable {
        return (false, "Mobile window minimized");
    }
    if require_fullscreen
        && (snapshot.active_width < snapshot.screen_width || snapshot.active_height < snapshot.screen_height)
    {
        return (false, "Mobile window not fullscreen");
    }
    let ignored = if ignore_notifications {
        ISOLATED_IGNORED_TYPES
    } else {
        IGNORED_STACK_TYPES
    };
    for wtypes in &snapshot.windows_above_active {
        if !wtypes.iter().all(|wt| ignored.contains(&wt.as_str())) {
            return (false, "Overlay window active");
        }
    }
    if !ignore_notifications && snapshot.override_popups_above_frame > 0 {
        return (false, "Popup visible");
    }
    (true, "Live mobile screen")
}

pub struct ScenePolicyInput<'a> {
    pub wanted_slot: u8,
    pub selected_window_id: Option<u32>,
    pub snapshot: Option<&'a X11WindowSnapshot>,
    pub expected_scrcpy_title: &'a str,
    pub scrcpy_pid: Option<u32>,
    pub mode: &'a str,
    pub hide_on_switch: bool,
    pub no_preview: bool,
    pub terminal_trigger_latched: bool,
}

pub fn evaluate_scene_policy(input: &ScenePolicyInput<'_>) -> (u8, &'static str, bool) {
    if input.wanted_slot == 1 {
        return (SCENE_COMING_SOON, "Coming Soon selected", false);
    }

    if input.wanted_slot == 2 {
        let isolated_mobile = input.mode == "pipe" || input.mode == "v4l2";
        // Isolated scrcpy pipe / v4l2 feeds only Mobile Screen without X11 desktop pixels.
        // Keep Mobile Screen pinned by default even if laptop windows or terminals open/focus above it.
        if isolated_mobile && (!input.hide_on_switch || input.no_preview) {
            return (SCENE_LIVE, "Mobile Screen live (pinned)", true);
        }
        if let Some(snap) = input.snapshot
            && (input.terminal_trigger_latched || snap.active_is_terminal || snap.terminal_above_active)
        {
            return (SCENE_COMING_SOON, "Auto: Terminal open or active", false);
        }
        let Some(snap) = input.snapshot else {
            return (SCENE_COMING_SOON, "Waiting for display state", false);
        };
        let (ok, reason) = evaluate_x11_visibility(
            snap,
            input.expected_scrcpy_title,
            input.scrcpy_pid,
            input.mode == "screen",
            isolated_mobile,
        );
        return (if ok { SCENE_LIVE } else { SCENE_COMING_SOON }, reason, ok);
    }

    if input.selected_window_id.is_none() {
        return (SCENE_COMING_SOON, "No window selected", false);
    }
    let Some(snap) = input.snapshot else {
        return (SCENE_COMING_SOON, "Display unavailable", false);
    };
    if !snap.selected_viewable {
        return (SCENE_COMING_SOON, "Selected window closed or minimized", false);
    }
    if snap.selected_covered_by_terminal {
        return (SCENE_COMING_SOON, "Auto: Terminal above selected window", false);
    }
    (SCENE_WINDOW, "Selected desktop window live", false)
}

pub fn detect_x11_screen_size(display_name: &str) -> Result<(u32, u32)> {
    let (conn, screen_num) = RustConnection::connect(Some(display_name))
        .map_err(|e| TuckError::Validation(format!("Unable to open X11 display {display_name}: {e}")))?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| TuckError::Validation("Missing X11 root screen".into()))?;
    Ok((u32::from(screen.width_in_pixels), u32::from(screen.height_in_pixels)))
}

pub trait WindowInspector {
    fn list_selectable_windows(&self, exclude_scrcpy_title: &str) -> Vec<SelectableWindow>;
    fn snapshot(&self, selected_window_id: Option<u32>) -> X11WindowSnapshot;
}

pub struct X11Inspector {
    conn: RustConnection,
    root: Window,
    screen_w: u16,
    screen_h: u16,
    atom_active: Atom,
    atom_stack: Atom,
    atom_wtype: Atom,
    atom_pid: Atom,
    atom_class: Atom,
    atom_names: Mutex<HashMap<Atom, String>>,
}

impl X11Inspector {
    pub fn open(display_name: &str) -> Result<Self> {
        let (conn, screen_num) = RustConnection::connect(Some(display_name))
            .map_err(|e| TuckError::Validation(format!("Unable to initialize X11 inspector: {e}")))?;
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| TuckError::Validation("Missing X11 screen".into()))?;
        let root = screen.root;
        let screen_w = screen.width_in_pixels;
        let screen_h = screen.height_in_pixels;

        let atom_active = intern(&conn, b"_NET_ACTIVE_WINDOW")?;
        let atom_stack = intern(&conn, b"_NET_CLIENT_LIST_STACKING")?;
        let atom_wtype = intern(&conn, b"_NET_WM_WINDOW_TYPE")?;
        let atom_pid = intern(&conn, b"_NET_WM_PID")?;
        let atom_class = intern(&conn, b"WM_CLASS")?;

        Ok(Self {
            conn,
            root,
            screen_w,
            screen_h,
            atom_active,
            atom_stack,
            atom_wtype,
            atom_pid,
            atom_class,
            atom_names: Mutex::new(HashMap::new()),
        })
    }

    fn get_u32_prop(&self, win: Window, atom: Atom) -> Vec<u32> {
        let Ok(cookie) = self.conn.get_property(false, win, atom, AtomEnum::ANY, 0, 1024) else {
            return Vec::new();
        };
        let Ok(reply) = cookie.reply() else {
            return Vec::new();
        };
        reply.value32().map(|it| it.collect()).unwrap_or_default()
    }

    fn get_bytes_prop(&self, win: Window, atom: Atom) -> Vec<u8> {
        let Ok(cookie) = self.conn.get_property(false, win, atom, AtomEnum::ANY, 0, 256) else {
            return Vec::new();
        };
        let Ok(reply) = cookie.reply() else {
            return Vec::new();
        };
        reply.value
    }

    fn get_wm_class(&self, win: Window) -> String {
        let raw = self.get_bytes_prop(win, self.atom_class);
        raw.split(|b| *b == 0)
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("|")
    }

    fn get_title(&self, win: Window) -> String {
        let bytes = self.get_bytes_prop(win, Atom::from(AtomEnum::WM_NAME));
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn get_window_types(&self, win: Window) -> Vec<String> {
        let atoms = self.get_u32_prop(win, self.atom_wtype);
        let mut names = Vec::with_capacity(atoms.len());
        let mut cache = self.atom_names.lock().unwrap();
        for atom in atoms {
            if let Some(cached) = cache.get(&atom) {
                names.push(cached.clone());
                continue;
            }
            if let Ok(c) = self.conn.get_atom_name(atom)
                && let Ok(r) = c.reply()
            {
                let name = String::from_utf8_lossy(&r.name).into_owned();
                cache.insert(atom, name.clone());
                names.push(name);
            }
        }
        names
    }

    fn get_viewable_size(&self, win: Window) -> (bool, u16, u16) {
        let Ok(ac) = self.conn.get_window_attributes(win) else {
            return (false, 0, 0);
        };
        let Ok(attr) = ac.reply() else {
            return (false, 0, 0);
        };
        let viewable = attr.class == WindowClass::INPUT_OUTPUT && attr.map_state == MapState::VIEWABLE;
        if !viewable {
            return (false, 0, 0);
        }
        let Ok(gc) = self.conn.get_geometry(win) else {
            return (false, 0, 0);
        };
        let Ok(geo) = gc.reply() else {
            return (false, 0, 0);
        };
        (true, geo.width, geo.height)
    }

    fn top_level_ancestor(&self, win: Window) -> Window {
        let mut cur = win;
        for _ in 0..16 {
            let Ok(c) = self.conn.query_tree(cur) else {
                return win;
            };
            let Ok(tree) = c.reply() else {
                return win;
            };
            if tree.parent == 0 || tree.parent == self.root {
                return cur;
            }
            cur = tree.parent;
        }
        win
    }
}

impl WindowInspector for X11Inspector {
    fn list_selectable_windows(&self, exclude_scrcpy_title: &str) -> Vec<SelectableWindow> {
        let stack = self.get_u32_prop(self.root, self.atom_stack);
        let mut raw_items: Vec<(u32, &'static str, u16, u16)> = Vec::new();
        let mut counts: HashMap<&'static str, usize> = HashMap::new();

        for &w in stack.iter().rev() {
            let wtypes = self.get_window_types(w);
            if !wtypes.is_empty() && !wtypes.iter().any(|t| t == "_NET_WM_WINDOW_TYPE_NORMAL") {
                continue;
            }
            let (viewable, width, height) = self.get_viewable_size(w);
            if !viewable || width < 80 || height < 80 {
                continue;
            }
            if !exclude_scrcpy_title.is_empty() && self.get_title(w) == exclude_scrcpy_title {
                continue;
            }
            let (is_term, base_label) = classify_wm_class(&self.get_wm_class(w));
            if is_term {
                continue;
            }
            *counts.entry(base_label).or_insert(0) += 1;
            raw_items.push((w, base_label, width, height));
        }

        let mut seen_idx: HashMap<&'static str, usize> = HashMap::new();
        let mut result = Vec::new();
        for (window_id, base_label, width, height) in raw_items {
            let n = seen_idx.entry(base_label).or_insert(0);
            *n += 1;
            let label = if counts.get(base_label).copied().unwrap_or(0) > 1 {
                format!("{base_label} #{n}")
            } else {
                base_label.to_string()
            };
            result.push(SelectableWindow {
                window_id,
                label,
                width,
                height,
            });
            if result.len() >= 7 {
                break;
            }
        }
        result
    }

    fn snapshot(&self, selected_window_id: Option<u32>) -> X11WindowSnapshot {
        let active = self.get_u32_prop(self.root, self.atom_active).into_iter().next().unwrap_or(0);
        let active_title = if active != 0 { self.get_title(active) } else { String::new() };
        let active_pid = if active != 0 {
            self.get_u32_prop(active, self.atom_pid).into_iter().next()
        } else {
            None
        };
        let (active_viewable, active_width, active_height) = if active != 0 {
            self.get_viewable_size(active)
        } else {
            (false, 0, 0)
        };
        let active_is_terminal = if active != 0 {
            classify_wm_class(&self.get_wm_class(active)).0
        } else {
            false
        };

        let stack = self.get_u32_prop(self.root, self.atom_stack);
        let mut viewable_cache: HashMap<Window, bool> = HashMap::with_capacity(stack.len() + 2);
        if active != 0 {
            viewable_cache.insert(active, active_viewable);
        }
        let mut terminal_windows = Vec::new();
        for &w in &stack {
            let v = *viewable_cache
                .entry(w)
                .or_insert_with(|| self.get_viewable_size(w).0);
            if v && classify_wm_class(&self.get_wm_class(w)).0 {
                terminal_windows.push(w);
            }
        }

        let mut windows_above_active = Vec::new();
        let mut terminal_above_active = false;
        if active != 0
            && let Some(pos) = stack.iter().position(|&w| w == active)
        {
            for &upper in &stack[pos + 1..] {
                let v = *viewable_cache
                    .entry(upper)
                    .or_insert_with(|| self.get_viewable_size(upper).0);
                if v {
                    windows_above_active.push(self.get_window_types(upper));
                }
                if terminal_windows.contains(&upper) {
                    terminal_above_active = true;
                }
            }
        }

        let mut selected_viewable = false;
        let mut selected_covered_by_terminal = false;
        if let Some(sel) = selected_window_id {
            selected_viewable = *viewable_cache
                .entry(sel)
                .or_insert_with(|| self.get_viewable_size(sel).0);
            if selected_viewable
                && let Some(pos) = stack.iter().position(|&w| w == sel)
                && stack[pos + 1..].iter().any(|u| terminal_windows.contains(u))
            {
                selected_covered_by_terminal = true;
            }
        }

        let mut override_popups_above_frame = 0usize;
        if active != 0 {
            let frame = self.top_level_ancestor(active);
            if let Ok(c) = self.conn.query_tree(self.root)
                && let Ok(tree) = c.reply() {
                    let mut seen_frame = false;
                    for w in tree.children {
                        if w == frame {
                            seen_frame = true;
                            continue;
                        }
                        if !seen_frame {
                            continue;
                        }
                        if let (Ok(ac), Ok(gc)) = (self.conn.get_window_attributes(w), self.conn.get_geometry(w))
                            && let (Ok(a), Ok(g)) = (ac.reply(), gc.reply())
                                && a.class == WindowClass::INPUT_OUTPUT
                                    && a.override_redirect
                                    && a.map_state == MapState::VIEWABLE
                                    && g.width > 20
                                    && g.height > 20
                                {
                                    override_popups_above_frame += 1;
                                }
                    }
                }
        }

        X11WindowSnapshot {
            active_window: active,
            active_title,
            active_pid,
            active_viewable,
            active_width,
            active_height,
            screen_width: self.screen_w,
            screen_height: self.screen_h,
            windows_above_active,
            override_popups_above_frame,
            active_is_terminal,
            terminal_windows,
            selected_viewable,
            selected_covered_by_terminal,
            terminal_above_active,
        }
    }
}

fn intern(conn: &RustConnection, name: &[u8]) -> Result<Atom> {
    conn.intern_atom(false, name)
        .map_err(|e| TuckError::Validation(format!("X11 intern failed: {e}")))?
        .reply()
        .map(|r| r.atom)
        .map_err(|e| TuckError::Validation(format!("X11 intern reply failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_terminals_and_generic_apps() {
        assert_eq!(classify_wm_class("xfce4-terminal|Xfce4-terminal"), (true, "Terminal"));
        assert_eq!(classify_wm_class("Alacritty|Alacritty"), (true, "Terminal"));
        assert_eq!(classify_wm_class("google-chrome|Google-chrome"), (false, "Web Browser"));
        assert_eq!(classify_wm_class("code|Code"), (false, "Code Editor"));
        assert_eq!(classify_wm_class("Thunar|Thunar"), (false, "File Manager"));
        assert_eq!(classify_wm_class("mystery-bin|App"), (false, "Desktop App"));
        assert_eq!(classify_wm_class("bigfoot|BigfootApp"), (false, "Desktop App"));
        assert_eq!(classify_wm_class("foot|Foot"), (true, "Terminal"));
        assert_eq!(classify_wm_class("foot-server|Foot"), (true, "Terminal"));
        assert_eq!(classify_wm_class("jobs|JobsApp"), (false, "Desktop App"));
        assert_eq!(classify_wm_class("frozen|Frozen"), (false, "Desktop App"));
        assert_eq!(classify_wm_class("barcode|Scanner"), (false, "Desktop App"));
        assert_eq!(classify_wm_class("knowledge|Wiki"), (false, "Desktop App"));

        let mut popup_snap = X11WindowSnapshot {
            active_window: 10,
            active_title: "tuckfeed-scrcpy-1".into(),
            active_pid: Some(123),
            active_viewable: true,
            active_width: 1920,
            active_height: 1080,
            screen_width: 1920,
            screen_height: 1080,
            override_popups_above_frame: 1,
            ..Default::default()
        };
        assert_eq!(
            evaluate_x11_visibility(&popup_snap, "tuckfeed-scrcpy-1", Some(123), true, false),
            (false, "Popup visible")
        );
        popup_snap.override_popups_above_frame = 0;
        popup_snap.active_pid = Some(999);
        assert_eq!(
            evaluate_x11_visibility(&popup_snap, "tuckfeed-scrcpy-1", Some(123), true, false),
            (false, "Other application active")
        );
    }

    #[test]
    fn scene_policy_forces_coming_soon_on_terminal_and_resumes() {
        let base = X11WindowSnapshot {
            active_window: 101,
            active_title: "tuckfeed-scrcpy-1234".into(),
            active_pid: Some(5000),
            active_viewable: true,
            active_width: 1920,
            active_height: 1080,
            screen_width: 1920,
            screen_height: 1080,
            selected_viewable: true,
            ..Default::default()
        };
        let mk = |wanted_slot, selected_window_id, snapshot, terminal_trigger_latched| ScenePolicyInput {
            wanted_slot,
            selected_window_id,
            snapshot,
            expected_scrcpy_title: "tuckfeed-scrcpy-1234",
            scrcpy_pid: Some(5000),
            mode: "pipe",
            hide_on_switch: true,
            no_preview: false,
            terminal_trigger_latched,
        };
        assert_eq!(evaluate_scene_policy(&mk(1, None, Some(&base), false)).0, SCENE_COMING_SOON);
        assert_eq!(evaluate_scene_policy(&mk(2, None, Some(&base), false)).0, SCENE_LIVE);
        let mut noprev = mk(2, None, Some(&base), true);
        noprev.hide_on_switch = false;
        noprev.no_preview = true;
        assert_eq!(evaluate_scene_policy(&noprev).0, SCENE_LIVE);

        // Option B default (hide_on_switch = false): Mobile pipe stays live even when Terminal is
        // active or above scrcpy preview; desktop windows [3-9] still hide if covered by Terminal.
        let mut term_above_mobile = base.clone();
        term_above_mobile.active_is_terminal = true;
        term_above_mobile.terminal_above_active = true;
        let mut pinned_mobile = mk(2, None, Some(&term_above_mobile), true);
        pinned_mobile.hide_on_switch = false;
        assert_eq!(evaluate_scene_policy(&pinned_mobile).0, SCENE_LIVE);

        let mut pinned_screen_mode = mk(2, None, Some(&term_above_mobile), false);
        pinned_screen_mode.mode = "screen";
        pinned_screen_mode.hide_on_switch = false;
        assert_eq!(evaluate_scene_policy(&pinned_screen_mode).0, SCENE_COMING_SOON);

        // Desktop window [3] stays live when another non-covering window or Terminal is active elsewhere.
        let mut win_unpinned_focus = mk(3, Some(77), Some(&term_above_mobile), true);
        win_unpinned_focus.hide_on_switch = false;
        assert_eq!(evaluate_scene_policy(&win_unpinned_focus).0, SCENE_WINDOW);

        assert_eq!(evaluate_scene_policy(&mk(3, Some(77), Some(&base), false)).0, SCENE_WINDOW);
        let mut covered = base.clone();
        covered.selected_covered_by_terminal = true;
        let covered_in = ScenePolicyInput {
            wanted_slot: 3,
            selected_window_id: Some(77),
            snapshot: Some(&covered),
            expected_scrcpy_title: "tuckfeed-scrcpy-1234",
            scrcpy_pid: Some(5000),
            mode: "pipe",
            hide_on_switch: false,
            no_preview: false,
            terminal_trigger_latched: false,
        };
        assert_eq!(evaluate_scene_policy(&covered_in).0, SCENE_COMING_SOON);
    }

    #[test]
    fn four_window_option_b_covers_v4l2_unfocused_minimized_and_hide_on_switch() {
        let file_explorer_active = X11WindowSnapshot {
            active_window: 202,
            active_title: "Files".into(),
            active_pid: Some(9001),
            active_viewable: true,
            active_width: 1280,
            active_height: 720,
            screen_width: 1920,
            screen_height: 1080,
            selected_viewable: true,
            ..Default::default()
        };
        // 1) * [2] Mobile Screen in pipe & v4l2 stays pinned even when File Explorer or Terminal focuses.
        for mode in ["pipe", "v4l2"] {
            let mut no_win = file_explorer_active.clone();
            no_win.active_window = 0;
            let p1 = evaluate_scene_policy(&ScenePolicyInput {
                wanted_slot: 2,
                selected_window_id: None,
                snapshot: Some(&no_win),
                expected_scrcpy_title: "tuckfeed-scrcpy-1",
                scrcpy_pid: Some(500),
                mode,
                hide_on_switch: false,
                no_preview: false,
                terminal_trigger_latched: true,
            });
            assert_eq!(p1.0, SCENE_LIVE);
            assert!(p1.2);
        }

        // 2) Legacy --hide-on-switch hides [2] Mobile Screen when File Explorer is active.
        let strict_switch = evaluate_scene_policy(&ScenePolicyInput {
            wanted_slot: 2,
            selected_window_id: None,
            snapshot: Some(&file_explorer_active),
            expected_scrcpy_title: "tuckfeed-scrcpy-1",
            scrcpy_pid: Some(500),
            mode: "pipe",
            hide_on_switch: true,
            no_preview: false,
            terminal_trigger_latched: false,
        });
        assert_eq!(strict_switch.0, SCENE_COMING_SOON);

        // 3) * [3] File Explorer minimized/closed -> Coming Soon; missing window id -> Coming Soon.
        let mut minimized = file_explorer_active;
        minimized.selected_viewable = false;
        assert_eq!(
            evaluate_scene_policy(&ScenePolicyInput {
                wanted_slot: 3,
                selected_window_id: Some(77),
                snapshot: Some(&minimized),
                expected_scrcpy_title: "tuckfeed-scrcpy-1",
                scrcpy_pid: Some(500),
                mode: "pipe",
                hide_on_switch: false,
                no_preview: false,
                terminal_trigger_latched: false,
            })
            .0,
            SCENE_COMING_SOON
        );
        assert_eq!(
            evaluate_scene_policy(&ScenePolicyInput {
                wanted_slot: 3,
                selected_window_id: None,
                snapshot: Some(&minimized),
                expected_scrcpy_title: "tuckfeed-scrcpy-1",
                scrcpy_pid: Some(500),
                mode: "pipe",
                hide_on_switch: false,
                no_preview: false,
                terminal_trigger_latched: false,
            })
            .0,
            SCENE_COMING_SOON
        );
    }
}
