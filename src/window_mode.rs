//! Single-app window mode: pure protocol, geometry, coordinate-mapping, and
//! saved-frame state machine shared across platforms and tested directly on Linux.

use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// Axis-aligned rectangle in macOS global display points (top-left origin).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }
}

/// Shareable on-screen window metadata sent to clients in `{"t":"windows"}`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub pid: i32,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Target window selection for a client in window mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowTarget {
    /// Pin a specific CGWindowID.
    Pin(u32),
    /// Automatically follow the frontmost active layer-0 window.
    Follow,
}

/// Parsed client command for window mode (`wl`, `wm,...`, `wr,...`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowCommand {
    List,
    Pin(u32),
    Follow,
    Exit,
    ResizeOn(Option<(u32, u32)>),
    ResizeOff,
}

/// Parses `wl`, `wm,<id|follow|0>`, and `wr,<0|1[,w,h]>`.
pub fn parse_window_command(cmd: &str, rest: &str) -> Option<WindowCommand> {
    match cmd {
        "wl" => Some(WindowCommand::List),
        "wm" => {
            let arg = rest.split(',').next().unwrap_or("").trim();
            match arg {
                "" | "0" => Some(WindowCommand::Exit),
                "follow" => Some(WindowCommand::Follow),
                s => s.parse::<u32>().ok().filter(|&id| id > 0).map(WindowCommand::Pin),
            }
        }
        "wr" => {
            let mut it = rest.split(',').map(str::trim);
            match it.next().unwrap_or("") {
                "0" => Some(WindowCommand::ResizeOff),
                "1" => {
                    let w = it.next().and_then(|s| s.parse::<u32>().ok());
                    let h = it.next().and_then(|s| s.parse::<u32>().ok());
                    let size = match (w, h) {
                        (Some(w), Some(h)) if (100..=7680).contains(&w) && (100..=4320).contains(&h) => {
                            Some((w, h))
                        }
                        _ => None,
                    };
                    Some(WindowCommand::ResizeOn(size))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Maps pointer & scroll coordinates from a client's window stream pixels into
/// global macOS CGEvent screen points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowMapping {
    pub origin_x: f64,
    pub origin_y: f64,
    pub width_pts: f64,
    pub height_pts: f64,
    pub stream_w: u32,
    pub stream_h: u32,
}

impl WindowMapping {
    pub fn from_rect(r: Rect, stream_w: u32, stream_h: u32) -> Self {
        Self {
            origin_x: r.x,
            origin_y: r.y,
            width_pts: r.w.max(1.0),
            height_pts: r.h.max(1.0),
            stream_w: stream_w.max(1),
            stream_h: stream_h.max(1),
        }
    }

    /// Maps stream pixel `(x, y)` to global display points, clamped to the window's bounds.
    pub fn map_stream_to_global(&self, x: i32, y: i32) -> (f64, f64) {
        let fx = ((x as f64 + 0.5) / self.stream_w as f64).clamp(0.0, 1.0);
        let fy = ((y as f64 + 0.5) / self.stream_h as f64).clamp(0.0, 1.0);
        (
            self.origin_x + fx * self.width_pts,
            self.origin_y + fy * self.height_pts,
        )
    }

    /// Points per stream pixel (for continuous pixel scrolling).
    pub fn scroll_scale(&self) -> f64 {
        self.width_pts / self.stream_w.max(1) as f64
    }
}

/// Computes even pixel dimensions for capturing a window at native backing scale,
/// preserving aspect ratio and capping to `(max_w, max_h)`.
pub fn capture_pixel_size(
    win_w_pts: f64,
    win_h_pts: f64,
    scale: f64,
    max_w: u32,
    max_h: u32,
) -> (u32, u32) {
    let w_pts = win_w_pts.max(32.0);
    let h_pts = win_h_pts.max(32.0);
    let k = scale.clamp(1.0, 4.0);
    let mut w = w_pts * k;
    let mut h = h_pts * k;
    let mw = max_w.max(64) as f64;
    let mh = max_h.max(64) as f64;
    if w > mw || h > mh {
        let s = (mw / w).min(mh / h);
        w *= s;
        h *= s;
    }
    let ew = ((w.round() as u32) & !1).clamp(64, max_w & !1);
    let eh = ((h.round() as u32) & !1).clamp(64, max_h & !1);
    (ew, eh)
}

/// Computes a new AX window frame that fits the client's aspect ratio `(target_w, target_h)`
/// inside `visible` display bounds, preserving at least `min_w x min_h` and keeping the
/// entire window on-screen.
pub fn fit_window_frame(
    orig: Rect,
    target_w: u32,
    target_h: u32,
    visible: Rect,
    min_w: f64,
    min_h: f64,
) -> Rect {
    let vis_w = visible.w.max(min_w);
    let vis_h = visible.h.max(min_h);
    let aspect = (target_w.max(1) as f64) / (target_h.max(1) as f64);

    // Largest rectangle of the requested aspect ratio that fits inside visible bounds.
    let (mut w, mut h) = if vis_w / vis_h > aspect {
        (vis_h * aspect, vis_h)
    } else {
        (vis_w, vis_w / aspect)
    };

    w = w.clamp(min_w.min(vis_w), vis_w).round();
    h = h.clamp(min_h.min(vis_h), vis_h).round();

    // Center near the window's original center, then clamp strictly inside visible bounds.
    let cx = orig.x + orig.w * 0.5;
    let cy = orig.y + orig.h * 0.5;
    let max_x = visible.x + (vis_w - w).max(0.0);
    let max_y = visible.y + (vis_h - h).max(0.0);
    let x = (cx - w * 0.5).clamp(visible.x, max_x).round();
    let y = (cy - h * 0.5).clamp(visible.y, max_y).round();

    Rect { x, y, w, h }
}

/// Saved original window frame before AX auto-resize, so it can be restored on
/// `wm,0`, `wr,0`, window switch, or client disconnect.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedFrame {
    pub pid: i32,
    pub title: String,
    pub orig: Rect,
    pub last_applied: Rect,
    pub clients: HashSet<u64>,
}

/// Tracks original frames per window across clients so repeated resizes never
/// overwrite the true original frame and a frame is restored once the last client
/// that resized it releases it.
#[derive(Default, Debug)]
pub struct SavedFrames {
    by_window: HashMap<u32, SavedFrame>,
}

impl SavedFrames {
    /// Records a resize of `win_id` by `client_id`. If `win_id` was not already
    /// resized, `orig` is preserved as its true original frame.
    pub fn record(&mut self, client_id: u64, win_id: u32, pid: i32, title: String, orig: Rect, applied: Rect) {
        let entry = self.by_window.entry(win_id).or_insert_with(|| SavedFrame {
            pid,
            title: title.clone(),
            orig,
            last_applied: applied,
            clients: HashSet::new(),
        });
        entry.title = title;
        entry.last_applied = applied;
        entry.clients.insert(client_id);
    }

    /// Releases `win_id` for `client_id`. Returns `Some((pid, title, last_applied, orig))`
    /// when no other client still holds a resize on `win_id`, meaning the caller should
    /// restore `orig`.
    pub fn release_window(&mut self, client_id: u64, win_id: u32) -> Option<(i32, String, Rect, Rect)> {
        let remove = {
            let entry = self.by_window.get_mut(&win_id)?;
            entry.clients.remove(&client_id);
            entry.clients.is_empty()
        };
        if remove {
            let f = self.by_window.remove(&win_id)?;
            Some((f.pid, f.title, f.last_applied, f.orig))
        } else {
            None
        }
    }

    /// Releases all windows resized by `client_id` (e.g. on `wm,0`, `wr,0`, or disconnect).
    /// Returns every `(win_id, pid, title, last_applied, orig)` that should now be restored.
    pub fn release_client(&mut self, client_id: u64) -> Vec<(u32, i32, String, Rect, Rect)> {
        let win_ids: Vec<u32> = self
            .by_window
            .iter()
            .filter(|(_, f)| f.clients.contains(&client_id))
            .map(|(&id, _)| id)
            .collect();
        let mut to_restore = Vec::new();
        for id in win_ids {
            if let Some((pid, title, applied, orig)) = self.release_window(client_id, id) {
                to_restore.push((id, pid, title, applied, orig));
            }
        }
        to_restore
    }

    pub fn is_resized_by(&self, client_id: u64, win_id: u32) -> bool {
        self.by_window
            .get(&win_id)
            .is_some_and(|f| f.clients.contains(&client_id))
    }
}

/// Builds the `{"t":"windows", ...}` JSON message sent in reply to `wl`.
pub fn windows_list_json(list: &[WindowInfo], ax: bool) -> String {
    serde_json::json!({
        "t": "windows",
        "ax": ax,
        "list": list,
    })
    .to_string()
}

/// Builds the `{"t":"win", ...}` JSON message sent when entering, switching,
/// resizing, or exiting window mode (`id == 0` means back to desktop).
#[allow(clippy::too_many_arguments)]
pub fn win_state_json(
    id: u32,
    follow: bool,
    w: u32,
    h: u32,
    title: &str,
    app: &str,
    ax: bool,
    resized: bool,
) -> String {
    serde_json::json!({
        "t": "win",
        "id": id,
        "follow": follow,
        "w": w,
        "h": h,
        "title": title,
        "app": app,
        "ax": ax,
        "resized": resized,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_commands() {
        assert_eq!(parse_window_command("wl", ""), Some(WindowCommand::List));
        assert_eq!(parse_window_command("wm", "0"), Some(WindowCommand::Exit));
        assert_eq!(parse_window_command("wm", ""), Some(WindowCommand::Exit));
        assert_eq!(parse_window_command("wm", "follow"), Some(WindowCommand::Follow));
        assert_eq!(parse_window_command("wm", "42"), Some(WindowCommand::Pin(42)));
        assert_eq!(parse_window_command("wm", "abc"), None);
        assert_eq!(parse_window_command("wr", "0"), Some(WindowCommand::ResizeOff));
        assert_eq!(parse_window_command("wr", "1"), Some(WindowCommand::ResizeOn(None)));
        assert_eq!(
            parse_window_command("wr", "1,1170,844"),
            Some(WindowCommand::ResizeOn(Some((1170, 844))))
        );
        // Out-of-bounds resize dimensions fall back to None rather than crashing.
        assert_eq!(parse_window_command("wr", "1,50,50"), Some(WindowCommand::ResizeOn(None)));
        assert_eq!(parse_window_command("wr", "2"), None);
        assert_eq!(parse_window_command("other", "1"), None);
    }

    #[test]
    fn mapping_maps_stream_pixels_to_window_global_points() {
        let m = WindowMapping::from_rect(Rect::new(100.0, 50.0, 800.0, 600.0), 1600, 1200);
        // Top-left pixel center (0.5 / 1600 * 800 = 0.25)
        let (x0, y0) = m.map_stream_to_global(0, 0);
        assert!((x0 - 100.25).abs() < 1e-6);
        assert!((y0 - 50.25).abs() < 1e-6);
        // Center pixel
        let (xc, yc) = m.map_stream_to_global(800, 600);
        assert!((xc - 500.25).abs() < 1e-6);
        assert!((yc - 350.25).abs() < 1e-6);
        // Out-of-bounds clamped
        let (xm, ym) = m.map_stream_to_global(9999, -50);
        assert_eq!(xm, 900.0);
        assert_eq!(ym, 50.0);
        // Scroll scale is 0.5 pts/pixel for 2x Retina
        assert!((m.scroll_scale() - 0.5).abs() < 1e-6);
    }

    #[test]
    fn capture_size_is_even_and_capped() {
        // 2x Retina window 801x601 -> 1602x1202 (even)
        assert_eq!(capture_pixel_size(801.0, 601.0, 2.0, 3840, 2160), (1602, 1202));
        // Huge window capped cleanly while preserving aspect
        let (w, h) = capture_pixel_size(3000.0, 2000.0, 2.0, 3840, 2160);
        assert!(w <= 3840 && h <= 2160);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        assert!(((w as f64 / h as f64) - 1.5).abs() < 0.01);
        // Tiny window clamped to minimum 64x64
        assert_eq!(capture_pixel_size(10.0, 10.0, 1.0, 3840, 2160), (64, 64));
    }

    #[test]
    fn fit_window_frame_clamps_to_visible_bounds_and_matches_aspect() {
        let vis = Rect::new(0.0, 25.0, 1920.0, 1055.0);
        // Portrait iPhone viewport (9:16)
        let orig = Rect::new(1600.0, 100.0, 800.0, 600.0);
        let fitted = fit_window_frame(orig, 390, 844, vis, 320.0, 240.0);
        assert!(fitted.x >= vis.x);
        assert!(fitted.y >= vis.y);
        assert!(fitted.x + fitted.w <= vis.x + vis.w + 0.5);
        assert!(fitted.y + fitted.h <= vis.y + vis.h + 0.5);
        assert!(((fitted.w / fitted.h) - (390.0 / 844.0)).abs() < 0.01);

        // Landscape Duo Laptop Mode top half (wide aspect)
        let fitted_wide = fit_window_frame(orig, 800, 300, vis, 320.0, 240.0);
        assert_eq!(fitted_wide.w, 1920.0);
        assert_eq!(fitted_wide.h, 720.0);
        assert!(fitted_wide.x >= vis.x && fitted_wide.x + fitted_wide.w <= vis.x + vis.w);
        assert!(fitted_wide.y >= vis.y && fitted_wide.y + fitted_wide.h <= vis.y + vis.h);
    }

    #[test]
    fn saved_frames_preserves_original_and_restores_on_last_client_exit() {
        let mut sf = SavedFrames::default();
        let orig = Rect::new(100.0, 100.0, 900.0, 700.0);
        let r1 = Rect::new(0.0, 25.0, 500.0, 1000.0);
        let r2 = Rect::new(0.0, 25.0, 600.0, 900.0);

        // Client 1 resizes window 10 twice -> true original stays `orig`
        sf.record(1, 10, 500, "Notes".into(), orig, r1);
        sf.record(1, 10, 500, "Notes".into(), r1, r2);
        // Client 2 also resizes window 10
        sf.record(2, 10, 500, "Notes".into(), r2, r2);
        assert!(sf.is_resized_by(1, 10));
        assert!(sf.is_resized_by(2, 10));

        // Client 1 disconnects -> client 2 still holds it, so do NOT restore yet
        assert!(sf.release_client(1).is_empty());
        assert!(!sf.is_resized_by(1, 10));
        assert!(sf.is_resized_by(2, 10));

        // Client 2 exits -> now restore true `orig`
        let restored = sf.release_client(2);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].0, 10);
        assert_eq!(restored[0].4, orig);
        assert!(sf.release_client(2).is_empty());
    }

    #[test]
    fn json_serialization_shapes() {
        let list = vec![WindowInfo {
            id: 7,
            title: "Inbox".into(),
            app: "Mail".into(),
            pid: 99,
            x: 10.0,
            y: 25.0,
            w: 800.0,
            h: 600.0,
        }];
        let s = windows_list_json(&list, true);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["t"], "windows");
        assert_eq!(v["ax"], true);
        assert_eq!(v["list"][0]["id"], 7);
        assert_eq!(v["list"][0]["app"], "Mail");

        let w = win_state_json(7, true, 1600, 1200, "Inbox", "Mail", true, true);
        let wv: serde_json::Value = serde_json::from_str(&w).unwrap();
        assert_eq!(wv["t"], "win");
        assert_eq!(wv["id"], 7);
        assert_eq!(wv["follow"], true);
        assert_eq!(wv["w"], 1600);
        assert_eq!(wv["h"], 1200);
        assert_eq!(wv["resized"], true);
    }
}
