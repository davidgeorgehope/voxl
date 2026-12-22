//! Per-client dedicated native-sharpness window stream (`--window-mode`).
//!
//! When a client enters window mode (`wm,<id>` or `wm,follow`), it is detached from
//! the shared desktop video broadcast and receives its own `SCStream` (capturing that
//! window with `SCContentFilter::initWithDesktopIndependentWindow`) + VideoToolbox
//! encoder session. Exiting (`wm,0`) or disconnecting stops and joins the stream
//! cleanly (waiting for `stopCaptureWithCompletionHandler`) and restores any AX-resized
//! window frame so zero `SCStream` connections or resized windows are ever leaked.

use super::capture::{PixBuf, FMT_444};
use super::ffi::*;
use super::stream::{self, OutputType};
use super::windows;
use crate::encoder::EncoderConfig;
use crate::hub::{Client, Codec, Hub, Inflight, Out, Wake};
use crate::vtenc::{Kind, Vt};
use crate::window_mode::{
    capture_pixel_size, fit_window_frame, win_state_json, windows_list_json, Rect, SavedFrames,
    WindowMapping, WindowTarget,
};
use bytes::Bytes;
use objc2_screen_capture_kit::SCCaptureResolutionType;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const HDR: usize = 16;
const MAX_WIN_W: u32 = 3840;
const MAX_WIN_H: u32 = 2160;
const POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Debug)]
struct ClientConfig {
    target: WindowTarget,
    read_only: bool,
    auto_resize: bool,
    resize_target: Option<(u32, u32)>,
}

struct ClientSession {
    cfg: Arc<Mutex<ClientConfig>>,
    stop: Arc<AtomicBool>,
    wake: Arc<Wake>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct Manager {
    sessions: Mutex<HashMap<u64, ClientSession>>,
    saved_frames: Mutex<SavedFrames>,
    /// Per-client AX auto-resize preferences remembered across `wm` / `wr` ordering.
    resize_prefs: Mutex<HashMap<u64, (bool, Option<(u32, u32)>)>>,
}

fn mgr() -> &'static Manager {
    static MGR: OnceLock<Manager> = OnceLock::new();
    MGR.get_or_init(Manager::default)
}

fn kind_for(c: Codec) -> Kind {
    match c {
        Codec::H264 => Kind::H264,
        Codec::Hevc => Kind::Hevc,
        Codec::Hevc444 => Kind::Hevc444,
    }
}

/// Fetches the shareable window list on a background thread and sends `{"t":"windows"}`.
pub fn list(client: Arc<Client>) {
    std::thread::Builder::new()
        .name(format!("win-list-{}", client.id))
        .spawn(move || {
            let ax = windows::ax_trusted();
            match windows::list_windows() {
                Ok(list) => client.send(Out::Text(windows_list_json(&list, ax))),
                Err(e) => {
                    log::warn!("client {} window list failed: {e}", client.id);
                    client.send(Out::Text(windows_list_json(&[], ax)));
                }
            }
        })
        .ok();
}

/// Enters or switches window mode for `client`.
pub fn enter(hub: Arc<Hub>, client: Arc<Client>, target: WindowTarget, read_only: bool) {
    let m = mgr();
    let (auto_resize, resize_target) = m
        .resize_prefs
        .lock()
        .get(&client.id)
        .copied()
        .unwrap_or((false, None));

    // If a session is already running for this client, update its target & wake it.
    {
        let sessions = m.sessions.lock();
        if let Some(sess) = sessions.get(&client.id) {
            {
                let mut cfg = sess.cfg.lock();
                cfg.target = target;
                cfg.read_only = read_only;
                cfg.auto_resize = !read_only && auto_resize;
                cfg.resize_target = resize_target;
            }
            sess.wake.signal();
            return;
        }
    }

    // Detach client from shared desktop video broadcast immediately.
    client.window_mode.store(true, Ordering::Relaxed);
    client.inflight.lock().clear();
    client.started.store(false, Ordering::Relaxed);
    client.needs_keyframe.store(true, Ordering::Relaxed);

    let cfg = Arc::new(Mutex::new(ClientConfig {
        target,
        read_only,
        auto_resize: !read_only && auto_resize,
        resize_target,
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(Wake::new().expect("window stream wake pipe"));

    let t_cfg = cfg.clone();
    let t_stop = stop.clone();
    let t_wake = wake.clone();
    let t_hub = hub.clone();
    let t_client = client.clone();

    let handle = std::thread::Builder::new()
        .name(format!("win-stream-{}", client.id))
        .spawn(move || run_session(t_hub, t_client, t_cfg, t_stop, t_wake))
        .ok();

    m.sessions.lock().insert(
        client.id,
        ClientSession {
            cfg,
            stop,
            wake,
            handle,
        },
    );
}

/// Updates AX auto-resize preference (`wr,1[,w,h]` / `wr,0`) for `client`.
/// Refused for `--read-only` clients.
pub fn set_resize(
    _hub: Arc<Hub>,
    client: Arc<Client>,
    on: bool,
    target_size: Option<(u32, u32)>,
    read_only: bool,
) {
    if read_only {
        return;
    }
    let m = mgr();
    let resolved_size = {
        let mut prefs = m.resize_prefs.lock();
        let entry = prefs.entry(client.id).or_insert((false, None));
        entry.0 = on;
        if let Some(sz) = target_size {
            entry.1 = Some(sz);
        }
        entry.1
    };

    if !on {
        restore_client_frames(client.id);
    }

    if let Some(sess) = m.sessions.lock().get(&client.id) {
        {
            let mut cfg = sess.cfg.lock();
            cfg.auto_resize = on;
            cfg.resize_target = resolved_size;
        }
        sess.wake.signal();
    }
}

/// Exits window mode for `client`, restores any AX-resized frames, and re-attaches
/// the client to the shared desktop broadcast.
pub fn exit(hub: Arc<Hub>, client: Arc<Client>) {
    stop_session(client.id);
    restore_client_frames(client.id);

    *client.window_mapping.lock() = None;
    client.window_mode.store(false, Ordering::Relaxed);
    client.inflight.lock().clear();
    client.started.store(false, Ordering::Relaxed);
    client.needs_keyframe.store(true, Ordering::Relaxed);

    let dw = hub.width.load(Ordering::Relaxed);
    let dh = hub.height.load(Ordering::Relaxed);
    client.send(Out::Text(win_state_json(
        0,
        false,
        dw,
        dh,
        "",
        "",
        windows::ax_trusted(),
        false,
    )));
    client.send(Out::Text(hub.hello()));
    hub.wake();
}

/// Wakes a client's active window stream (e.g. on `kf`, `cd`, or `v,1`).
pub fn wake(client_id: u64) {
    if let Some(sess) = mgr().sessions.lock().get(&client_id) {
        sess.wake.signal();
    }
}

/// Called when a client disconnects: tears down its dedicated window stream and
/// restores any AX-resized window frames.
pub fn on_disconnect(client_id: u64) {
    stop_session(client_id);
    restore_client_frames(client_id);
    mgr().resize_prefs.lock().remove(&client_id);
}

fn stop_session(client_id: u64) {
    let sess = mgr().sessions.lock().remove(&client_id);
    if let Some(mut s) = sess {
        s.stop.store(true, Ordering::Relaxed);
        s.wake.signal();
        if let Some(h) = s.handle.take() {
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
        }
    }
}

fn restore_client_frames(client_id: u64) {
    let to_restore = mgr().saved_frames.lock().release_client(client_id);
    for (win_id, pid, title, applied, orig) in to_restore {
        log::info!(
            "restoring window {win_id} ({title}) to {}x{} at ({},{})",
            orig.w,
            orig.h,
            orig.x,
            orig.y
        );
        let _ = windows::set_window_frame(pid, &title, applied, orig);
    }
}

fn restore_window_if_resized(client_id: u64, win_id: u32) {
    let to_restore = mgr().saved_frames.lock().release_window(client_id, win_id);
    if let Some((pid, title, applied, orig)) = to_restore {
        log::info!(
            "restoring switched window {win_id} ({title}) to {}x{} at ({},{})",
            orig.w,
            orig.h,
            orig.x,
            orig.y
        );
        let _ = windows::set_window_frame(pid, &title, applied, orig);
    }
}

struct IncomingFrame {
    pb: Option<PixBuf>,
}

fn run_session(
    hub: Arc<Hub>,
    client: Arc<Client>,
    cfg_lock: Arc<Mutex<ClientConfig>>,
    stop: Arc<AtomicBool>,
    wake: Arc<Wake>,
) {
    let vcfg = hub.window_video_cfg.lock().clone();
    let fps = vcfg.as_ref().map(|c| c.fps).unwrap_or(60).clamp(1, 60);
    let crf = vcfg.as_ref().map(|c| c.crf).unwrap_or(24.0);
    let max_kbps = vcfg.as_ref().map(|c| c.max_kbps).unwrap_or(20_000);

    let mut active_win_id: Option<u32> = None;
    let mut frame_id: u32 = 0;

    while !stop.load(Ordering::Relaxed) {
        wake.drain();
        let cfg = cfg_lock.lock().clone();

        let found = match windows::find_sc_window(cfg.target) {
            Ok(Some(v)) => v,
            Ok(None) => {
                log::info!(
                    "client {} target window {:?} unavailable; returning to desktop",
                    client.id,
                    cfg.target
                );
                break;
            }
            Err(e) => {
                log::warn!("client {} window lookup failed: {e}", client.id);
                break;
            }
        };
        let (sc_win, mut info) = found;

        // If we switched away from a previously resized window, restore it first.
        if let Some(prev) = active_win_id {
            if prev != info.id {
                restore_window_if_resized(client.id, prev);
            }
        }
        active_win_id = Some(info.id);

        let orig_rect = Rect::new(info.x, info.y, info.w, info.h);

        // Auto-raise on entering or switching windows (best-effort, never for read-only).
        if !cfg.read_only {
            let _ = windows::raise_window(info.pid, &info.title, orig_rect);
        }

        // Optional AX auto-resize to fit client aspect ratio, saving the original frame.
        let mut resized = false;
        let mut effective_rect = orig_rect;
        if cfg.auto_resize && !cfg.read_only {
            if let Some((tw, th)) = cfg.resize_target {
                let vis = windows::visible_bounds_for_rect(orig_rect);
                let target_rect = fit_window_frame(orig_rect, tw, th, vis, 320.0, 240.0);
                if windows::set_window_frame(info.pid, &info.title, orig_rect, target_rect) {
                    mgr().saved_frames.lock().record(
                        client.id,
                        info.id,
                        info.pid,
                        info.title.clone(),
                        orig_rect,
                        target_rect,
                    );
                    effective_rect = target_rect;
                    info.x = target_rect.x;
                    info.y = target_rect.y;
                    info.w = target_rect.w;
                    info.h = target_rect.h;
                    resized = true;
                }
            }
        } else if mgr().saved_frames.lock().is_resized_by(client.id, info.id) {
            restore_window_if_resized(client.id, info.id);
        }

        // Native sharpness capture size using the display's backing scale (typically 2.0 on Retina).
        let scale = super::native_scale(super::display()).max(1.0);
        let (sw, sh) = capture_pixel_size(info.w, info.h, scale, MAX_WIN_W, MAX_WIN_H);

        // Publish per-client input mapping immediately so clicks land on the window.
        *client.window_mapping.lock() = Some(WindowMapping::from_rect(effective_rect, sw, sh));

        let is_follow = matches!(cfg.target, WindowTarget::Follow);
        let ax = windows::ax_trusted();
        client.inflight.lock().clear();
        client.started.store(false, Ordering::Relaxed);
        client.needs_keyframe.store(true, Ordering::Relaxed);
        client.send(Out::Text(win_state_json(
            info.id,
            is_follow,
            sw,
            sh,
            &info.title,
            &info.app,
            ax,
            resized,
        )));

        let codec = client.codec();
        let pix_fmt = if codec == Codec::Hevc444 {
            FMT_444
        } else {
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        };

        let enc_cfg = EncoderConfig {
            width: sw,
            height: sh,
            fps,
            preset: String::new(),
            threads: 1,
            crf,
            max_kbps,
        };
        let mut enc = match Vt::with_kind(&enc_cfg, kind_for(codec), codec != Codec::H264) {
            Ok(e) => e,
            Err(e) => {
                log::warn!(
                    "client {} window Vt {:?} failed ({e}); falling back to H264",
                    client.id,
                    codec
                );
                match Vt::new(&enc_cfg) {
                    Ok(e) => e,
                    Err(e2) => {
                        log::error!("client {} window H264 init failed: {e2}", client.id);
                        break;
                    }
                }
            }
        };

        let incoming = Arc::new(Mutex::new(IncomingFrame { pb: None }));
        let frame_wake = match Wake::new() {
            Ok(w) => Arc::new(w),
            Err(e) => {
                log::error!("client {} window wake pipe failed: {e}", client.id);
                break;
            }
        };
        let inc_cb = incoming.clone();
        let fw_cb = frame_wake.clone();

        let sc_stream = match stream::start_window(
            &sc_win,
            &format!("win-{}", client.id),
            |scfg| unsafe {
                scfg.setWidth(sw as usize);
                scfg.setHeight(sh as usize);
                scfg.setMinimumFrameInterval(objc2_core_media::CMTime {
                    value: 1,
                    timescale: fps as i32,
                    flags: objc2_core_media::CMTimeFlags::Valid,
                    epoch: 0,
                });
                scfg.setPixelFormat(pix_fmt);
                scfg.setShowsCursor(false);
                scfg.setQueueDepth(3);
                scfg.setCaptureResolution(SCCaptureResolutionType::Best);
            },
            move |sb: CMSampleBufferRef, ty: OutputType| unsafe {
                if ty != OutputType::Screen || !CMSampleBufferIsValid(sb) {
                    return;
                }
                let pb = CMSampleBufferGetImageBuffer(sb);
                if pb.is_null() {
                    return;
                }
                CVPixelBufferRetain(pb);
                inc_cb.lock().pb = Some(PixBuf::from_retained(pb));
                fw_cb.signal();
            },
        ) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("client {} window stream start failed: {e}", client.id);
                break;
            }
        };

        let epoch = Instant::now();
        let mut last_poll = Instant::now();
        let mut last_cfg = cfg;
        let mut current_codec = codec;
        let mut rebuild = false;

        while !stop.load(Ordering::Relaxed) && !sc_stream.stopped.load(Ordering::Relaxed) {
            let waitables = [frame_wake.waitable(), wake.waitable()];
            crate::hub::wait_any(&waitables, 100);
            frame_wake.drain();
            wake.drain();

            if stop.load(Ordering::Relaxed) {
                break;
            }

            // Check if client switched target, resize pref, or codec.
            let cur_cfg = cfg_lock.lock().clone();
            if cur_cfg.target != last_cfg.target
                || cur_cfg.auto_resize != last_cfg.auto_resize
                || cur_cfg.resize_target != last_cfg.resize_target
                || client.codec() != current_codec
            {
                last_cfg = cur_cfg;
                current_codec = client.codec();
                rebuild = true;
                break;
            }

            // Encode any pending frame.
            let pb = incoming.lock().pb.take();
            if let Some(pb) = pb {
                if client.video.load(Ordering::Relaxed) {
                    let force_key = !client.started.load(Ordering::Relaxed)
                        || client.needs_keyframe.swap(false, Ordering::Relaxed);
                    let t0 = Instant::now();
                    let ts = epoch.elapsed().as_millis() as i64;
                    if unsafe { enc.submit(pb.ptr(), ts, force_key) }.is_ok() {
                        let mut out = Vec::with_capacity(64 << 10);
                        out.resize(HDR, 0);
                        if let Ok(key) = enc.finish(&mut out) {
                            if out.len() > HDR {
                                frame_id = frame_id.wrapping_add(1);
                                let pipe = (t0.elapsed().as_micros() / 100).min(u32::MAX as u128) as u32;
                                out[0] = 0x01;
                                out[1] = key as u8;
                                out[2..6].copy_from_slice(&frame_id.to_be_bytes());
                                out[6..10].copy_from_slice(&pipe.to_be_bytes());
                                out[10] = 0;
                                out[11] = 1;
                                out[12] = 1;
                                out[13] = 0;
                                out[14..16].copy_from_slice(&0u16.to_be_bytes());
                                let n = out.len();
                                let msg = Bytes::from(out);

                                if !client.started.load(Ordering::Relaxed) {
                                    if !key {
                                        continue;
                                    }
                                    client.started.store(true, Ordering::Relaxed);
                                    client.inflight.lock().clear();
                                }
                                let mut q = client.inflight.lock();
                                if q.len() <= 600 {
                                    q.push_back(Inflight {
                                        id: frame_id,
                                        sent: Instant::now(),
                                        bytes: n,
                                    });
                                    drop(q);
                                    client.send(Out::Bin(msg));
                                }
                            }
                        }
                    }
                }
            }

            // Periodic poll: track window moves/resizes and Follow-mode active window changes.
            if last_poll.elapsed() >= POLL_INTERVAL {
                last_poll = Instant::now();
                if let Ok(Some((_, latest))) = windows::find_sc_window(last_cfg.target) {
                    if latest.id != info.id {
                        // Follow mode switched to a new frontmost window.
                        rebuild = true;
                        break;
                    }
                    let dw = (latest.w - info.w).abs();
                    let dh = (latest.h - info.h).abs();
                    if dw > 4.0 || dh > 4.0 {
                        // Window resized on macOS -> rebuild stream at new native size.
                        rebuild = true;
                        break;
                    }
                    if (latest.x - info.x).abs() > 1.0 || (latest.y - info.y).abs() > 1.0 {
                        // Window moved without resizing -> update pointer mapping seamlessly!
                        info.x = latest.x;
                        info.y = latest.y;
                        *client.window_mapping.lock() = Some(WindowMapping::from_rect(
                            Rect::new(info.x, info.y, info.w, info.h),
                            sw,
                            sh,
                        ));
                    }
                } else {
                    // Pinned window closed or minimized.
                    break;
                }
            }
        }

        // Explicitly drop SCStream before rebuilding or exiting so replayd never overlaps.
        drop(sc_stream);
        if !rebuild {
            break;
        }
    }

    // If the session ended on its own (e.g. pinned window closed) rather than explicit exit/disconnect,
    // cleanly return the client to the shared desktop stream.
    if !stop.load(Ordering::Relaxed) {
        mgr().sessions.lock().remove(&client.id);
        restore_client_frames(client.id);
        *client.window_mapping.lock() = None;
        client.window_mode.store(false, Ordering::Relaxed);
        client.inflight.lock().clear();
        client.started.store(false, Ordering::Relaxed);
        client.needs_keyframe.store(true, Ordering::Relaxed);
        let dw = hub.width.load(Ordering::Relaxed);
        let dh = hub.height.load(Ordering::Relaxed);
        client.send(Out::Text(win_state_json(
            0,
            false,
            dw,
            dh,
            "",
            "",
            windows::ax_trusted(),
            false,
        )));
        client.send(Out::Text(hub.hello()));
        hub.wake();
    }
}
